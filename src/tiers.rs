//! Model tiers (cheap / mid / expensive) that restrict which models kern may pick.
//!
//! A tier maps each provider to name patterns (`*` is a wildcard), not fixed model ids,
//! so newly released models are picked up from the CLI's own model list.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use anyhow::Result;

use crate::config::{Config, EffortLevel, EffortTiers, ModelTarget};
use crate::quota::ProviderQuotaStatus;

/// tier name -> provider -> patterns, in order of preference.
pub type ModelTiers = BTreeMap<String, BTreeMap<String, Vec<String>>>;

const BUILTIN_ORDER: [&str; 3] = ["cheap", "mid", "expensive"];
const PROVIDER_ORDER: [&str; 3] = ["claude", "agy", "opencode"];
const EFFORT_SUFFIXES: [&str; 4] = ["-low", "-medium", "-high", "-xhigh"];

pub fn default_model_tiers() -> ModelTiers {
    let tier = |entries: &[(&str, &[&str])]| {
        entries
            .iter()
            .map(|(p, ms)| {
                (
                    p.to_string(),
                    ms.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    BTreeMap::from([
        (
            "cheap".to_string(),
            tier(&[
                ("claude", &["haiku"]),
                ("agy", &["gemini-*-hydrogen*", "*hydrogen*", "*flash*"]),
                ("opencode", &["opencode/*free*"]),
            ]),
        ),
        (
            "mid".to_string(),
            tier(&[
                ("claude", &["sonnet"]),
                ("agy", &["gemini-*-carbon*", "*carbon*"]),
                ("opencode", &["opencode/*free*"]),
            ]),
        ),
        (
            "expensive".to_string(),
            tier(&[
                ("claude", &["opus"]),
                ("agy", &["gemini-*-neon*", "*neon*"]),
            ]),
        ),
    ])
}

fn glob_match(pattern: &str, value: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let value = value.to_ascii_lowercase();
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == value;
    }
    let Some(mut rest) = value.strip_prefix(parts[0]) else {
        return false;
    };
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(parts[parts.len() - 1])
}

/// Compares names with digit runs as numbers, so `gemini-10` sorts after `gemini-9`.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    fn chunks(s: &str) -> Vec<(u64, String)> {
        let mut out: Vec<(u64, String)> = Vec::new();
        let mut digits = String::new();
        for c in s.chars() {
            if c.is_ascii_digit() {
                digits.push(c);
            } else {
                if !digits.is_empty() {
                    out.push((digits.parse().unwrap_or(u64::MAX), String::new()));
                    digits.clear();
                }
                out.push((0, c.to_string()));
            }
        }
        if !digits.is_empty() {
            out.push((digits.parse().unwrap_or(u64::MAX), String::new()));
        }
        out
    }
    chunks(a).cmp(&chunks(b))
}

fn split_effort(model: &str) -> (&str, &str) {
    for suffix in EFFORT_SUFFIXES {
        if let Some(base) = model.strip_suffix(suffix) {
            return (base, suffix);
        }
    }
    (model, "")
}

/// From the models matching one pattern: newest non-orchestrator family first,
/// then the closest effort variant.
fn pick_for_level(models: &[String], level: EffortLevel) -> Option<String> {
    let non_orch: Vec<&String> = models
        .iter()
        .filter(|m| !m.to_ascii_lowercase().contains("orchestrator"))
        .collect();
    let pool: Vec<&String> = if non_orch.is_empty() {
        models.iter().collect()
    } else {
        non_orch
    };
    let base = pool
        .iter()
        .map(|m| split_effort(m).0)
        .max_by(|a, b| natural_cmp(a, b))?;
    let preference = match level {
        EffortLevel::Low => ["-low", "-medium", "-high", "-xhigh"],
        EffortLevel::Medium => ["-medium", "-high", "-low", "-xhigh"],
        EffortLevel::High => ["-high", "-xhigh", "-medium", "-low"],
        EffortLevel::Deep => ["-xhigh", "-high", "-medium", "-low"],
    };
    let family: Vec<&String> = pool
        .into_iter()
        .filter(|m| split_effort(m).0 == base)
        .collect();
    preference
        .iter()
        .find_map(|s| family.iter().find(|m| split_effort(m).1 == *s))
        .or_else(|| family.first())
        .map(|m| (*m).clone())
}

impl Config {
    fn tier_patterns(&self) -> Option<&BTreeMap<String, Vec<String>>> {
        self.model_tiers.get(self.tier.as_deref()?)
    }

    /// Tier names in the order they are cycled through.
    pub fn tier_names(&self) -> Vec<String> {
        let mut names: Vec<String> = BUILTIN_ORDER
            .iter()
            .filter(|n| self.model_tiers.contains_key(**n))
            .map(|n| n.to_string())
            .collect();
        names.extend(
            self.model_tiers
                .keys()
                .filter(|k| !BUILTIN_ORDER.contains(&k.as_str()))
                .cloned(),
        );
        names
    }

    /// off -> cheap -> mid -> expensive -> (custom) -> off
    pub fn next_tier(&self) -> Option<String> {
        let names = self.tier_names();
        let next = match self.tier.as_ref() {
            None => 0,
            Some(t) => names.iter().position(|n| n == t).map_or(0, |i| i + 1),
        };
        names.get(next).cloned()
    }

    /// Whether the active tier permits this model. Everything is permitted without a tier.
    pub fn allows(&self, provider: &str, model: &str) -> bool {
        if self.tier.is_none() {
            return true;
        }
        self.tier_patterns()
            .and_then(|t| t.get(provider))
            .is_some_and(|patterns| patterns.iter().any(|p| glob_match(p, model)))
    }

    /// Models named elsewhere in the config, used when a CLI's model list is unavailable.
    fn configured_models(&self, provider: &str) -> Vec<String> {
        let mut out: Vec<String> = [
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
            EffortLevel::Deep,
        ]
        .into_iter()
        .flat_map(|l| self.tiers.targets_for(l))
        .filter(|t| t.provider == provider)
        .map(|t| t.model.clone())
        .collect();
        if let Some(p) = self.providers.get(provider) {
            out.push(p.default_model.clone());
        }
        out
    }

    fn resolve(
        &self,
        provider: &str,
        patterns: &[String],
        discovered: &[ModelTarget],
        level: EffortLevel,
    ) -> Option<String> {
        let mut known: Vec<String> = discovered
            .iter()
            .filter(|t| t.provider == provider)
            .map(|t| t.model.clone())
            .collect();
        if known.is_empty() {
            known = self.configured_models(provider);
        }
        for pattern in patterns {
            // An exact name (e.g. a claude alias) is trusted as written.
            if !pattern.contains('*') {
                return Some(pattern.clone());
            }
            let matches: Vec<String> = known
                .iter()
                .filter(|m| glob_match(pattern, m))
                .cloned()
                .collect();
            if let Some(model) = pick_for_level(&matches, level) {
                return Some(model);
            }
        }
        None
    }

    /// The config to route and execute with: unchanged without a tier, otherwise every
    /// automatic model choice is rewritten to the tier's models. Never save the result.
    pub fn scoped(&self, discovered: &[ModelTarget]) -> Result<Config> {
        let mut cfg = self.clone();
        let Some(name) = self.tier.as_deref() else {
            return Ok(cfg);
        };
        let Some(spec) = self.tier_patterns() else {
            anyhow::bail!(
                "Unknown model tier '{name}'. Available: {}",
                self.tier_names().join(", ")
            );
        };

        let mut providers: Vec<&str> = PROVIDER_ORDER
            .into_iter()
            .filter(|p| spec.contains_key(*p))
            .collect();
        providers.extend(
            spec.keys()
                .map(String::as_str)
                .filter(|p| !PROVIDER_ORDER.contains(p)),
        );

        let targets = |level: EffortLevel| -> Vec<ModelTarget> {
            providers
                .iter()
                .filter(|p| self.providers.get(**p).is_none_or(|c| c.enabled))
                .filter_map(|p| {
                    self.resolve(p, &spec[*p], discovered, level)
                        .map(|m| ModelTarget::new(*p, m, level))
                })
                .collect()
        };
        cfg.tiers = EffortTiers {
            low: targets(EffortLevel::Low),
            medium: targets(EffortLevel::Medium),
            high: targets(EffortLevel::High),
            deep: targets(EffortLevel::Deep),
        };
        if cfg.tiers.medium.is_empty() {
            anyhow::bail!(
                "No available model matches the '{name}' tier. Edit [model_tiers.{name}] in the config or use /tier off."
            );
        }

        for (provider, pcfg) in cfg.providers.iter_mut() {
            match cfg.tiers.medium.iter().find(|t| &t.provider == provider) {
                Some(t) => pcfg.default_model = t.model.clone(),
                None => pcfg.enabled = false,
            }
        }
        let single = &self.single_target;
        cfg.single_target = cfg.clamp(&single.provider, &single.model, single.effort);
        Ok(cfg)
    }

    /// Keeps a permitted model, otherwise substitutes the tier's model. Call on a scoped config.
    pub fn clamp(&self, provider: &str, model: &str, effort: EffortLevel) -> ModelTarget {
        if self.allows(provider, model) {
            return ModelTarget::new(provider, model, effort);
        }
        let tier = self.tiers.targets_for(effort);
        tier.iter()
            .find(|t| t.provider == provider)
            .or_else(|| tier.first())
            .cloned()
            .unwrap_or_else(|| ModelTarget::new(provider, model, effort))
    }

    /// Marks providers the active tier leaves out as ineligible. Call on a scoped config.
    pub fn scope_quotas(&self, quotas: &[ProviderQuotaStatus]) -> Vec<ProviderQuotaStatus> {
        let mut out = quotas.to_vec();
        if let Some(name) = self.tier.as_deref() {
            for q in &mut out {
                if !self.tiers.medium.iter().any(|t| t.provider == q.provider) {
                    q.eligible = false;
                    q.ineligible_reason = Some(format!("not in the '{name}' model tier"));
                }
            }
        }
        out
    }

    /// Human-readable summary of what each tier currently resolves to.
    pub fn describe_tiers(&self, discovered: &[ModelTarget]) -> String {
        let mut out = format!(
            "Active model tier: {}\n",
            self.tier.as_deref().unwrap_or("off (all models)")
        );
        for name in self.tier_names() {
            let mut probe = self.clone();
            probe.tier = Some(name.clone());
            let models = match probe.scoped(discovered) {
                Ok(c) => c
                    .tiers
                    .medium
                    .iter()
                    .map(ModelTarget::display_id)
                    .collect::<Vec<_>>()
                    .join(", "),
                Err(_) => "no matching models".to_string(),
            };
            out.push_str(&format!("  {name}: {models}\n"));
        }
        out.push_str(
            "Usage: /tier <name|off> (F4 cycles). Edit [model_tiers] in the config to change.",
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered(models: &[&str]) -> Vec<ModelTarget> {
        models
            .iter()
            .map(|m| ModelTarget::new("agy", *m, EffortLevel::Medium))
            .collect()
    }

    fn with_tier(name: &str) -> Config {
        Config {
            tier: Some(name.to_string()),
            ..Config::default()
        }
    }

    #[test]
    fn glob_and_natural_order() {
        assert!(glob_match("*hydrogen*", "gemini-4-hydrogen-low"));
        assert!(glob_match(
            "opencode/*free*",
            "opencode/muse-ember-1.1-free"
        ));
        assert!(!glob_match("haiku", "sonnet"));
        assert_eq!(natural_cmp("gemini-10", "gemini-9"), Ordering::Greater);
    }

    #[test]
    fn scoped_config_uses_newest_matching_model_per_effort() {
        let found = discovered(&[
            "gemini-4-hydrogen-low",
            "gemini-5-hydrogen-low",
            "gemini-5-hydrogen-high",
            "gemini-5-neon-high",
        ]);
        let cfg = with_tier("cheap").scoped(&found).unwrap();
        let agy = |v: &[ModelTarget]| {
            v.iter()
                .find(|t| t.provider == "agy")
                .unwrap()
                .model
                .clone()
        };
        assert_eq!(agy(&cfg.tiers.low), "gemini-5-hydrogen-low");
        assert_eq!(agy(&cfg.tiers.high), "gemini-5-hydrogen-high");
        assert_eq!(
            cfg.clamp("claude", "opus", EffortLevel::High).model,
            "haiku"
        );
        assert_eq!(
            cfg.clamp("agy", "gemini-5-neon-high", EffortLevel::Low)
                .model,
            "gemini-5-hydrogen-low"
        );
    }

    #[test]
    fn expensive_tier_drops_unlisted_providers_and_unknown_tier_fails() {
        let cfg = with_tier("expensive")
            .scoped(&discovered(&[
                "gemini-pro-orchestrator-neon",
                "gemini-4-neon-high",
                "gemini-4-neon-xhigh",
            ]))
            .unwrap();
        assert!(cfg.tiers.low.iter().all(|t| t.provider != "opencode"));
        assert!(!cfg.providers["opencode"].enabled);
        let agy_deep = cfg.tiers.deep.iter().find(|t| t.provider == "agy").unwrap();
        assert_eq!(agy_deep.model, "gemini-4-neon-xhigh");
        assert!(with_tier("nope").scoped(&[]).is_err());
    }
}
