use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode, RoutingMode};
use crate::providers::ProviderRegistry;
use crate::quota::{ProviderQuotaStatus, QuotaManager};

pub const ROUTER_JSON_SCHEMA: &str = r#"{
  "type": "object",
  "required": ["mode", "reason"],
  "properties": {
    "mode": { "type": "string", "enum": ["single", "decomposed"] },
    "reason": { "type": "string" },
    "effort": { "type": "string", "enum": ["low", "medium", "high", "deep"] },
    "provider": { "type": "string", "enum": ["agy", "claude", "opencode"] },
    "model": { "type": "string" },
    "subtasks": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["id", "title", "prompt", "read_only", "effort", "provider", "model"],
        "properties": {
          "id": { "type": "string" },
          "title": { "type": "string" },
          "prompt": { "type": "string" },
          "read_only": { "type": "boolean" },
          "effort": { "type": "string", "enum": ["low", "medium", "high", "deep"] },
          "provider": { "type": "string", "enum": ["agy", "claude", "opencode"] },
          "model": { "type": "string" },
          "depends_on": { "type": "array", "items": { "type": "string" } }
        }
      }
    }
  }
}"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subtask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub read_only: bool,
    #[serde(default)]
    pub effort: EffortLevel,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum RouteDecision {
    Single {
        effort: EffortLevel,
        target: ModelTarget,
        reason: String,
        routed_by: String,
    },
    Decomposed {
        reason: String,
        subtasks: Vec<Subtask>,
        routed_by: String,
    },
    /// Runs multiple providers simultaneously on the same prompt and synthesizes the results.
    Council {
        reason: String,
        members: Vec<ModelTarget>,
        synthesizer: Option<ModelTarget>,
    },
    /// Implements/answers with one specialist provider, then reviews with a different provider.
    Pipeline {
        reason: String,
        builder: ModelTarget,
        reviewer: ModelTarget,
    },
}

#[derive(Debug, Deserialize)]
struct RawRouteJson {
    mode: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    effort: EffortLevel,
    provider: Option<String>,
    model: Option<String>,
    #[serde(default)]
    subtasks: Vec<Subtask>,
}

pub struct Router {
    config: Config,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
}

impl Router {
    pub fn new(config: Config, registry: Arc<ProviderRegistry>, quota: Arc<QuotaManager>) -> Self {
        Self {
            config,
            registry,
            quota,
        }
    }

    pub async fn route(
        &self,
        user_prompt: &str,
        recent_context: &str,
        quotas: &[ProviderQuotaStatus],
        manual_override: Option<&ModelTarget>,
        forced_effort: Option<EffortLevel>,
        permission_mode: PermissionMode,
    ) -> RouteDecision {
        if let Some(target) = manual_override {
            return RouteDecision::Single {
                effort: forced_effort.unwrap_or(target.effort),
                target: target.clone(),
                reason: "Manual /use override".to_string(),
                routed_by: "manual".to_string(),
            };
        }

        if self.config.routing_mode == RoutingMode::Single {
            let mut target = self.config.single_target.clone();
            if let Some(eff) = forced_effort {
                target.effort = eff;
            }
            return RouteDecision::Single {
                effort: target.effort,
                target,
                reason: "Single-CLI wrapper mode (routing bypassed)".to_string(),
                routed_by: "single-mode".to_string(),
            };
        }

        // Providers outside the model tier may still classify the prompt, never do the work.
        let all_quotas = quotas;
        let scoped_quotas = self.config.scope_quotas(quotas);
        let quotas = scoped_quotas.as_slice();

        if self.config.routing_mode == RoutingMode::Council {
            let eff = forced_effort.unwrap_or(EffortLevel::Medium);
            let members = select_council_members(&self.config, quotas, eff);
            let synthesizer = select_eligible_target(&self.config, quotas, EffortLevel::Low);
            return RouteDecision::Council {
                reason: format!(
                    "Council mode — querying {} providers simultaneously and synthesizing",
                    members.len()
                ),
                members,
                synthesizer: Some(synthesizer),
            };
        }

        if self.config.routing_mode == RoutingMode::Pipeline {
            let eff = forced_effort.unwrap_or(EffortLevel::Medium);
            let (builder, reviewer) = select_pipeline_pair(&self.config, quotas, eff);
            return RouteDecision::Pipeline {
                reason: format!(
                    "Pipeline mode — {} builds, {} reviews diff & answer",
                    builder.display_id(),
                    reviewer.display_id()
                ),
                builder,
                reviewer,
            };
        }

        // Fast-path: bypass the extra LLM router CLI cold-start for obviously trivial/conversational prompts.
        // Uses quota-aware / free-tier preference so we don't always burn agy.
        if self.config.router.fast_path && forced_effort.is_none() && is_trivial_prompt(user_prompt)
        {
            let target = select_balanced_target(&self.config, quotas, EffortLevel::Low);
            return RouteDecision::Single {
                effort: EffortLevel::Low,
                target,
                reason: "Fast-path for short conversational prompt (free/highest-quota provider)"
                    .to_string(),
                routed_by: "fast-path".to_string(),
            };
        }

        let routing_prompt = self.build_routing_prompt(
            user_prompt,
            recent_context,
            quotas,
            forced_effort,
            permission_mode,
        );

        // Try [router.primary, ...router.fallbacks] in order, skipping ineligible providers.
        for candidate in self.config.router.candidates() {
            let Some(status) = all_quotas.iter().find(|q| q.provider == candidate.provider) else {
                continue;
            };
            if !status.eligible {
                continue;
            }
            let Some(adapter) = self.registry.get(&candidate.provider) else {
                continue;
            };

            let timeout = Duration::from_secs(self.config.router.timeout_secs);
            let call = tokio::time::timeout(
                timeout,
                adapter.run_router_json(&routing_prompt, ROUTER_JSON_SCHEMA, &candidate.model),
            )
            .await;

            match call {
                Ok(Ok(raw_json)) => {
                    if let Ok(decision) = parse_route_decision(
                        &raw_json,
                        &self.config,
                        quotas,
                        forced_effort,
                        permission_mode,
                        &candidate.display_id(),
                    ) {
                        return decision;
                    }
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    if crate::providers::looks_like_rate_limit(&msg) {
                        self.quota
                            .record_rate_limit(&candidate.provider, &msg, None);
                    }
                }
                Err(_) => {
                    // Timed out; proceed to next fallback router candidate.
                }
            }
        }

        // Graceful fallback if all LLM router candidates failed or were unavailable.
        let effort = forced_effort.unwrap_or(EffortLevel::Medium);
        let target = select_balanced_target(&self.config, quotas, effort);
        RouteDecision::Single {
            effort,
            target,
            reason: "Fallback to configured effort tier (all router candidates unavailable)"
                .to_string(),
            routed_by: "fallback".to_string(),
        }
    }

    fn build_routing_prompt(
        &self,
        user_prompt: &str,
        recent_context: &str,
        quotas: &[ProviderQuotaStatus],
        forced_effort: Option<EffortLevel>,
        permission_mode: PermissionMode,
    ) -> String {
        let mut providers_desc = String::new();
        for q in quotas {
            providers_desc.push_str(&format!(
                "- {} | eligible={} | status={}",
                q.provider,
                q.eligible,
                q.compact_summary()
            ));
            if let Some(ref why) = q.ineligible_reason {
                providers_desc.push_str(&format!(" ({why})"));
            }
            providers_desc.push('\n');
        }

        let mut tiers_desc = String::new();
        for level in [
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
            EffortLevel::Deep,
        ] {
            let list: Vec<String> = self
                .config
                .tiers
                .targets_for(level)
                .iter()
                .map(|t| t.display_id())
                .collect();
            tiers_desc.push_str(&format!("- {}: {}\n", level.as_str(), list.join(", ")));
        }

        let effort_hint = forced_effort
            .map(|e| format!("User forced effort level: {}.", e.as_str()))
            .unwrap_or_else(|| "Choose effort level (low, medium, high, deep).".to_string());

        let tier_rule = match self.config.tier {
            Some(ref t) => {
                format!("7. The user selected the '{t}' model tier: use ONLY tier table models.")
            }
            None => String::new(),
        };

        let perm_rule = match permission_mode {
            PermissionMode::Ask => {
                "8. Active permission mode is PLAN (read-only): every subtask MUST have read_only=true; do not schedule file edits."
            }
            PermissionMode::Code => {
                "8. Active permission mode is CODE (auto-edit): file edits are allowed."
            }
            PermissionMode::Yolo => {
                "8. Active permission mode is YOLO (full-auto): file edits and shell commands are allowed."
            }
        };

        format!(
            r#"You are the kern multi-CLI orchestrator router.
Decide how to execute the user's request across available coding CLIs, balancing provider specialties and remaining quotas.

Provider specialties:
- claude: best for code implementation, refactoring, debugging, tool-heavy agentic tasks, and quick reliable low-effort replies (haiku/sonnet/opus).
- agy (Gemini): best for large-context repo exploration, architecture planning, multimodal/web research, and fast reliable answers.
- opencode: use ONLY as a fallback when claude/agy are unavailable or low on quota, or for simple non-tool text tasks (free-tier models are unreliable at tool calling).

Rules:
1. Actively match the task to the best specialist provider AND prefer providers with higher remaining quota instead of defaulting to one provider.
2. Use mode="decomposed" whenever a task naturally spans 2+ roles (e.g. agy explores/plans -> claude implements -> opencode reviews/tests), assigning DIFFERENT providers to subtasks when eligible.
3. Use mode="single" for single-role focused prompts.
4. ONLY pick providers with eligible=true. Prefer models listed in the effort tier table below.
5. Keep reasons concise (1 sentence).
6. {effort_hint}
{tier_rule}
{perm_rule}

Available providers & live limits:
{providers_desc}
Configured effort tiers:
{tiers_desc}
Recent session context:
{recent_context}

User prompt:
{user_prompt}
"#
        )
    }
}

/// Detects short, clearly non-workspace conversational prompts that don't need a
/// separate LLM routing round-trip. Any prompt referencing code, files, errors,
/// or the current project goes through the full LLM router.
pub fn is_trivial_prompt(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || trimmed.len() > 75 || trimmed.contains('\n') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let non_trivial_markers = [
        "refactor",
        "implement",
        "architect",
        "migrate",
        "fix",
        "debug",
        "test",
        "review",
        "audit",
        "compare",
        "build",
        "create",
        "write",
        "edit",
        "delete",
        "update",
        "add ",
        "change",
        "run ",
        "check",
        "inspect",
        "analyze",
        "explain",
        "why ",
        "how ",
        "what does",
        "project",
        "repo",
        "code",
        "file",
        "bug",
        "error",
        "fail",
        "git",
        "src/",
        ".rs",
        ".ts",
        ".py",
        ".go",
        ".json",
        ".toml",
        "```",
        " and ",
    ];
    !non_trivial_markers.iter().any(|m| lower.contains(m))
}

/// Picks an eligible target for `effort`, balancing toward the eligible non-free-tier
/// provider with the highest remaining quota (keeping free-tier opencode as last-resort fallback).
pub fn select_balanced_target(
    config: &Config,
    quotas: &[ProviderQuotaStatus],
    effort: EffortLevel,
) -> ModelTarget {
    let tier = config.tiers.targets_for(effort);

    let mut best: Option<(&ModelTarget, f64)> = None;
    for target in tier {
        // Keep free-tier models as fallback only, never auto-selected ahead of reliable CLIs.
        if target.provider == "opencode" && target.model.to_ascii_lowercase().contains("free") {
            continue;
        }
        if let Some(q) = quotas
            .iter()
            .find(|q| q.provider == target.provider && q.eligible)
        {
            let rem = q.effective_remaining.unwrap_or(1.0);
            if best.is_none_or(|(_, b_rem)| rem > b_rem + 0.05) {
                best = Some((target, rem));
            }
        }
    }
    if let Some((t, _)) = best {
        return t.clone();
    }
    select_eligible_target(config, quotas, effort)
}

/// Picks one model per distinct eligible provider for parallel Council execution.
pub fn select_council_members(
    config: &Config,
    quotas: &[ProviderQuotaStatus],
    effort: EffortLevel,
) -> Vec<ModelTarget> {
    let mut members = Vec::new();
    let tier = config.tiers.targets_for(effort);

    for provider in ["claude", "agy", "opencode"] {
        let eligible =
            quotas.is_empty() || quotas.iter().any(|q| q.provider == provider && q.eligible);
        if !eligible {
            continue;
        }
        if let Some(t) = tier.iter().find(|t| t.provider == provider) {
            members.push(t.clone());
        } else if let Some(pcfg) = config.providers.get(provider) {
            if pcfg.enabled {
                members.push(ModelTarget::new(provider, &pcfg.default_model, effort));
            }
        }
    }

    if members.is_empty() {
        members.push(select_eligible_target(config, quotas, effort));
    }
    members
}

/// Picks a (builder, reviewer) pair from two distinct eligible providers when possible.
pub fn select_pipeline_pair(
    config: &Config,
    quotas: &[ProviderQuotaStatus],
    effort: EffortLevel,
) -> (ModelTarget, ModelTarget) {
    let members = select_council_members(config, quotas, effort);
    if members.len() >= 2 {
        (members[0].clone(), members[1].clone())
    } else {
        let only = members
            .into_iter()
            .next()
            .unwrap_or_else(|| select_eligible_target(config, quotas, effort));
        (only.clone(), only)
    }
}

pub fn select_eligible_target(
    config: &Config,
    quotas: &[ProviderQuotaStatus],
    effort: EffortLevel,
) -> ModelTarget {
    for target in config.tiers.targets_for(effort) {
        if quotas
            .iter()
            .any(|q| q.provider == target.provider && q.eligible)
        {
            return target.clone();
        }
    }
    // Any eligible provider at all
    if let Some(q) = quotas.iter().find(|q| q.eligible) {
        let model = config
            .providers
            .get(&q.provider)
            .map(|p| p.default_model.clone())
            .unwrap_or_default();
        return ModelTarget::new(&q.provider, model, effort);
    }
    // Last resort: first configured tier entry
    config
        .tiers
        .targets_for(effort)
        .first()
        .cloned()
        .unwrap_or_else(|| ModelTarget::new("agy", "gemini-4-carbon-medium", effort))
}

pub fn parse_route_decision(
    raw_json: &str,
    config: &Config,
    quotas: &[ProviderQuotaStatus],
    forced_effort: Option<EffortLevel>,
    permission_mode: PermissionMode,
    routed_by: &str,
) -> anyhow::Result<RouteDecision> {
    let parsed: RawRouteJson = serde_json::from_str(raw_json)?;
    if parsed.mode == "decomposed" && !parsed.subtasks.is_empty() {
        let mut sanitized = Vec::new();
        for mut st in parsed.subtasks {
            let eligible = quotas
                .iter()
                .any(|q| q.provider == st.provider && q.eligible);
            if !eligible {
                let fallback = select_eligible_target(config, quotas, st.effort);
                st.provider = fallback.provider;
                st.model = fallback.model;
            }
            let clamped = config.clamp(&st.provider, &st.model, st.effort);
            st.provider = clamped.provider;
            st.model = clamped.model;
            if permission_mode == PermissionMode::Ask {
                st.read_only = true;
            }
            sanitized.push(st);
        }
        return Ok(RouteDecision::Decomposed {
            reason: parsed.reason,
            subtasks: sanitized,
            routed_by: routed_by.to_string(),
        });
    }

    let effort = forced_effort.unwrap_or(parsed.effort);
    let chosen = match (parsed.provider, parsed.model) {
        (Some(p), Some(m))
            if !m.trim().is_empty() && quotas.iter().any(|q| q.provider == p && q.eligible) =>
        {
            config.clamp(&p, &m, effort)
        }
        _ => select_eligible_target(config, quotas, effort),
    };

    Ok(RouteDecision::Single {
        effort,
        target: chosen,
        reason: if parsed.reason.is_empty() {
            "Routed by effort".to_string()
        } else {
            parsed.reason
        },
        routed_by: routed_by.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn mock_quotas(agy_ok: bool, oc_ok: bool, claude_ok: bool) -> Vec<ProviderQuotaStatus> {
        [("agy", agy_ok), ("opencode", oc_ok), ("claude", claude_ok)]
            .into_iter()
            .map(|(p, ok)| ProviderQuotaStatus {
                provider: p.to_string(),
                installed: ok,
                enabled: ok,
                eligible: ok,
                ineligible_reason: if ok { None } else { Some("unavailable".into()) },
                buckets: vec![],
                today_cost_usd: 0.0,
                today_tokens: 0,
                five_hour_tokens: 0,
                weekly_tokens: 0,
                five_hour: Default::default(),
                weekly: Default::default(),
                daily_budget_usd: None,
                effective_remaining: Some(if ok { 0.9 } else { 0.0 }),
                cooldown: None,
                note: None,
                refreshed_at: Utc::now(),
            })
            .collect()
    }

    #[test]
    fn fast_path_detects_trivial_vs_coding_prompts() {
        assert!(is_trivial_prompt("hey is this working?"));
        assert!(is_trivial_prompt("Reply with exactly: KERN_OK"));
        assert!(!is_trivial_prompt("what does main.rs do?"));
        assert!(!is_trivial_prompt("why is this failing?"));
        assert!(!is_trivial_prompt(
            "refactor src/auth.rs and add unit tests"
        ));
        assert!(!is_trivial_prompt("fix the login bug in the backend"));
        assert!(!is_trivial_prompt("line 1\nline 2"));
    }

    #[test]
    fn parses_single_and_decomposed_routes_and_replaces_ineligible_provider() {
        let cfg = Config::default();
        let quotas = mock_quotas(false, true, true);

        let single_json = r#"{"mode":"single","reason":"Quick question","effort":"low","provider":"agy","model":"gemini-4-hydrogen-low"}"#;
        let d = parse_route_decision(
            single_json,
            &cfg,
            &quotas,
            None,
            PermissionMode::Code,
            "opencode:free",
        )
        .unwrap();
        match d {
            RouteDecision::Single { target, .. } => {
                // agy is ineligible -> should automatically pick claude (haiku) ahead of opencode free!
                assert_eq!(target.provider, "claude");
            }
            _ => panic!("expected single"),
        }

        let decomp_json = r#"{"mode":"decomposed","reason":"Split research and edit","subtasks":[{"id":"t1","title":"Audit","prompt":"Read code","read_only":true,"effort":"low","provider":"agy","model":"gemini-4-hydrogen-low"},{"id":"t2","title":"Edit","prompt":"Apply fix","read_only":false,"effort":"high","provider":"claude","model":"sonnet","depends_on":["t1"]}]}"#;
        let d2 = parse_route_decision(
            decomp_json,
            &cfg,
            &quotas,
            None,
            PermissionMode::Ask,
            "opencode:free",
        )
        .unwrap();
        match d2 {
            RouteDecision::Decomposed { subtasks, .. } => {
                assert_eq!(subtasks.len(), 2);
                assert_eq!(subtasks[0].provider, "claude");
                assert_eq!(subtasks[1].provider, "claude");
                // Read-only permission mode enforces read_only on all subtasks.
                assert!(subtasks.iter().all(|s| s.read_only));
            }
            _ => panic!("expected decomposed"),
        }
    }

    #[test]
    fn decomposed_subtask_clamps_provider_and_model_for_active_tier() {
        let cfg = Config {
            tier: Some("expensive".to_string()),
            ..Config::default()
        };
        let scoped = cfg
            .scoped(&[ModelTarget::new(
                "agy",
                "gemini-4-neon-high",
                EffortLevel::High,
            )])
            .unwrap();
        let quotas = scoped.scope_quotas(&mock_quotas(true, true, true));
        let json = r#"{"mode":"decomposed","reason":"Split","subtasks":[{"id":"t1","title":"Check","prompt":"Read","read_only":true,"effort":"low","provider":"opencode","model":"opencode/deepseek-v4.1-flash-free"}]}"#;
        let d = parse_route_decision(json, &scoped, &quotas, None, PermissionMode::Code, "test")
            .unwrap();
        match d {
            RouteDecision::Decomposed { subtasks, .. } => {
                assert_eq!(subtasks[0].provider, "claude");
                assert_eq!(subtasks[0].model, "opus");
            }
            _ => panic!("expected decomposed"),
        }
    }
}
