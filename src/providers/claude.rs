use std::process::Stdio;
use std::time::Instant;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::config::PermissionMode;
use crate::providers::{
    extract_json_object, looks_like_rate_limit, LiveQuotaProbe, PermissionDecision,
    ProviderAdapter, ProviderRequest, StreamEvent, ToolPermissionRequest, TurnOutcome,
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

        if interactive_perms {
            cmd.arg("--input-format")
                .arg("stream-json")
                .arg("--permission-mode")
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

        if interactive_perms {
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
        let mut child_stdin = if interactive_perms {
            child.stdin.take()
        } else {
            None
        };
        let stdout = child.stdout.take().context("Missing claude stdout")?;
        let stderr = child.stderr.take().context("Missing claude stderr")?;

        if let Some(ref mut stdin) = child_stdin {
            let user_msg = json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": req.prompt,
                }
            });
            let mut line = user_msg.to_string();
            line.push('\n');
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await?;
        }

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
        while let Ok(Some(line)) = reader.next_line().await {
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
                    if let Some(ref mut stdin) = child_stdin {
                        let resp_line =
                            format_claude_control_response(&request_id, decision, &raw_input);
                        let _ = stdin.write_all(resp_line.as_bytes()).await;
                        let _ = stdin.flush().await;
                    }
                    continue;
                }
            }

            let is_result = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|v| {
                    v.get("type")
                        .and_then(|t| t.as_str())
                        .map(|s| s == "result")
                })
                .unwrap_or(false);

            for ev in parse_claude_stream_line(&line, worker_id, &mut outcome) {
                let _ = tx.send(ev);
            }

            if is_result {
                // Close stdin so bidirectional stream-json exits cleanly after the turn completes.
                child_stdin.take();
            }
        }

        let status = child.wait().await?;
        let stderr_text = stderr_handle.await.unwrap_or_default();
        outcome.duration_ms = start.elapsed().as_millis() as u64;

        if !status.success() {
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
