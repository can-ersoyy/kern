pub mod agy;
pub mod claude;
pub mod control;
pub mod opencode;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::{mpsc, oneshot};

use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode};
use crate::storage::UsageStats;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

#[derive(Debug)]
pub struct ToolPermissionRequest {
    pub provider: String,
    pub tool_name: String,
    pub input_summary: String,
    pub reply: oneshot::Sender<PermissionDecision>,
}

/// One choice an agent offered. `label` is both what the user sees and what gets sent back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOption {
    pub label: String,
    pub description: String,
}

/// A question with choices: from Claude's `AskUserQuestion`, or read out of a plan's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentQuestion {
    pub header: String,
    pub question: String,
    pub options: Vec<AgentOption>,
    pub multi_select: bool,
}

/// Questions a running turn asks the user. The turn waits on `reply`: one entry per question,
/// holding the chosen labels, or `None` when the user declined to answer.
#[derive(Debug)]
pub struct QuestionRequest {
    pub provider: String,
    pub questions: Vec<AgentQuestion>,
    pub reply: oneshot::Sender<Option<Vec<Vec<String>>>>,
}

/// What a turn sends the app while it runs: a tool approval, or questions to answer.
#[derive(Debug)]
pub enum InteractionRequest {
    Permission(ToolPermissionRequest),
    Question(QuestionRequest),
}

/// Carries both tool approvals and agent questions; the app answers each one.
pub type PermissionTx = mpsc::UnboundedSender<InteractionRequest>;

#[derive(Debug, Clone)]
pub struct ProviderRequest {
    pub prompt: String,
    pub model: String,
    pub effort: EffortLevel,
    pub permission_mode: PermissionMode,
    pub workspace: PathBuf,
    pub native_session_id: Option<String>,
    pub allowed_tools: Vec<String>,
    pub sandbox: bool,
    pub permission_tx: Option<PermissionTx>,
    /// Where the app sends btw messages and stop requests for this turn, keyed by worker id.
    pub control: Option<control::ControlHub>,
}

#[derive(Debug, Clone, Default)]
pub struct TurnOutcome {
    pub native_session_id: Option<String>,
    pub final_text: String,
    pub usage: UsageStats,
    pub duration_ms: u64,
    pub rate_limited: bool,
    pub rate_limit_retry_after_secs: Option<u64>,
    pub error_message: Option<String>,
    /// The user stopped this turn; what it produced so far is kept.
    pub interrupted: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum StreamEvent {
    SessionStarted {
        provider: String,
        native_session_id: String,
    },
    TextDelta {
        worker_id: String,
        delta: String,
    },
    ThinkingDelta {
        worker_id: String,
        delta: String,
    },
    ToolActivity {
        worker_id: String,
        name: String,
        summary: String,
    },
    Usage {
        worker_id: String,
        usage: UsageStats,
    },
    RateLimited {
        worker_id: String,
        provider: String,
        retry_after_secs: Option<u64>,
        message: String,
    },
    Completed {
        worker_id: String,
        outcome: TurnOutcome,
    },
    Failed {
        worker_id: String,
        error: String,
    },
    /// A btw message that reached the turn too late to be read; it should run as a follow-up.
    SteerUnsent {
        worker_id: String,
        text: String,
    },
    /// Usage limits the CLI reported mid-turn, one bucket per window (5h, weekly, ...).
    Limits {
        provider: String,
        buckets: Vec<QuotaBucket>,
    },
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct QuotaBucket {
    pub label: String,
    pub window: String,
    pub remaining_fraction: f64,
    pub reset_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default)]
pub struct LiveQuotaProbe {
    pub buckets: Vec<QuotaBucket>,
    pub today_cost_usd: Option<f64>,
    pub today_tokens: Option<u64>,
    pub summary_note: Option<String>,
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    #[allow(dead_code)]
    fn binary(&self) -> &str;
    fn is_available(&self) -> bool;

    async fn run_turn(
        &self,
        worker_id: &str,
        req: ProviderRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<TurnOutcome>;

    async fn run_router_json(&self, prompt: &str, schema: &str, model: &str) -> Result<String>;

    async fn probe_quota(&self) -> Result<Option<LiveQuotaProbe>>;

    async fn list_models(&self) -> Result<Vec<String>>;
}

pub struct ProviderRegistry {
    adapters: HashMap<String, Arc<dyn ProviderAdapter>>,
}

impl ProviderRegistry {
    pub fn from_config(config: &Config) -> Self {
        let mut adapters: HashMap<String, Arc<dyn ProviderAdapter>> = HashMap::new();
        adapters.insert(
            "agy".to_string(),
            Arc::new(agy::AgyAdapter::new(config.provider_binary("agy"))),
        );
        adapters.insert(
            "claude".to_string(),
            Arc::new(claude::ClaudeAdapter::new(config.provider_binary("claude"))),
        );
        adapters.insert(
            "opencode".to_string(),
            Arc::new(opencode::OpenCodeAdapter::new(
                config.provider_binary("opencode"),
                config
                    .providers
                    .get("opencode")
                    .and_then(|p| p.server_url.clone()),
            )),
        );
        Self { adapters }
    }

    #[cfg(test)]
    pub fn from_adapters(list: Vec<Arc<dyn ProviderAdapter>>) -> Self {
        let mut adapters = HashMap::new();
        for a in list {
            adapters.insert(a.name().to_string(), a);
        }
        Self { adapters }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters.get(name).cloned()
    }

    pub fn all(&self) -> Vec<Arc<dyn ProviderAdapter>> {
        let order = ["agy", "opencode", "claude"];
        let mut out = Vec::new();
        for key in order {
            if let Some(a) = self.adapters.get(key) {
                out.push(a.clone());
            }
        }
        for (k, v) in &self.adapters {
            if !order.contains(&k.as_str()) {
                out.push(v.clone());
            }
        }
        out
    }
}

/// Asks every installed CLI which models it currently offers.
pub async fn discover_models(registry: &ProviderRegistry) -> Vec<ModelTarget> {
    let mut all = Vec::new();
    for adapter in registry.all() {
        if !adapter.is_available() {
            continue;
        }
        let listing = tokio::time::timeout(Duration::from_secs(8), adapter.list_models()).await;
        if let Ok(Ok(models)) = listing {
            for m in models {
                let effort = if m.contains("xhigh") || m.contains("opus") {
                    EffortLevel::Deep
                } else if m.contains("high") || m.contains("sonnet") {
                    EffortLevel::High
                } else if m.contains("low") || m.contains("haiku") || m.contains("free") {
                    EffortLevel::Low
                } else {
                    EffortLevel::Medium
                };
                all.push(ModelTarget::new(adapter.name(), m, effort));
            }
        }
    }
    all
}

pub fn looks_like_rate_limit(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("429")
        || lower.contains("quota exceeded")
        || lower.contains("usage limit")
        || lower.contains("limit reached")
        || lower.contains("too many requests")
        || lower.contains("resource_exhausted")
}

/// Extracts the first balanced JSON object from a raw string (handles markdown code fences).
pub fn extract_json_object(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if v.is_object() {
            return Some(trimmed.to_string());
        }
    }

    let bytes = raw.as_bytes();
    let mut start = None;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escape = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start {
                        let candidate = &raw[s..=i];
                        if serde_json::from_str::<serde_json::Value>(candidate).is_ok() {
                            return Some(candidate.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}
