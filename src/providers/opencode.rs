use std::process::Stdio;
use std::time::Instant;

use anyhow::{Context, Result};
use async_trait::async_trait;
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
    StreamEvent, TurnOutcome,
};
use crate::setup::find_in_path;
use crate::storage::UsageStats;

pub struct OpenCodeAdapter {
    binary: String,
    server_url: Option<String>,
}

impl OpenCodeAdapter {
    pub fn new(binary: String, server_url: Option<String>) -> Self {
        Self { binary, server_url }
    }
}

#[derive(Debug, Deserialize)]
struct OpenCodeStats {
    #[serde(default)]
    cost: f64,
    #[serde(default)]
    tokens: OpenCodeStatsTokens,
}

#[derive(Debug, Default, Deserialize)]
struct OpenCodeStatsTokens {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    reasoning: u64,
}

pub fn parse_opencode_stats_json(raw: &str) -> Result<LiveQuotaProbe> {
    let stats: OpenCodeStats =
        serde_json::from_str(raw).context("Failed to parse `opencode stats --json`")?;
    let total_tokens = stats.tokens.input + stats.tokens.output + stats.tokens.reasoning;
    Ok(LiveQuotaProbe {
        buckets: Vec::new(),
        today_cost_usd: Some(stats.cost),
        today_tokens: Some(total_tokens),
        summary_note: Some("Today stats via `opencode stats --days 0 --json`".to_string()),
    })
}

pub fn parse_opencode_stream_line(
    line: &str,
    worker_id: &str,
    outcome: &mut TurnOutcome,
) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return events;
    };

    if let Some(sid) = v
        .get("sessionID")
        .or_else(|| v.get("session_id"))
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
    {
        if outcome.native_session_id.is_none() {
            outcome.native_session_id = Some(sid.to_string());
            events.push(StreamEvent::SessionStarted {
                provider: "opencode".to_string(),
                native_session_id: sid.to_string(),
            });
        }
    }

    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match kind {
        "text" => {
            if let Some(text) = v
                .get("part")
                .and_then(|p| p.get("text"))
                .or_else(|| v.get("text"))
                .and_then(|s| s.as_str())
            {
                outcome.final_text.push_str(text);
                events.push(StreamEvent::TextDelta {
                    worker_id: worker_id.to_string(),
                    delta: text.to_string(),
                });
            }
        }
        "reasoning" | "thinking" => {
            if let Some(text) = v
                .get("part")
                .and_then(|p| p.get("text"))
                .or_else(|| v.get("text"))
                .and_then(|s| s.as_str())
            {
                events.push(StreamEvent::ThinkingDelta {
                    worker_id: worker_id.to_string(),
                    delta: text.to_string(),
                });
            }
        }
        "tool_use" | "tool" => {
            let part = v.get("part").unwrap_or(&v);
            let name = part
                .get("tool")
                .or_else(|| part.get("name"))
                .and_then(|s| s.as_str())
                .unwrap_or("tool")
                .to_string();
            let summary = part
                .get("state")
                .and_then(|st| st.get("title").or_else(|| st.get("input")))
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
        "step_finish" => {
            let part = v.get("part").unwrap_or(&v);
            let tokens = part.get("tokens");
            let u = UsageStats {
                input_tokens: tokens
                    .and_then(|t| t.get("input"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
                output_tokens: tokens
                    .and_then(|t| t.get("output"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
                thinking_tokens: tokens
                    .and_then(|t| t.get("reasoning"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
                cache_read_tokens: tokens
                    .and_then(|t| t.get("cache"))
                    .and_then(|c| c.get("read"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
                cost_usd: part.get("cost").and_then(|c| c.as_f64()).unwrap_or(0.0),
            };
            if u.total_tokens() > 0 || u.cost_usd > 0.0 {
                outcome.usage.add_assign(&u);
                events.push(StreamEvent::Usage {
                    worker_id: worker_id.to_string(),
                    usage: outcome.usage.clone(),
                });
            }
        }
        "error" => {
            let msg = v
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(|m| m.as_str())
                        .or_else(|| e.as_str())
                })
                .or_else(|| v.get("message").and_then(|m| m.as_str()))
                .unwrap_or("opencode error")
                .to_string();
            if looks_like_rate_limit(&msg) {
                outcome.rate_limited = true;
                events.push(StreamEvent::RateLimited {
                    worker_id: worker_id.to_string(),
                    provider: "opencode".to_string(),
                    retry_after_secs: None,
                    message: msg.clone(),
                });
            }
            outcome.error_message = Some(msg);
        }
        _ => {}
    }

    events
}

#[async_trait]
impl ProviderAdapter for OpenCodeAdapter {
    fn name(&self) -> &'static str {
        "opencode"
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
            .arg("run")
            .arg("--format")
            .arg("json")
            .arg("--model")
            .arg(&req.model);

        match req.permission_mode {
            PermissionMode::Ask => {
                cmd.arg("--agent").arg("plan");
            }
            PermissionMode::Code | PermissionMode::Yolo => {
                cmd.arg("--auto");
            }
        }

        if let Some(ref url) = self.server_url {
            cmd.arg("--server").arg(url);
        }

        if let Some(ref sid) = req.native_session_id {
            cmd.arg("--session").arg(sid);
        }

        cmd.arg(&req.prompt)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn {}", self.binary))?;
        let stdout = child.stdout.take().context("Missing opencode stdout")?;
        let stderr = child.stderr.take().context("Missing opencode stderr")?;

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
        let mut total_tool_calls = 0usize;
        let mut consecutive_same_tool = 0usize;
        let mut last_tool_name = String::new();
        let mut loop_aborted = false;

        // opencode reads no input mid-turn, so it can be stopped but not steered.
        let mut control = req.control.as_ref().map(|hub| hub.attach(worker_id, false));
        let mut kill_at = None;
        loop {
            let line = tokio::select! {
                line = reader.next_line() => match line {
                    Ok(Some(line)) => line,
                    _ => break,
                },
                cmd = next_command(&mut control) => {
                    if cmd == TurnCommand::Interrupt && !outcome.interrupted {
                        outcome.interrupted = true;
                        send_interrupt_signal(&child).await;
                        kill_at = Some(tokio::time::Instant::now() + STOP_GRACE);
                    }
                    continue;
                }
                _ = sleep_until(kill_at) => {
                    kill_at = None;
                    let _ = child.start_kill();
                    continue;
                }
            };
            for ev in parse_opencode_stream_line(&line, worker_id, &mut outcome) {
                if let StreamEvent::ToolActivity { ref name, .. } = ev {
                    total_tool_calls += 1;
                    if *name == last_tool_name {
                        consecutive_same_tool += 1;
                    } else {
                        last_tool_name = name.clone();
                        consecutive_same_tool = 1;
                    }
                }
                let _ = tx.send(ev);
            }
            // Circuit breaker: abort models stuck spamming tool calls with no progress
            if consecutive_same_tool >= 6
                || (total_tool_calls >= 12 && outcome.final_text.trim().is_empty())
            {
                loop_aborted = true;
                let _ = child.kill().await;
                break;
            }
        }

        drop(control);
        let status = child.wait().await?;
        let stderr_text = stderr_handle.await.unwrap_or_default();
        outcome.duration_ms = start.elapsed().as_millis() as u64;

        if outcome.interrupted {
            outcome.error_message = None;
            return Ok(outcome);
        }
        if loop_aborted {
            outcome.error_message = Some(format!(
                "aborted tool-call loop ({total_tool_calls} tool calls without finishing)"
            ));
            return Ok(outcome);
        }

        if !status.success() {
            let msg = if !stderr_text.trim().is_empty() {
                stderr_text.trim().to_string()
            } else {
                outcome
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("opencode exited with status {status}"))
            };
            if looks_like_rate_limit(&msg) {
                outcome.rate_limited = true;
                let _ = tx.send(StreamEvent::RateLimited {
                    worker_id: worker_id.to_string(),
                    provider: "opencode".to_string(),
                    retry_after_secs: None,
                    message: msg.clone(),
                });
            }
            outcome.error_message = Some(msg);
        }

        Ok(outcome)
    }

    async fn run_router_json(&self, prompt: &str, schema: &str, model: &str) -> Result<String> {
        let full_prompt = format!(
            "{prompt}\n\nRespond ONLY with a valid JSON object matching this schema (no markdown fences, no commentary):\n{schema}"
        );
        let out = Command::new(&self.binary)
            .arg("run")
            .arg("--format")
            .arg("json")
            .arg("--archived")
            .arg("--agent")
            .arg("plan")
            .arg("--model")
            .arg(model)
            .arg(&full_prompt)
            .stdin(Stdio::null())
            .output()
            .await
            .context("Failed to run opencode router")?;

        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if !out.status.success() {
            anyhow::bail!("opencode router failed: {}", stderr.trim());
        }

        let mut outcome = TurnOutcome::default();
        for line in stdout.lines() {
            parse_opencode_stream_line(line, "router", &mut outcome);
        }

        extract_json_object(&outcome.final_text)
            .or_else(|| extract_json_object(&stdout))
            .context("Could not extract JSON routing decision from opencode output")
    }

    async fn probe_quota(&self) -> Result<Option<LiveQuotaProbe>> {
        if !self.is_available() {
            return Ok(None);
        }
        let out = Command::new(&self.binary)
            .arg("stats")
            .arg("--days")
            .arg("0")
            .arg("--cost")
            .arg("--json")
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Ok(None);
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        Ok(Some(parse_opencode_stats_json(&raw)?))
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
        let models = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && l.contains('/'))
            .map(ToString::to_string)
            .collect();
        Ok(models)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_opencode_stats_json() {
        let sample = r#"{"sessions":1,"prompts":3,"steps":6,"tokens":{"input":6058,"output":1134,"reasoning":1283,"cache":{"read":52280,"write":0}},"cost":0.12}"#;
        let probe = parse_opencode_stats_json(sample).unwrap();
        assert_eq!(probe.today_tokens, Some(6058 + 1134 + 1283));
        assert!((probe.today_cost_usd.unwrap() - 0.12).abs() < 1e-6);
    }

    #[test]
    fn parses_opencode_stream_events() {
        let mut outcome = TurnOutcome::default();
        let l1 = r#"{"type":"text","sessionID":"oc-9","part":{"text":"Hello from OpenCode"}}"#;
        let l2 = r#"{"type":"step_finish","sessionID":"oc-9","part":{"cost":0.0,"tokens":{"input":100,"output":25,"reasoning":10,"cache":{"read":50,"write":0}}}}"#;
        parse_opencode_stream_line(l1, "w1", &mut outcome);
        parse_opencode_stream_line(l2, "w1", &mut outcome);
        assert_eq!(outcome.native_session_id.as_deref(), Some("oc-9"));
        assert_eq!(outcome.final_text, "Hello from OpenCode");
        assert_eq!(outcome.usage.input_tokens, 100);
        assert_eq!(outcome.usage.thinking_tokens, 10);
    }
}
