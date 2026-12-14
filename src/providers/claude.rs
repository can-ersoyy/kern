use std::process::Stdio;
use std::time::Instant;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::config::PermissionMode;
use crate::providers::control::{next_command, sleep_until, TurnCommand, TurnControl, STOP_GRACE};
use crate::providers::{
    extract_json_object, looks_like_rate_limit, LiveQuotaProbe, PermissionDecision,
    ProviderAdapter, ProviderRequest, QuotaBucket, StreamEvent, ToolPermissionRequest, TurnOutcome,
};
use crate::setup::find_in_path;
use crate::storage::UsageStats;

pub struct ClaudeAdapter {
    binary: String,
}

impl ClaudeAdapter {
    pub fn new(binary: String) -> Self {
        Self { binary }
    }
}

/// How long a finished turn waits for a btw message that may start a turn of its own.
const FOLLOW_UP_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

#[derive(Debug, Clone, Copy)]
enum Deadline {
    CloseInput,
    Kill,
}

fn user_message(text: &str) -> String {
    let mut line = json!({
        "type": "user",
        "message": { "role": "user", "content": text }
    })
    .to_string();
    line.push('\n');
    line
}

fn interrupt_request() -> String {
    let mut line = json!({
        "type": "control_request",
        "request_id": format!("kern-stop-{}", uuid::Uuid::new_v4()),
        "request": { "subtype": "interrupt" }
    })
    .to_string();
    line.push('\n');
    line
}

async fn write_stdin(stdin: &mut Option<tokio::process::ChildStdin>, line: &str) {
    if let Some(pipe) = stdin.as_mut() {
        if pipe.write_all(line.as_bytes()).await.is_err() || pipe.flush().await.is_err() {
            *stdin = None;
        }
    }
}

/// Ends the input, so the CLI exits after its turn. btw messages that came in too late to be
/// read are handed back to run as a follow-up.
fn close_input(
    stdin: &mut Option<tokio::process::ChildStdin>,
    control: &mut Option<TurnControl>,
    worker_id: &str,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) {
    stdin.take();
    if let Some(c) = control.take() {
        for text in c.detach() {
            let _ = tx.send(StreamEvent::SteerUnsent {
                worker_id: worker_id.to_string(),
                text,
            });
        }
    }
}

pub fn parse_claude_stream_line(
    line: &str,
    worker_id: &str,
    outcome: &mut TurnOutcome,
) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return events;
    };

    if let Some(sid) = v
        .get("session_id")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
    {
        if outcome.native_session_id.is_none() {
            outcome.native_session_id = Some(sid.to_string());
            events.push(StreamEvent::SessionStarted {
                provider: "claude".to_string(),
                native_session_id: sid.to_string(),
            });
        }
    }

    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match kind {
        "stream_event" => {
            if let Some(ev) = v.get("event") {
                let ev_type = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if ev_type == "content_block_delta" {
                    if let Some(delta) = ev.get("delta") {
                        let d_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if d_type == "text_delta" {
                            if let Some(text) = delta.get("text").and_then(|s| s.as_str()) {
                                outcome.final_text.push_str(text);
                                events.push(StreamEvent::TextDelta {
                                    worker_id: worker_id.to_string(),
                                    delta: text.to_string(),
                                });
                            }
                        } else if d_type == "thinking_delta" {
                            if let Some(t) = delta.get("thinking").and_then(|s| s.as_str()) {
                                events.push(StreamEvent::ThinkingDelta {
                                    worker_id: worker_id.to_string(),
                                    delta: t.to_string(),
                                });
                            }
                        }
                    }
                }
            }
        }
        "assistant" => {
            if let Some(content) = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in content {
                    let btype = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if btype == "tool_use" {
                        let name = block
                            .get("name")
                            .and_then(|s| s.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        // The argument people want to see; the raw JSON only as a fallback.
                        let summary = block
                            .get("input")
                            .map(|i| {
                                [
                                    "command",
                                    "file_path",
                                    "path",
                                    "pattern",
                                    "url",
                                    "description",
                                ]
                                .iter()
                                .find_map(|k| i.get(*k).and_then(Value::as_str))
                                .map_or_else(|| i.to_string(), str::to_string)
                            })
                            .unwrap_or_default();
                        events.push(StreamEvent::ToolActivity {
                            worker_id: worker_id.to_string(),
                            name,
                            summary: summary.chars().take(400).collect(),
                        });
                    } else if btype == "text" && outcome.final_text.is_empty() {
                        if let Some(text) = block.get("text").and_then(|s| s.as_str()) {
                            outcome.final_text.push_str(text);
                            events.push(StreamEvent::TextDelta {
                                worker_id: worker_id.to_string(),
                                delta: text.to_string(),
                            });
                        }
                    }
                }
            }
        }
        "rate_limit_event" => {
            if let Some(bucket) = v.get("rate_limit_info").and_then(parse_claude_rate_limit) {
                events.push(StreamEvent::Limits {
                    provider: "claude".to_string(),
                    buckets: vec![bucket],
                });
            }
        }
        "result" => {
            if let Some(is_err) = v.get("is_error").and_then(|b| b.as_bool()) {
                if is_err {
                    let msg = v
                        .get("result")
                        .and_then(|s| s.as_str())
                        .unwrap_or("claude returned an error")
                        .to_string();
                    if looks_like_rate_limit(&msg) {
                        outcome.rate_limited = true;
                        events.push(StreamEvent::RateLimited {
                            worker_id: worker_id.to_string(),
                            provider: "claude".to_string(),
                            retry_after_secs: None,
                            message: msg.clone(),
                        });
                    }
                    outcome.error_message = Some(msg);
                }
            }

            if outcome.final_text.is_empty() {
                if let Some(res_text) = v.get("result").and_then(|s| s.as_str()) {
                    outcome.final_text = res_text.to_string();
                    events.push(StreamEvent::TextDelta {
                        worker_id: worker_id.to_string(),
                        delta: res_text.to_string(),
                    });
                }
            }

            let cost_usd = v
                .get("total_cost_usd")
                .or_else(|| v.get("cost_usd"))
                .and_then(|n| n.as_f64())
                .unwrap_or(0.0);
            let usage_obj = v.get("usage");
            let u = UsageStats {
                input_tokens: usage_obj
                    .and_then(|u| u.get("input_tokens"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
                output_tokens: usage_obj
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
                thinking_tokens: 0,
                cache_read_tokens: usage_obj
                    .and_then(|u| u.get("cache_read_input_tokens"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
                cost_usd,
            };
            if u.total_tokens() > 0 || u.cost_usd > 0.0 {
                outcome.usage = u.clone();
                events.push(StreamEvent::Usage {
                    worker_id: worker_id.to_string(),
                    usage: u,
                });
            }
        }
        _ => {}
    }

    events
}

#[async_trait]
impl ProviderAdapter for ClaudeAdapter {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn binary(&self) -> &str {
        &self.binary
    }

    fn is_available(&self) -> bool {
        find_in_path(&self.binary).is_some()
    }

    async fn run_turn(
        &self,
        worker_id: &str,
        req: ProviderRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<TurnOutcome> {
        let interactive_perms =
            req.permission_mode == PermissionMode::Code && req.permission_tx.is_some();
        // With stdin open, the turn takes btw messages and stops cleanly.
        let live_input = interactive_perms || req.control.is_some();

        let start = Instant::now();
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(&req.workspace)
            .arg("-p")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--verbose")
            .arg("--include-partial-messages")
            .arg("--model")
            .arg(&req.model)
            .arg("--effort")
            .arg(req.effort.cli_effort_arg());

        if live_input {
            cmd.arg("--input-format").arg("stream-json");
        }
        if interactive_perms {
            cmd.arg("--permission-mode")
                .arg("acceptEdits")
                .arg("--permission-prompt-tool")
                .arg("stdio");
        } else {
            match req.permission_mode {
                PermissionMode::Ask => {
                    cmd.arg("--permission-mode").arg("plan");
                }
                PermissionMode::Code => {
                    cmd.arg("--permission-mode").arg("auto");
                }
                PermissionMode::Yolo => {
                    cmd.arg("--permission-mode")
                        .arg("bypassPermissions")
                        .arg("--dangerously-skip-permissions");
                }
            }
        }

        if !req.allowed_tools.is_empty() {
            cmd.arg("--allowed-tools").args(&req.allowed_tools);
        }

        if let Some(ref sid) = req.native_session_id {
            cmd.arg("--resume").arg(sid);
        }

        if live_input {
            cmd.kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        } else {
            // `--` keeps the variadic `--allowed-tools` from swallowing the prompt, and a
            // prompt that starts with `-` from being read as a flag.
            cmd.arg("--")
                .arg(&req.prompt)
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn {}", self.binary))?;
        let mut child_stdin = if live_input { child.stdin.take() } else { None };
        let stdout = child.stdout.take().context("Missing claude stdout")?;
        let stderr = child.stderr.take().context("Missing claude stderr")?;

        if child_stdin.is_some() {
            write_stdin(&mut child_stdin, &user_message(&req.prompt)).await;
        }
        let mut control = req
            .control
            .as_ref()
            .filter(|_| child_stdin.is_some())
            .map(|hub| hub.attach(worker_id, true));

        let stderr_handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            let mut err_buf = String::new();
            while let Ok(Some(line)) = reader.next_line().await {
                err_buf.push_str(&line);
                err_buf.push('\n');
            }
            err_buf
        });

        let mut outcome = TurnOutcome::default();
        let mut reader = BufReader::new(stdout).lines();
        // btw messages sent during the current turn. Claude either folds them into that turn
        // or answers them in a turn of their own right after it, so a turn that got one waits
        // briefly for more output before the input is closed.
        let mut steers_in_turn = 0usize;
        // While set: (when, what) – close stdin once a turn has really ended, or kill a
        // process that ignores a stop.
        let mut deadline: Option<(tokio::time::Instant, Deadline)> = None;
        let mut usage_so_far = UsageStats::default();

        loop {
            let line = tokio::select! {
                line = reader.next_line() => match line {
                    Ok(Some(line)) => line,
                    _ => break,
                },
                cmd = next_command(&mut control) => {
                    match cmd {
                        TurnCommand::Steer(text) => {
                            write_stdin(&mut child_stdin, &user_message(&text)).await;
                            steers_in_turn += 1;
                            // A turn that already ended keeps the process open for this one.
                            if matches!(deadline, Some((_, Deadline::CloseInput))) {
                                deadline = Some((
                                    tokio::time::Instant::now() + FOLLOW_UP_WAIT,
                                    Deadline::CloseInput,
                                ));
                            }
                        }
                        TurnCommand::Interrupt if !outcome.interrupted => {
                            outcome.interrupted = true;
                            write_stdin(&mut child_stdin, &interrupt_request()).await;
                            deadline = Some((tokio::time::Instant::now() + STOP_GRACE, Deadline::Kill));
                        }
                        TurnCommand::Interrupt => {}
                    }
                    continue;
                }
                _ = sleep_until(deadline.map(|(d, _)| d)) => {
                    match deadline.take().map(|(_, what)| what) {
                        Some(Deadline::CloseInput) => {
                            close_input(&mut child_stdin, &mut control, worker_id, &tx);
                        }
                        Some(Deadline::Kill) => {
                            let _ = child.start_kill();
                        }
                        None => {}
                    }
                    continue;
                }
            };

            if interactive_perms {
                if let Some((request_id, tool_name, raw_input, summary)) =
                    parse_claude_control_request(&line)
                {
                    let decision = if let Some(ref ptx) = req.permission_tx {
                        let (rtx, rrx) = oneshot::channel();
                        let _ = ptx.send(ToolPermissionRequest {
                            provider: "claude".to_string(),
                            tool_name,
                            input_summary: summary,
                            reply: rtx,
                        });
                        rrx.await.unwrap_or(PermissionDecision::Deny)
                    } else {
                        PermissionDecision::Deny
                    };
                    let resp_line =
                        format_claude_control_response(&request_id, decision, &raw_input);
                    write_stdin(&mut child_stdin, &resp_line).await;
                    continue;
                }
            }

            let kind = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string));
            let is_result = kind.as_deref() == Some("result");
            let produces_output = matches!(kind.as_deref(), Some("stream_event" | "assistant"));
            if produces_output {
                if matches!(deadline, Some((_, Deadline::CloseInput))) {
                    // A btw message started a turn of its own after the last one.
                    deadline = None;
                }
            }

            if is_result {
                outcome.usage = UsageStats::default();
            }
            for ev in parse_claude_stream_line(&line, worker_id, &mut outcome) {
                let _ = tx.send(ev);
            }

            if is_result {
                // Each turn reports its own usage; add them up across a btw follow-up turn.
                usage_so_far.add_assign(&outcome.usage);
                outcome.usage = usage_so_far.clone();
                if outcome.interrupted {
                    close_input(&mut child_stdin, &mut control, worker_id, &tx);
                } else if std::mem::take(&mut steers_in_turn) > 0 && child_stdin.is_some() {
                    deadline = Some((
                        tokio::time::Instant::now() + FOLLOW_UP_WAIT,
                        Deadline::CloseInput,
                    ));
                } else {
                    // Close stdin so bidirectional stream-json exits cleanly after the turn.
                    close_input(&mut child_stdin, &mut control, worker_id, &tx);
                }
            }
        }
        close_input(&mut child_stdin, &mut control, worker_id, &tx);

        let status = child.wait().await?;
        let stderr_text = stderr_handle.await.unwrap_or_default();
        outcome.duration_ms = start.elapsed().as_millis() as u64;

        if outcome.interrupted {
            // Claude reports a stopped turn as an error; it is what the user asked for.
            outcome.error_message = None;
            outcome.rate_limited = false;
        } else if !status.success() {
            let msg = if !stderr_text.trim().is_empty() {
                stderr_text.trim().to_string()
            } else {
                outcome
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("claude exited with status {status}"))
            };
            if looks_like_rate_limit(&msg) {
                outcome.rate_limited = true;
                let _ = tx.send(StreamEvent::RateLimited {
                    worker_id: worker_id.to_string(),
                    provider: "claude".to_string(),
                    retry_after_secs: None,
                    message: msg.clone(),
                });
            }
            outcome.error_message = Some(msg);
        }

        Ok(outcome)
    }

    async fn run_router_json(&self, prompt: &str, schema: &str, model: &str) -> Result<String> {
        let out = Command::new(&self.binary)
            .arg("-p")
            .arg("--output-format")
            .arg("json")
            .arg("--no-session-persistence")
            .arg("--permission-mode")
            .arg("plan")
            .arg("--tools")
            .arg("")
            .arg("--disable-slash-commands")
            .arg("--model")
            .arg(model)
            .arg("--json-schema")
            .arg(schema)
            .arg(prompt)
            .stdin(Stdio::null())
            .output()
            .await
            .context("Failed to run claude router")?;

        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if !out.status.success() {
            anyhow::bail!("claude router failed: {}", stderr.trim());
        }

        if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
            if let Some(structured) = v.get("structured_output") {
                if structured.is_object() {
                    return Ok(structured.to_string());
                }
            }
            if let Some(res) = v.get("result").and_then(|r| r.as_str()) {
                if let Some(json) = extract_json_object(res) {
                    return Ok(json);
                }
            }
        }
        extract_json_object(&stdout)
            .context("Could not extract JSON routing decision from claude output")
    }

    async fn probe_quota(&self) -> Result<Option<LiveQuotaProbe>> {
        // Claude Code does not expose a subscription remaining-% CLI command;
        // QuotaManager combines local SQLite ledger + configured caps + rate-limit cooldowns.
        Ok(None)
    }

    async fn list_models(&self) -> Result<Vec<String>> {
        if !self.is_available() {
            return Ok(Vec::new());
        }
        Ok(vec![
            "haiku".to_string(),
            "sonnet".to_string(),
            "opus".to_string(),
        ])
    }
}

/// One of Claude's subscription limits, from a `rate_limit_event`. Its `utilization` may be a
/// fraction or a percentage, and `resetsAt` seconds or milliseconds since the epoch.
fn parse_claude_rate_limit(info: &Value) -> Option<QuotaBucket> {
    let kind = info.get("rateLimitType").and_then(Value::as_str)?;
    let window = match kind {
        "five_hour" => "5h".to_string(),
        "seven_day" => "weekly".to_string(),
        other => other.replace("seven_day_", "weekly ").replace('_', " "),
    };
    let used =
        info.get("utilization").and_then(Value::as_f64).map(
            |u| {
                if u > 1.0 {
                    u / 100.0
                } else {
                    u
                }
            },
        );
    let rejected = info.get("status").and_then(Value::as_str) == Some("rejected");
    let remaining_fraction = match (rejected, used) {
        (true, _) => 0.0,
        (false, Some(used)) => (1.0 - used).clamp(0.0, 1.0),
        // "allowed" without a figure: plenty left, which is all the CLI tells us.
        (false, None) => return None,
    };
    let reset_time = info.get("resetsAt").and_then(Value::as_i64).and_then(|t| {
        let secs = if t > 100_000_000_000 { t / 1000 } else { t };
        chrono::DateTime::from_timestamp(secs, 0)
    });
    Some(QuotaBucket {
        label: window.clone(),
        window,
        remaining_fraction,
        reset_time,
    })
}

pub fn parse_claude_control_request(line: &str) -> Option<(String, String, Value, String)> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("control_request") {
        return None;
    }
    let request_id = v.get("request_id").and_then(|s| s.as_str())?.to_string();
    let req = v.get("request")?;
    if req.get("subtype").and_then(|s| s.as_str()) != Some("can_use_tool") {
        return None;
    }
    let tool_name = req
        .get("tool_name")
        .and_then(|s| s.as_str())
        .unwrap_or("tool")
        .to_string();
    let raw_input = req.get("input").cloned().unwrap_or_else(|| json!({}));
    let summary = if let Some(cmd) = raw_input.get("command").and_then(|s| s.as_str()) {
        cmd.to_string()
    } else if let Some(path) = raw_input
        .get("file_path")
        .or_else(|| raw_input.get("path"))
        .and_then(|s| s.as_str())
    {
        path.to_string()
    } else {
        serde_json::to_string_pretty(&raw_input).unwrap_or_else(|_| raw_input.to_string())
    };
    Some((request_id, tool_name, raw_input, summary))
}

pub fn format_claude_control_response(
    request_id: &str,
    decision: PermissionDecision,
    raw_input: &Value,
) -> String {
    let inner = match decision {
        PermissionDecision::AllowOnce | PermissionDecision::AllowSession => json!({
            "behavior": "allow",
            "updatedInput": raw_input,
        }),
        PermissionDecision::Deny => json!({
            "behavior": "deny",
            "message": "Denied by user in kern",
        }),
    };
    let resp = json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": inner,
        }
    });
    let mut s = resp.to_string();
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_stream_events_and_result() {
        let mut outcome = TurnOutcome::default();
        let l1 = r#"{"type":"system","subtype":"init","session_id":"sess-42"}"#;
        let l2 = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hi "}}}"#;
        let l3 = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"there"}}}"#;
        let l4 = r#"{"type":"result","is_error":false,"total_cost_usd":0.0042,"usage":{"input_tokens":300,"output_tokens":40,"cache_read_input_tokens":100}}"#;

        parse_claude_stream_line(l1, "w1", &mut outcome);
        parse_claude_stream_line(l2, "w1", &mut outcome);
        parse_claude_stream_line(l3, "w1", &mut outcome);
        parse_claude_stream_line(l4, "w1", &mut outcome);

        assert_eq!(outcome.native_session_id.as_deref(), Some("sess-42"));
        assert_eq!(outcome.final_text, "Hi there");
        assert!((outcome.usage.cost_usd - 0.0042).abs() < 1e-6);
        assert_eq!(outcome.usage.input_tokens, 300);
        assert_eq!(outcome.usage.cache_read_tokens, 100);
    }

    /// A stand-in for `claude` that works on its first message until a btw or a stop comes.
    fn fake_claude(dir: &std::path::Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        std::fs::write(
            &path,
            r#"#!/bin/sh
delta() { printf '{"type":"stream_event","session_id":"s1","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"%s"}}}\n' "$1"; }
while IFS= read -r line; do
  case "$line" in
    *interrupt*) echo '{"type":"result","is_error":true,"result":"Request interrupted by user","session_id":"s1"}' ;;
    *btw*) delta "and the btw. "; echo '{"type":"result","is_error":false,"result":"","session_id":"s1","usage":{"input_tokens":5,"output_tokens":2}}' ;;
    *) delta "working on it. " ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().to_string()
    }

    fn request(
        dir: &std::path::Path,
        hub: &crate::providers::control::ControlHub,
    ) -> ProviderRequest {
        ProviderRequest {
            prompt: "do the thing".to_string(),
            model: "haiku".to_string(),
            effort: crate::config::EffortLevel::Low,
            permission_mode: PermissionMode::Yolo,
            workspace: dir.to_path_buf(),
            native_session_id: None,
            allowed_tools: Vec::new(),
            sandbox: false,
            permission_tx: None,
            control: Some(hub.clone()),
        }
    }

    async fn wait_live(hub: &crate::providers::control::ControlHub) {
        for _ in 0..200 {
            if hub.is_live("w") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the turn never became controllable");
    }

    #[tokio::test]
    async fn a_btw_reaches_claude_mid_turn() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::new(fake_claude(dir.path()));
        let hub = crate::providers::control::ControlHub::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let req = request(dir.path(), &hub);
        let turn = tokio::spawn(async move { adapter.run_turn("w", req, tx).await });
        wait_live(&hub).await;
        assert_eq!(
            hub.steer("w", "btw also this"),
            crate::providers::control::Delivery::Live
        );
        let out = turn.await.unwrap().unwrap();
        assert_eq!(out.final_text, "working on it. and the btw. ");
        assert!(out.error_message.is_none());
        assert!(!out.interrupted);
        assert_eq!(out.usage.input_tokens, 5);
        assert!(!hub.is_live("w"));
    }

    #[tokio::test]
    async fn a_stopped_claude_turn_keeps_its_text_and_is_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = ClaudeAdapter::new(fake_claude(dir.path()));
        let hub = crate::providers::control::ControlHub::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let req = request(dir.path(), &hub);
        let turn = tokio::spawn(async move { adapter.run_turn("w", req, tx).await });
        wait_live(&hub).await;
        assert!(hub.interrupt("w"));
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), turn)
            .await
            .expect("a stop ends the turn without waiting for the kill")
            .unwrap()
            .unwrap();
        assert!(out.interrupted);
        assert!(out.error_message.is_none());
        assert_eq!(out.final_text, "working on it. ");
        assert_eq!(out.native_session_id.as_deref(), Some("s1"));
    }

    #[test]
    fn reads_five_hour_and_weekly_limits_separately() {
        let mut outcome = TurnOutcome::default();
        let five = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.8,"resetsAt":1765735200}}"#;
        let week = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"seven_day_opus","utilization":35,"resetsAt":1766246400000}}"#;
        let quiet = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour"}}"#;
        let buckets: Vec<QuotaBucket> = [five, week, quiet]
            .iter()
            .flat_map(|l| parse_claude_stream_line(l, "w", &mut outcome))
            .flat_map(|ev| match ev {
                StreamEvent::Limits { buckets, .. } => buckets,
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].window, "5h");
        assert!((buckets[0].remaining_fraction - 0.2).abs() < 1e-9);
        assert_eq!(buckets[1].window, "weekly opus");
        assert!((buckets[1].remaining_fraction - 0.65).abs() < 1e-9);
        assert_eq!(buckets[1].reset_time.unwrap().timestamp(), 1766246400);
    }

    #[test]
    fn parses_and_formats_claude_control_permission_exchange() {
        let line = r#"{"type":"control_request","request_id":"req-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"cargo test"}}}"#;
        let (rid, tool, raw, summary) = parse_claude_control_request(line).unwrap();
        assert_eq!(rid, "req-1");
        assert_eq!(tool, "Bash");
        assert_eq!(summary, "cargo test");

        let allow = format_claude_control_response(&rid, PermissionDecision::AllowOnce, &raw);
        let parsed: Value = serde_json::from_str(allow.trim()).unwrap();
        assert_eq!(parsed["type"], "control_response");
        assert_eq!(parsed["response"]["request_id"], "req-1");
        assert_eq!(parsed["response"]["response"]["behavior"], "allow");
        assert_eq!(
            parsed["response"]["response"]["updatedInput"]["command"],
            "cargo test"
        );
    }
}
