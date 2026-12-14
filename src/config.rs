use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::tiers::{default_model_tiers, ModelTiers};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoutingMode {
    #[default]
    Multi,
    Council,
    Pipeline,
    Single,
}

impl RoutingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Multi => "multi",
            Self::Council => "council",
            Self::Pipeline => "pipeline",
            Self::Single => "single",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Multi => Self::Council,
            Self::Council => Self::Pipeline,
            Self::Pipeline => Self::Single,
            Self::Single => Self::Multi,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Multi => Self::Single,
            Self::Council => Self::Multi,
            Self::Pipeline => Self::Council,
            Self::Single => Self::Pipeline,
        }
    }
}

impl fmt::Display for RoutingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoutingMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "multi" | "auto" | "orchestrate" | "router" => Ok(Self::Multi),
            "council" | "parallel" | "compare" => Ok(Self::Council),
            "pipeline" | "review" | "build-review" => Ok(Self::Pipeline),
            "single" | "direct" | "wrapper" => Ok(Self::Single),
            other => anyhow::bail!(
                "Unknown routing mode '{other}'. Expected: multi, council, pipeline, single"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionMode {
    Ask,
    #[default]
    Code,
    Yolo,
}

impl PermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Code => "code",
            Self::Yolo => "yolo",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Ask => "PLAN (read-only)",
            Self::Code => "CODE (auto-edit)",
            Self::Yolo => "YOLO (full-auto)",
        }
    }

    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Ask => "PLAN",
            Self::Code => "CODE",
            Self::Yolo => "YOLO",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::Ask => Self::Code,
            Self::Code => Self::Yolo,
            Self::Yolo => Self::Ask,
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" | "plan" | "readonly" | "read-only" => Ok(Self::Ask),
            "code" | "edit" | "auto-edit" => Ok(Self::Code),
            "yolo" | "auto" | "full-auto" => Ok(Self::Yolo),
            other => anyhow::bail!("Unknown permission mode '{other}'. Expected: ask, code, yolo"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Low,
    #[default]
    Medium,
    High,
    Deep,
}

impl EffortLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Deep => "deep",
        }
    }

    pub fn cli_effort_arg(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Deep => "max",
        }
    }
}

impl fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EffortLevel {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" | "fast" | "trivial" => Ok(Self::Low),
            "medium" | "med" | "standard" => Ok(Self::Medium),
            "high" | "hard" => Ok(Self::High),
            "deep" | "max" | "xhigh" => Ok(Self::Deep),
            other => {
                anyhow::bail!("Unknown effort level '{other}'. Expected: low, medium, high, deep")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTarget {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub effort: EffortLevel,
}

impl ModelTarget {
    pub fn new(provider: impl Into<String>, model: impl Into<String>, effort: EffortLevel) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            effort,
        }
    }

    pub fn display_id(&self) -> String {
        format!("{}:{}", self.provider, self.model)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouterConfig {
    pub primary: ModelTarget,
    #[serde(default)]
    pub fallbacks: Vec<ModelTarget>,
    #[serde(default = "default_router_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_true")]
    pub confirm_multi_cli: bool,
    /// Skip the LLM router call for short, obviously trivial/conversational prompts.
    #[serde(default = "default_true")]
    pub fast_path: bool,
    /// Ask for user consent whenever automatic routing switches to a different model.
    #[serde(default)]
    pub confirm_model_switch: bool,
    /// Ask for user consent before using high/deep effort or expensive flagship models.
    #[serde(default = "default_true")]
    pub confirm_expensive: bool,
}

fn default_router_timeout() -> u64 {
    25
}

fn default_true() -> bool {
    true
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            primary: ModelTarget::new("agy", "gemini-4-hydrogen-medium", EffortLevel::Medium),
            fallbacks: vec![
                ModelTarget::new(
                    "opencode",
                    "opencode/muse-ember-1.1-free",
                    EffortLevel::Medium,
                ),
                ModelTarget::new("claude", "haiku", EffortLevel::Low),
            ],
            timeout_secs: default_router_timeout(),
            confirm_multi_cli: true,
            fast_path: true,
            confirm_model_switch: false,
            confirm_expensive: true,
        }
    }
}

impl RouterConfig {
    pub fn candidates(&self) -> Vec<ModelTarget> {
        let mut list = Vec::with_capacity(1 + self.fallbacks.len());
        list.push(self.primary.clone());
        list.extend(self.fallbacks.iter().cloned());
        list
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub binary: String,
    pub default_model: String,
    #[serde(default)]
    pub daily_budget_usd: Option<f64>,
    #[serde(default)]
    pub five_hour_token_cap: Option<u64>,
    #[serde(default)]
    pub weekly_token_cap: Option<u64>,
    /// Minimum remaining fraction (0.0..=1.0) required before routing avoids this provider.
    #[serde(default = "default_min_remaining_fraction")]
    pub min_remaining_fraction: f64,
    /// Optional server URL for warm-backend attachment (e.g. `opencode serve` URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
}

fn default_min_remaining_fraction() -> f64 {
    0.05
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffortTiers {
    pub low: Vec<ModelTarget>,
    pub medium: Vec<ModelTarget>,
    pub high: Vec<ModelTarget>,
    pub deep: Vec<ModelTarget>,
}

impl Default for EffortTiers {
    fn default() -> Self {
        Self {
            low: vec![
                ModelTarget::new("claude", "haiku", EffortLevel::Low),
                ModelTarget::new("agy", "gemini-4-hydrogen-low", EffortLevel::Low),
                ModelTarget::new("opencode", "opencode/muse-ember-1.1-free", EffortLevel::Low),
            ],
            medium: vec![
                ModelTarget::new("claude", "sonnet", EffortLevel::Medium),
                ModelTarget::new("agy", "gemini-4-carbon-medium", EffortLevel::Medium),
                ModelTarget::new(
                    "opencode",
                    "opencode/muse-ember-1.1-free",
                    EffortLevel::Medium,
                ),
            ],
            high: vec![
                ModelTarget::new("claude", "sonnet", EffortLevel::High),
                ModelTarget::new("agy", "gemini-4-neon-high", EffortLevel::High),
                ModelTarget::new(
                    "opencode",
                    "opencode/muse-ember-1.1-free",
                    EffortLevel::High,
                ),
            ],
            deep: vec![
                ModelTarget::new("claude", "opus", EffortLevel::Deep),
                ModelTarget::new("agy", "gemini-4-neon-xhigh", EffortLevel::Deep),
                ModelTarget::new(
                    "opencode",
                    "opencode/muse-ember-1.1-free",
                    EffortLevel::Deep,
                ),
            ],
        }
    }
}

impl EffortTiers {
    pub fn targets_for(&self, level: EffortLevel) -> &[ModelTarget] {
        match level {
            EffortLevel::Low => &self.low,
            EffortLevel::Medium => &self.medium,
            EffortLevel::High => &self.high,
            EffortLevel::Deep => &self.deep,
        }
    }
}

/// Hands-free mode: local speech-to-text through whisper.cpp.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceConfig {
    /// Recorder to use (`pw-record`, `parecord` or `arecord`); unset picks the first one on PATH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorder: Option<String>,
    /// whisper.cpp CLI binary (name on PATH or a path).
    #[serde(default = "default_whisper_bin")]
    pub whisper_bin: String,
    /// Path to a whisper.cpp ggml model file. Required for hands-free mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<PathBuf>,
    /// Spoken language code, or `auto` to detect it.
    #[serde(default = "default_voice_language")]
    pub language: String,
    /// Longest clip recorded before it is transcribed automatically.
    #[serde(default = "default_voice_max_seconds")]
    pub max_seconds: u64,
}

fn default_whisper_bin() -> String {
    "whisper-cli".to_string()
}

fn default_voice_language() -> String {
    "auto".to_string()
}

fn default_voice_max_seconds() -> u64 {
    60
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            recorder: None,
            whisper_bin: default_whisper_bin(),
            model: None,
            language: default_voice_language(),
            max_seconds: default_voice_max_seconds(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub default_mode: PermissionMode,
    #[serde(default)]
    pub routing_mode: RoutingMode,
    #[serde(default = "default_single_target")]
    pub single_target: ModelTarget,
    #[serde(default)]
    pub router: RouterConfig,
    #[serde(default = "default_providers")]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub tiers: EffortTiers,
    /// Active model tier (cheap/mid/expensive); unset means no restriction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default = "default_model_tiers")]
    pub model_tiers: ModelTiers,
    #[serde(default = "default_handoff_turns")]
    pub handoff_recent_turns: usize,
    #[serde(default = "default_cooldown_secs")]
    pub default_rate_limit_cooldown_secs: u64,
    /// Optional pre-approved tool patterns passed to providers that support them (e.g. Claude `--allowed-tools`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    /// Enable provider sandbox mode where supported (e.g. `agy --sandbox`).
    #[serde(default)]
    pub sandbox: bool,
    /// Run independent edit subtasks in parallel using isolated git worktrees.
    #[serde(default = "default_true")]
    pub parallel_worktrees: bool,
    /// Hands-free (voice-to-text) settings.
    #[serde(default)]
    pub voice: VoiceConfig,
}

fn default_single_target() -> ModelTarget {
    ModelTarget::new("agy", "gemini-4-carbon-medium", EffortLevel::Medium)
}

fn default_handoff_turns() -> usize {
    6
}

fn default_cooldown_secs() -> u64 {
    300
}

fn default_providers() -> BTreeMap<String, ProviderConfig> {
    let mut map = BTreeMap::new();
    map.insert(
        "agy".to_string(),
        ProviderConfig {
            enabled: true,
            binary: "agy".to_string(),
            default_model: "gemini-4-carbon-medium".to_string(),
            daily_budget_usd: None,
            five_hour_token_cap: None,
            weekly_token_cap: None,
            min_remaining_fraction: 0.05,
            server_url: None,
        },
    );
    map.insert(
        "claude".to_string(),
        ProviderConfig {
            enabled: true,
            binary: "claude".to_string(),
            default_model: "sonnet".to_string(),
            daily_budget_usd: Some(15.0),
            five_hour_token_cap: Some(2_000_000),
            weekly_token_cap: Some(15_000_000),
            min_remaining_fraction: 0.05,
            server_url: None,
        },
    );
    map.insert(
        "opencode".to_string(),
        ProviderConfig {
            enabled: true,
            binary: "opencode".to_string(),
            default_model: "opencode/muse-ember-1.1-free".to_string(),
            daily_budget_usd: Some(10.0),
            five_hour_token_cap: None,
            weekly_token_cap: None,
            min_remaining_fraction: 0.05,
            server_url: None,
        },
    );
    map
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_mode: PermissionMode::Code,
            routing_mode: RoutingMode::Multi,
            single_target: default_single_target(),
            router: RouterConfig::default(),
            providers: default_providers(),
            tiers: EffortTiers::default(),
            tier: None,
            model_tiers: default_model_tiers(),
            handoff_recent_turns: default_handoff_turns(),
            default_rate_limit_cooldown_secs: default_cooldown_secs(),
            allowed_tools: Vec::new(),
            sandbox: false,
            parallel_worktrees: true,
            voice: VoiceConfig::default(),
        }
    }
}

impl Config {
    pub fn project_dirs() -> Result<ProjectDirs> {
        ProjectDirs::from("dev", "kern", "kern")
            .context("Could not determine OS config/data directories")
    }

    pub fn global_config_path() -> Result<PathBuf> {
        Ok(Self::project_dirs()?.config_dir().join("config.toml"))
    }

    pub fn default_db_path() -> Result<PathBuf> {
        Ok(Self::project_dirs()?.data_dir().join("kern.db"))
    }

    pub fn load(workspace: &Path) -> Result<(Self, bool)> {
        let global_path = Self::global_config_path()?;
        let mut existed = false;
        let mut config = if global_path.exists() {
            existed = true;
            let raw = std::fs::read_to_string(&global_path)
                .with_context(|| format!("Failed to read {}", global_path.display()))?;
            toml::from_str::<Config>(&raw)
                .with_context(|| format!("Failed to parse {}", global_path.display()))?
        } else {
            Config::default()
        };

        let local_path = workspace.join(".kern.toml");
        if local_path.exists() {
            existed = true;
            let raw = std::fs::read_to_string(&local_path)
                .with_context(|| format!("Failed to read {}", local_path.display()))?;
            let overlay: toml::Value = toml::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", local_path.display()))?;
            let mut base = toml::Value::try_from(&config)
                .context("Failed to serialize base config for local overlay")?;
            merge_toml_values(&mut base, overlay);
            config = base.try_into::<Config>().with_context(|| {
                format!(
                    "Failed to apply local overrides from {}",
                    local_path.display()
                )
            })?;
        }

        Ok((config, existed))
    }

    pub fn save_global(&self) -> Result<PathBuf> {
        let path = Self::global_config_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)?;
        std::fs::write(&path, body)?;
        Ok(path)
    }

    /// Writes only the named top-level or dotted settings into the global config. Everything
    /// else in that file is kept, so `.kern.toml` overrides and command-line flags that are
    /// part of the live config do not leak into it.
    pub fn persist(&self, keys: &[&str]) -> Result<PathBuf> {
        let path = Self::global_config_path()?;
        self.persist_to(&path, keys)?;
        Ok(path)
    }

    fn persist_to(&self, path: &Path, keys: &[&str]) -> Result<()> {
        let mut file: toml::Value = match std::fs::read_to_string(path) {
            Ok(raw) => toml::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                toml::Value::try_from(Config::default())?
            }
            Err(e) => return Err(e.into()),
        };
        let live = toml::Value::try_from(self)?;
        for key in keys {
            let (parents, leaf) = match key.rsplit_once('.') {
                Some((p, l)) => (p.split('.').collect::<Vec<_>>(), l),
                None => (Vec::new(), *key),
            };
            let value = parents
                .iter()
                .try_fold(&live, |v, k| v.get(k))
                .and_then(|v| v.get(leaf))
                .cloned();
            let mut table = file.as_table_mut().context("Config is not a TOML table")?;
            for part in &parents {
                table = table
                    .entry(part.to_string())
                    .or_insert_with(|| toml::Value::Table(Default::default()))
                    .as_table_mut()
                    .with_context(|| format!("Config key {part} is not a table"))?;
            }
            match value {
                Some(v) => {
                    table.insert(leaf.to_string(), v);
                }
                None => {
                    table.remove(leaf);
                }
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, toml::to_string_pretty(&file)?)?;
        Ok(())
    }

    pub fn provider_binary(&self, provider: &str) -> String {
        self.providers
            .get(provider)
            .map(|p| p.binary.clone())
            .unwrap_or_else(|| provider.to_string())
    }

    pub fn parse_target_spec(&self, spec: &str, default_effort: EffortLevel) -> ModelTarget {
        let mut split = spec.splitn(2, ':');
        let provider = split.next().unwrap_or("").trim().to_string();
        let model = split
            .next()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| {
                self.providers
                    .get(&provider)
                    .map(|p| p.default_model.clone())
                    .unwrap_or_default()
            });
        ModelTarget::new(provider, model, default_effort)
    }
}

fn merge_toml_values(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base_map), toml::Value::Table(overlay_map)) => {
            for (k, v) in overlay_map {
                match base_map.get_mut(&k) {
                    Some(existing) => merge_toml_values(existing, v),
                    None => {
                        base_map.insert(k, v);
                    }
                }
            }
        }
        (base_slot, overlay_val) => {
            *base_slot = overlay_val;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_writes_only_the_named_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut saved = Config {
            tier: Some("cheap".into()),
            ..Config::default()
        };
        std::fs::write(&path, toml::to_string_pretty(&saved).unwrap()).unwrap();

        // The live config carries a project override the user never chose globally.
        saved.allowed_tools = vec!["Bash(rm:*)".into()];
        saved.routing_mode = RoutingMode::Council;
        saved.router.confirm_expensive = false;
        saved.tier = None;
        saved
            .persist_to(&path, &["routing_mode", "tier", "router.confirm_expensive"])
            .unwrap();

        let got: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(got.routing_mode, RoutingMode::Council);
        assert_eq!(got.tier, None);
        assert!(!got.router.confirm_expensive);
        assert!(got.allowed_tools.is_empty());
    }

    #[test]
    fn config_toml_roundtrip() {
        let cfg = Config::default();
        let serialized = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: Config = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(parsed.router.primary.provider, "agy");
        assert_eq!(parsed.router.primary.effort, EffortLevel::Medium);
        assert_eq!(parsed.router.fallbacks.len(), 2);
        assert_eq!(parsed.router.fallbacks[0].provider, "opencode");
        assert_eq!(parsed.default_mode, PermissionMode::Code);
    }

    #[test]
    fn permission_mode_parsing() {
        assert_eq!(
            PermissionMode::from_str("ask").unwrap(),
            PermissionMode::Ask
        );
        assert_eq!(
            PermissionMode::from_str("plan").unwrap(),
            PermissionMode::Ask
        );
        assert_eq!(
            PermissionMode::from_str("code").unwrap(),
            PermissionMode::Code
        );
        assert_eq!(
            PermissionMode::from_str("yolo").unwrap(),
            PermissionMode::Yolo
        );
        assert!(PermissionMode::from_str("invalid").is_err());
    }

    #[test]
    fn partial_toml_overlay_preserves_base_fields() {
        let mut base = toml::Value::try_from(Config::default()).unwrap();
        let overlay: toml::Value =
            toml::from_str("tier = \"cheap\"\ndefault_mode = \"ask\"\n").unwrap();
        merge_toml_values(&mut base, overlay);
        let merged: Config = base.try_into().unwrap();
        assert_eq!(merged.tier.as_deref(), Some("cheap"));
        assert_eq!(merged.default_mode, PermissionMode::Ask);
        assert_eq!(merged.router.primary.provider, "agy");
        assert_eq!(merged.providers.len(), 3);
    }
}
