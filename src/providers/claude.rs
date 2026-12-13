use std::process::Stdio;
use std::time::Instant;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::config::PermissionMode;
use crate::providers::{
    extract_json_object, looks_like_rate_limit, LiveQuotaProbe, ProviderAdapter, ProviderRequest,
    StreamEvent, TurnOutcome,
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
                        let summary = block
                            .get("input")
                            .map(|i| i.to_string())
                            .unwrap_or_default();
                        events.push(StreamEvent::ToolActivity {
                            worker_id: worker_id.to_string(),
                            name,
                            summary: summary.chars().take(120).collect(),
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

        match req.permission_mode {
            PermissionMode::Ask => {
                cmd.arg("--permission-mode").arg("plan");
            }
            PermissionMode::Code => {
                cmd.arg("--permission-mode")
                    .arg("acceptEdits")
                    .arg("--permission-prompts")
                    .arg("none");
            }
            PermissionMode::Yolo => {
                cmd.arg("--permission-mode")
                    .arg("bypassPermissions")
                    .arg("--dangerously-skip-permissions");
            }
        }

        if let Some(ref sid) = req.native_session_id {
            cmd.arg("--resume").arg(sid);
        }

        cmd.arg(&req.prompt)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn {}", self.binary))?;
        let stdout = child.stdout.take().context("Missing claude stdout")?;
        let stderr = child.stderr.take().context("Missing claude stderr")?;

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
            for ev in parse_claude_stream_line(&line, worker_id, &mut outcome) {
                let _ = tx.send(ev);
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
}
