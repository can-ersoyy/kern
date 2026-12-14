use std::process::Stdio;
use std::time::Instant;

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::DateTime;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::config::PermissionMode;
use crate::providers::control::{
    next_command, send_interrupt_signal, sleep_until, TurnCommand, STOP_GRACE,
};
use crate::providers::{
    extract_json_object, looks_like_rate_limit, LiveQuotaProbe, ProviderAdapter, ProviderRequest,
    QuotaBucket, StreamEvent, TurnOutcome,
};
use crate::setup::find_in_path;
use crate::storage::UsageStats;

pub struct AgyAdapter {
    binary: String,
}

impl AgyAdapter {
    pub fn new(binary: String) -> Self {
        Self { binary }
    }
}

#[derive(Debug, Deserialize)]
struct AgyUsageEnvelope {
    command: Option<AgyUsageCommand>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageCommand {
    data: Option<AgyUsageData>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageData {
    #[serde(default)]
    groups: Vec<AgyUsageGroup>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageGroup {
    name: String,
    #[serde(default)]
    buckets: Vec<AgyUsageBucket>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageBucket {
    #[allow(dead_code)]
    id: Option<String>,
    window: String,
    remaining_fraction: f64,
    reset_time: Option<String>,
}

pub fn parse_agy_usage_json(raw: &str) -> Result<LiveQuotaProbe> {
    let env: AgyUsageEnvelope =
        serde_json::from_str(raw).context("Failed to parse `agy usage --json` output")?;
    let mut buckets = Vec::new();

    if let Some(cmd) = env.command {
        if let Some(data) = cmd.data {
            for group in data.groups {
                let short_group = if group.name.to_ascii_lowercase().contains("gemini") {
                    "Gemini"
                } else if group.name.to_ascii_lowercase().contains("claude") {
                    "3P"
                } else {
                    group.name.as_str()
                };
                for b in group.buckets {
                    let reset_time = b
                        .reset_time
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&chrono::Utc));
                    buckets.push(QuotaBucket {
                        label: format!("{} {}", short_group, b.window),
                        window: b.window,
                        remaining_fraction: b.remaining_fraction.clamp(0.0, 1.0),
                        reset_time,
                    });
                }
            }
        }
    }

    Ok(LiveQuotaProbe {
        buckets,
        today_cost_usd: None,
        today_tokens: None,
        summary_note: Some("Live quota via `agy usage --json`".to_string()),
    })
}

pub fn parse_agy_stream_line(
    line: &str,
    worker_id: &str,
    outcome: &mut TurnOutcome,
) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        if !line.trim().is_empty() {
            outcome.final_text.push_str(line);
            outcome.final_text.push('\n');
            events.push(StreamEvent::TextDelta {
                worker_id: worker_id.to_string(),
                delta: format!("{line}\n"),
            });
        }
        return events;
    };

    if let Some(cid) = v
        .get("conversation_id")
        .or_else(|| v.get("session_id"))
        .or_else(|| v.get("step_update").and_then(|s| s.get("conversation_id")))
        .or_else(|| v.get("result").and_then(|r| r.get("conversation_id")))
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
    {
        if outcome.native_session_id.is_none() {
            outcome.native_session_id = Some(cid.to_string());
            events.push(StreamEvent::SessionStarted {
                provider: "agy".to_string(),
                native_session_id: cid.to_string(),
            });
        }
    }

    let usage_node = v
        .get("usage")
        .or_else(|| v.get("result").and_then(|r| r.get("usage")))
        .or_else(|| v.get("step_update").and_then(|s| s.get("usage")));

    if let Some(usage) = usage_node {
        let u = UsageStats {
            input_tokens: usage
                .get("input_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(0),
            output_tokens: usage
                .get("output_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(0),
            thinking_tokens: usage
                .get("thinking_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(0),
            cache_read_tokens: usage
                .get("cache_read_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(0),
            cost_usd: usage
                .get("cost_usd")
                .and_then(|n| n.as_f64())
                .unwrap_or(0.0),
        };
        if u.total_tokens() > 0 || u.cost_usd > 0.0 {
            outcome.usage = u.clone();
            events.push(StreamEvent::Usage {
                worker_id: worker_id.to_string(),
                usage: u,
            });
        }
    }

    // Handle `agy --output-format stream-json` envelope (`event: "init" | "step_update" | "result"`)
    if let Some(ev_name) = v.get("event").and_then(|e| e.as_str()) {
        match ev_name {
            "step_update" => {
                if let Some(su) = v.get("step_update") {
                    if let Some(delta) = su.get("text_delta").and_then(|s| s.as_str()) {
                        if !delta.is_empty() {
                            outcome.final_text.push_str(delta);
                            events.push(StreamEvent::TextDelta {
                                worker_id: worker_id.to_string(),
                                delta: delta.to_string(),
                            });
                        }
                    }
                    if let Some(tdelta) = su.get("thinking_delta").and_then(|s| s.as_str()) {
                        if !tdelta.is_empty() {
                            events.push(StreamEvent::ThinkingDelta {
                                worker_id: worker_id.to_string(),
                                delta: tdelta.to_string(),
                            });
                        }
                    }
                    let step_type = su.get("step_type").and_then(|s| s.as_str()).unwrap_or("");
                    let state = su.get("state").and_then(|s| s.as_str()).unwrap_or("");
                    if !step_type.is_empty()
                        && step_type != "user_input"
                        && step_type != "agent_response"
                        && state == "ACTIVE"
                    {
                        let summary = su
                            .get("tool_name")
                            .or_else(|| su.get("summary"))
                            .and_then(|s| s.as_str())
                            .unwrap_or(step_type)
                            .to_string();
                        events.push(StreamEvent::ToolActivity {
                            worker_id: worker_id.to_string(),
                            name: step_type.to_string(),
                            summary: summary.chars().take(120).collect(),
                        });
                    }
                }
            }
            "result" => {
                if let Some(res) = v.get("result") {
                    if let Some(resp) = res.get("response").and_then(|s| s.as_str()) {
                        if !resp.is_empty() && outcome.final_text.is_empty() {
                            outcome.final_text = resp.to_string();
                            events.push(StreamEvent::TextDelta {
                                worker_id: worker_id.to_string(),
                                delta: resp.to_string(),
                            });
                        }
                    }
                    if let Some(status) = res.get("status").and_then(|s| s.as_str()) {
                        if status.eq_ignore_ascii_case("ERROR")
                            || status.eq_ignore_ascii_case("FAILED")
                        {
                            let msg = res
                                .get("error")
                                .or_else(|| res.get("response"))
                                .and_then(|s| s.as_str())
                                .unwrap_or("agy execution failed")
                                .to_string();
                            if looks_like_rate_limit(&msg) {
                                outcome.rate_limited = true;
                                events.push(StreamEvent::RateLimited {
                                    worker_id: worker_id.to_string(),
                                    provider: "agy".to_string(),
                                    retry_after_secs: None,
                                    message: msg.clone(),
                                });
                            }
                            outcome.error_message = Some(msg);
                        }
                    }
                }
            }
            "error" => {
                let msg = v
                    .get("error")
                    .or_else(|| v.get("message"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("agy stream error")
                    .to_string();
                if looks_like_rate_limit(&msg) {
                    outcome.rate_limited = true;
                    events.push(StreamEvent::RateLimited {
                        worker_id: worker_id.to_string(),
                        provider: "agy".to_string(),
                        retry_after_secs: None,
                        message: msg.clone(),
                    });
                }
                outcome.error_message = Some(msg);
            }
            _ => {}
        }
        return events;
    }

    let event_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match event_type {
        "text" | "delta" | "content_delta" | "assistant_delta" => {
            if let Some(delta) = v
                .get("delta")
                .or_else(|| v.get("text"))
                .or_else(|| v.get("content"))
                .and_then(|s| s.as_str())
            {
                outcome.final_text.push_str(delta);
                events.push(StreamEvent::TextDelta {
                    worker_id: worker_id.to_string(),
                    delta: delta.to_string(),
                });
            }
        }
        "thinking" | "thought" => {
            if let Some(delta) = v
                .get("delta")
                .or_else(|| v.get("text"))
                .and_then(|s| s.as_str())
            {
                events.push(StreamEvent::ThinkingDelta {
                    worker_id: worker_id.to_string(),
                    delta: delta.to_string(),
                });
            }
        }
        "tool_call" | "tool_use" => {
            let name = v
                .get("name")
                .or_else(|| v.get("tool"))
                .and_then(|s| s.as_str())
                .unwrap_or("tool")
                .to_string();
            let summary = v
                .get("summary")
                .or_else(|| v.get("input"))
                .map(|val| {
                    if let Some(s) = val.as_str() {
                        s.to_string()
                    } else {
                        val.to_string()
                    }
                })
                .unwrap_or_default();
            events.push(StreamEvent::ToolActivity {
                worker_id: worker_id.to_string(),
                name,
                summary: summary.chars().take(120).collect(),
            });
        }
        "error" => {
            let msg = v
                .get("error")
                .or_else(|| v.get("message"))
                .and_then(|s| s.as_str())
                .unwrap_or("agy error")
                .to_string();
            if looks_like_rate_limit(&msg) {
                outcome.rate_limited = true;
                events.push(StreamEvent::RateLimited {
                    worker_id: worker_id.to_string(),
                    provider: "agy".to_string(),
                    retry_after_secs: None,
                    message: msg.clone(),
                });
            }
            outcome.error_message = Some(msg);
        }
        _ => {
            // Final JSON envelope style: {"status":"SUCCESS","response":"..."}
            if let Some(resp) = v.get("response").and_then(|s| s.as_str()) {
                if !resp.is_empty() && outcome.final_text.is_empty() {
                    outcome.final_text = resp.to_string();
                    events.push(StreamEvent::TextDelta {
                        worker_id: worker_id.to_string(),
                        delta: resp.to_string(),
                    });
                }
            }
            if let Some(status) = v.get("status").and_then(|s| s.as_str()) {
                if status.eq_ignore_ascii_case("ERROR") || status.eq_ignore_ascii_case("FAILED") {
                    let msg = v
                        .get("error")
                        .or_else(|| v.get("response"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("agy execution failed")
                        .to_string();
                    if looks_like_rate_limit(&msg) {
                        outcome.rate_limited = true;
                        events.push(StreamEvent::RateLimited {
                            worker_id: worker_id.to_string(),
                            provider: "agy".to_string(),
                            retry_after_secs: None,
                            message: msg.clone(),
                        });
                    }
                    outcome.error_message = Some(msg);
                }
            }
        }
    }

    events
}

#[async_trait]
impl ProviderAdapter for AgyAdapter {
    fn name(&self) -> &'static str {
        "agy"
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
        let start = Instant::now();
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(&req.workspace)
            .arg("--output-format")
            .arg("stream-json")
            .arg("--model")
            .arg(&req.model);
        if !model_sets_effort(&req.model) {
            cmd.arg("--effort").arg(req.effort.cli_effort_arg());
        }

        match req.permission_mode {
            PermissionMode::Ask => {
                cmd.arg("--mode").arg("plan");
            }
            PermissionMode::Code => {
                cmd.arg("--mode").arg("accept-edits");
            }
            PermissionMode::Yolo => {
                cmd.arg("--mode")
                    .arg("auto")
                    .arg("--dangerously-skip-permissions");
            }
        }

        if req.sandbox {
            cmd.arg("--sandbox");
        }

        if let Some(ref sid) = req.native_session_id {
            cmd.arg("--resume").arg(sid);
        }

        cmd.arg("-p")
            .arg(&req.prompt)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn {}", self.binary))?;

        let stdout = child.stdout.take().context("Missing agy stdout")?;
        let stderr = child.stderr.take().context("Missing agy stderr")?;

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
        // agy reads no input mid-turn, so it can be stopped but not steered.
        let mut control = req.control.as_ref().map(|hub| hub.attach(worker_id, false));
        let mut kill_at = None;
        loop {
            tokio::select! {
                line = reader.next_line() => match line {
                    Ok(Some(line)) => {
                        for ev in parse_agy_stream_line(&line, worker_id, &mut outcome) {
                            let _ = tx.send(ev);
                        }
                    }
                    _ => break,
                },
                cmd = next_command(&mut control) => {
                    if cmd == TurnCommand::Interrupt && !outcome.interrupted {
                        outcome.interrupted = true;
                        send_interrupt_signal(&child).await;
                        kill_at = Some(tokio::time::Instant::now() + STOP_GRACE);
                    }
                }
                _ = sleep_until(kill_at) => {
                    kill_at = None;
                    let _ = child.start_kill();
                }
            }
        }
        drop(control);

        let status = child.wait().await?;
        let stderr_text = stderr_handle.await.unwrap_or_default();
        outcome.duration_ms = start.elapsed().as_millis() as u64;

        if outcome.interrupted {
            outcome.error_message = None;
        } else if !status.success() {
            let msg = if !stderr_text.trim().is_empty() {
                stderr_text.trim().to_string()
            } else {
                outcome
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("agy exited with status {status}"))
            };
            if looks_like_rate_limit(&msg) {
                outcome.rate_limited = true;
                let _ = tx.send(StreamEvent::RateLimited {
                    worker_id: worker_id.to_string(),
                    provider: "agy".to_string(),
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
            .arg("--output-format")
            .arg("json")
            .arg("--model")
            .arg(model)
            .args(
                (!model_sets_effort(model))
                    .then_some(["--effort", "medium"])
                    .into_iter()
                    .flatten(),
            )
            .arg("--mode")
            .arg("plan")
            .arg("--disable-slash-commands")
            .arg("--json-schema")
            .arg(schema)
            .arg("-p")
            .arg(prompt)
            .stdin(Stdio::null())
            .output()
            .await
            .context("Failed to run agy router")?;

        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if !out.status.success() {
            anyhow::bail!("agy router failed: {}", stderr.trim());
        }

        if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
            if let Some(resp) = v.get("response").and_then(|r| r.as_str()) {
                if let Some(json) = extract_json_object(resp) {
                    return Ok(json);
                }
            }
        }
        extract_json_object(&stdout)
            .context("Could not extract JSON routing decision from agy output")
    }

    async fn probe_quota(&self) -> Result<Option<LiveQuotaProbe>> {
        if !self.is_available() {
            return Ok(None);
        }
        let out = Command::new(&self.binary)
            .arg("usage")
            .arg("--json")
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Ok(None);
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        Ok(Some(parse_agy_usage_json(&raw)?))
    }

    async fn list_models(&self) -> Result<Vec<String>> {
        if !self.is_available() {
            return Ok(Vec::new());
        }
        let out = Command::new(&self.binary)
            .arg("models")
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(parse_agy_models_output(&text))
    }
}

pub fn parse_agy_models_output(text: &str) -> Vec<String> {
    let mut models = Vec::new();
    for raw_line in text.lines() {
        // Strip carriage-return spinner updates (e.g. "\r⠋ Fetching...\rgemini-4-neon-high  ...")
        let line = raw_line.rsplit('\r').next().unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with("Fetching") {
            continue;
        }
        let first = line
            .split(|c: char| c == '\t' || c.is_whitespace())
            .next()
            .unwrap_or("")
            .trim();
        if first.is_empty()
            || first.starts_with("Fetching")
            || !first
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
        {
            continue;
        }
        if !models.iter().any(|m| m == first) {
            models.push(first.to_string());
        }
    }
    models
}

/// agy rejects `--effort` next to a model whose name already fixes one.
fn model_sets_effort(model: &str) -> bool {
    model.rsplit_once('-').is_some_and(|(_, tail)| {
        matches!(tail, "none" | "low" | "medium" | "high" | "xhigh" | "max")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_flag_is_only_for_models_without_one() {
        assert!(model_sets_effort("gemini-4-hydrogen-low"));
        assert!(!model_sets_effort("gemini-4-hydrogen"));
        assert!(!model_sets_effort("claude-sonnet-5"));
    }

    #[test]
    fn parses_real_agy_usage_json() {
        let sample = r#"{"conversation_id":"","status":"SUCCESS","response":"","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.988,"reset_time":"2026-12-20T12:17:04Z"},{"id":"gemini-5h","window":"5h","remaining_fraction":0.973,"reset_time":"2026-12-13T19:08:51Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","window":"weekly","remaining_fraction":1.0}]}]}}}"#;
        let probe = parse_agy_usage_json(sample).unwrap();
        assert_eq!(probe.buckets.len(), 3);
        assert_eq!(probe.buckets[0].label, "Gemini weekly");
        assert!((probe.buckets[0].remaining_fraction - 0.988).abs() < 1e-4);
        assert!(probe.buckets[0].reset_time.is_some());
    }

    #[test]
    fn parses_agy_stream_response_and_usage() {
        let mut outcome = TurnOutcome::default();
        let l1 = r#"{"event":"init","conversation_id":"conv-123"}"#;
        let l2 = r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","state":"ACTIVE","step_type":"agent_response","text_delta":"KERN"}}"#;
        let l3 = r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","state":"ACTIVE","step_type":"agent_response","text_delta":"_OK"}}"#;
        let l4 = r#"{"event":"result","result":{"conversation_id":"conv-123","status":"SUCCESS","response":"KERN_OK","usage":{"input_tokens":50,"output_tokens":10,"thinking_tokens":5,"cache_read_tokens":20}}}"#;

        parse_agy_stream_line(l1, "w1", &mut outcome);
        parse_agy_stream_line(l2, "w1", &mut outcome);
        parse_agy_stream_line(l3, "w1", &mut outcome);
        let events = parse_agy_stream_line(l4, "w1", &mut outcome);
        assert_eq!(outcome.native_session_id.as_deref(), Some("conv-123"));
        assert_eq!(outcome.final_text, "KERN_OK");
        assert_eq!(outcome.usage.input_tokens, 50);
        assert_eq!(outcome.usage.thinking_tokens, 5);
        assert!(!events.is_empty());
    }

    #[test]
    fn parses_agy_models_with_spinner_tabs_and_spaces() {
        let tty_out = "\r⠋ Fetching available models...\r⠙ Fetching available models...\rgemini-4-neon-high             Gemini 4 Neon (High)\ngemini-4-carbon-medium\tGemini 4 Carbon (Medium)\nFetching available models...\nclaude-sonnet-5-5-high         Claude Sonnet 5.5 (High)\n";
        let models = parse_agy_models_output(tty_out);
        assert_eq!(
            models,
            vec![
                "gemini-4-neon-high",
                "gemini-4-carbon-medium",
                "claude-sonnet-5-5-high",
            ]
        );
    }
}
