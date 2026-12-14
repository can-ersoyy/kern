use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use tokio::task::JoinSet;

use crate::config::Config;
use crate::providers::{LiveQuotaProbe, ProviderRegistry, QuotaBucket};
use crate::storage::{CooldownRecord, Storage, UsageStats};

/// One rolling limit window (5 hours or a week), as the sidebar shows it.
#[derive(Debug, Clone, Default)]
pub struct WindowLimit {
    /// Share of the window left, when the CLI reports it or a token cap is configured. When a
    /// CLI reports several limits for the same window (agy has one per model family), the
    /// tightest one.
    pub left: Option<f64>,
    pub resets: Option<DateTime<Utc>>,
    /// Tokens kern itself spent in the window.
    pub used_tokens: u64,
}

impl WindowLimit {
    fn from(buckets: &[&QuotaBucket], cap: Option<u64>, used_tokens: u64) -> Self {
        if let Some(b) = buckets
            .iter()
            .min_by(|a, b| a.remaining_fraction.total_cmp(&b.remaining_fraction))
        {
            return Self {
                left: Some(b.remaining_fraction.clamp(0.0, 1.0)),
                resets: b.reset_time,
                used_tokens,
            };
        }
        let left = cap
            .filter(|c| *c > 0)
            .map(|c| (c.saturating_sub(used_tokens) as f64 / c as f64).clamp(0.0, 1.0));
        Self {
            left,
            resets: None,
            used_tokens,
        }
    }
}

/// Whether a limit's window is the 5-hour one, else the weekly one, else neither.
fn is_five_hour(window: &str) -> bool {
    let w = window.to_ascii_lowercase();
    w.starts_with("5h") || w.contains("five")
}

fn is_weekly(window: &str) -> bool {
    let w = window.to_ascii_lowercase();
    w.contains("week") || w.contains("seven") || w.starts_with("7d")
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ProviderQuotaStatus {
    pub provider: String,
    pub installed: bool,
    pub enabled: bool,
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
    pub buckets: Vec<QuotaBucket>,
    pub today_cost_usd: f64,
    pub today_tokens: u64,
    pub five_hour_tokens: u64,
    pub weekly_tokens: u64,
    pub five_hour: WindowLimit,
    pub weekly: WindowLimit,
    pub daily_budget_usd: Option<f64>,
    pub effective_remaining: Option<f64>,
    pub cooldown: Option<CooldownRecord>,
    pub note: Option<String>,
    pub refreshed_at: DateTime<Utc>,
}

impl ProviderQuotaStatus {
    pub fn compact_summary(&self) -> String {
        if !self.installed {
            return "not installed".to_string();
        }
        if !self.enabled {
            return "disabled".to_string();
        }
        if let Some(ref cd) = self.cooldown {
            let rem = (cd.cooldown_until - Utc::now()).num_seconds().max(0);
            return format!("cooldown {}s", rem);
        }
        if let Some(frac) = self.effective_remaining {
            return format!("{:.0}% left", frac * 100.0);
        }
        if self.today_cost_usd > 0.0 {
            return format!("${:.3} today", self.today_cost_usd);
        }
        if self.today_tokens > 0 {
            return format!("{}k tok today", self.today_tokens / 1000);
        }
        "ready".to_string()
    }
}

pub struct QuotaManager {
    config: Config,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    /// Limits the CLIs reported during their turns, by provider, for those that have no usage
    /// command to ask.
    observed: Mutex<HashMap<String, Vec<QuotaBucket>>>,
}

/// Puts `bucket` in place of the one for the same window.
pub fn merge_bucket(buckets: &mut Vec<QuotaBucket>, bucket: QuotaBucket) {
    match buckets.iter_mut().find(|b| b.label == bucket.label) {
        Some(b) => *b = bucket,
        None => buckets.push(bucket),
    }
}

impl QuotaManager {
    pub fn new(config: Config, storage: Storage, registry: Arc<ProviderRegistry>) -> Self {
        Self {
            config,
            storage,
            registry,
            observed: Mutex::new(HashMap::new()),
        }
    }

    /// Remembers limits a CLI reported mid-turn.
    pub fn record_observed(&self, provider: &str, buckets: &[QuotaBucket]) {
        let mut observed = self.observed.lock().unwrap_or_else(|e| e.into_inner());
        let known = observed.entry(provider.to_string()).or_default();
        for b in buckets {
            merge_bucket(known, b.clone());
        }
    }

    /// Reported limits that still hold: a window that has reset says nothing anymore.
    fn observed_for(&self, provider: &str, now: DateTime<Utc>) -> Vec<QuotaBucket> {
        let observed = self.observed.lock().unwrap_or_else(|e| e.into_inner());
        observed
            .get(provider)
            .map(|list| {
                list.iter()
                    .filter(|b| b.reset_time.is_none_or(|t| t > now))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn snapshot(&self) -> Vec<ProviderQuotaStatus> {
        let adapters = self.registry.all();
        let mut set = JoinSet::new();

        for adapter in adapters {
            let name = adapter.name().to_string();
            let installed = adapter.is_available();
            set.spawn(async move {
                let probe = if installed {
                    tokio::time::timeout(Duration::from_secs(6), adapter.probe_quota())
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .flatten()
                } else {
                    None
                };
                (name, installed, probe)
            });
        }

        let mut probes = std::collections::HashMap::new();
        while let Some(Ok((name, installed, probe))) = set.join_next().await {
            probes.insert(name, (installed, probe));
        }

        let now = Utc::now();
        let since_5h = now - ChronoDuration::hours(5);
        let since_day = now - ChronoDuration::hours(24);
        let since_week = now - ChronoDuration::days(7);

        let mut statuses = Vec::new();
        for adapter in self.registry.all() {
            let name = adapter.name().to_string();
            let (installed, probe) = probes
                .remove(&name)
                .unwrap_or_else(|| (adapter.is_available(), None));
            let pcfg = self.config.providers.get(&name);
            let enabled = pcfg.map(|p| p.enabled).unwrap_or(true);
            let daily_budget = pcfg.and_then(|p| p.daily_budget_usd);
            let cap_5h = pcfg.and_then(|p| p.five_hour_token_cap);
            let cap_week = pcfg.and_then(|p| p.weekly_token_cap);
            let min_rem = pcfg.map(|p| p.min_remaining_fraction).unwrap_or(0.05);

            let ledger_5h = self
                .storage
                .usage_since(&name, since_5h)
                .unwrap_or_else(|_| UsageStats::default());
            let ledger_day = self
                .storage
                .usage_since(&name, since_day)
                .unwrap_or_else(|_| UsageStats::default());
            let ledger_week = self
                .storage
                .usage_since(&name, since_week)
                .unwrap_or_else(|_| UsageStats::default());

            let cooldown = self.storage.active_cooldown(&name).ok().flatten();

            let (mut buckets, today_cost_usd, today_tokens, note) = match probe {
                Some(LiveQuotaProbe {
                    buckets,
                    today_cost_usd,
                    today_tokens,
                    summary_note,
                }) => (
                    buckets,
                    today_cost_usd.unwrap_or(0.0).max(ledger_day.cost_usd),
                    today_tokens.unwrap_or(0).max(ledger_day.total_tokens()),
                    summary_note,
                ),
                None => (
                    Vec::new(),
                    ledger_day.cost_usd,
                    ledger_day.total_tokens(),
                    None,
                ),
            };

            if buckets.is_empty() {
                buckets = self.observed_for(&name, now);
            }
            // Shortest window first: 5h before weekly.
            buckets.sort_by_key(|b| !b.window.starts_with("5h"));

            let mut fractions: Vec<f64> = buckets.iter().map(|b| b.remaining_fraction).collect();
            if let Some(budget) = daily_budget {
                if budget > 0.0 {
                    fractions.push(((budget - today_cost_usd) / budget).clamp(0.0, 1.0));
                }
            }
            if let Some(cap) = cap_5h {
                if cap > 0 {
                    fractions.push(
                        ((cap.saturating_sub(ledger_5h.total_tokens())) as f64 / cap as f64)
                            .clamp(0.0, 1.0),
                    );
                }
            }
            if let Some(cap) = cap_week {
                if cap > 0 {
                    fractions.push(
                        ((cap.saturating_sub(ledger_week.total_tokens())) as f64 / cap as f64)
                            .clamp(0.0, 1.0),
                    );
                }
            }

            let pick = |f: fn(&str) -> bool| -> Vec<&QuotaBucket> {
                buckets.iter().filter(|b| f(&b.window)).collect()
            };
            let five_hour = WindowLimit::from(&pick(is_five_hour), cap_5h, ledger_5h.total_tokens());
            let weekly = WindowLimit::from(&pick(is_weekly), cap_week, ledger_week.total_tokens());

            let effective_remaining = fractions.into_iter().reduce(f64::min);

            let (eligible, ineligible_reason) = if !installed {
                (false, Some("CLI not installed".to_string()))
            } else if !enabled {
                (false, Some("Disabled in config".to_string()))
            } else if let Some(ref cd) = cooldown {
                (false, Some(format!("Cooldown: {}", cd.reason)))
            } else if let Some(rem) = effective_remaining {
                if rem < min_rem {
                    (
                        false,
                        Some(format!(
                            "Remaining quota {:.0}% below threshold {:.0}%",
                            rem * 100.0,
                            min_rem * 100.0
                        )),
                    )
                } else {
                    (true, None)
                }
            } else {
                (true, None)
            };

            statuses.push(ProviderQuotaStatus {
                provider: name,
                installed,
                enabled,
                eligible,
                ineligible_reason,
                buckets,
                today_cost_usd,
                today_tokens,
                five_hour_tokens: ledger_5h.total_tokens(),
                weekly_tokens: ledger_week.total_tokens(),
                five_hour,
                weekly,
                daily_budget_usd: daily_budget,
                effective_remaining,
                cooldown,
                note,
                refreshed_at: now,
            });
        }

        statuses
    }

    pub fn record_rate_limit(&self, provider: &str, reason: &str, retry_after_secs: Option<u64>) {
        let secs = retry_after_secs.unwrap_or(self.config.default_rate_limit_cooldown_secs);
        let _ = self.storage.set_cooldown(provider, reason, secs);
    }
}
