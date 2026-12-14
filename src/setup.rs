use std::process::Command;

use crate::config::{Config, EffortLevel, ModelTarget};

#[derive(Debug, Clone)]
pub struct ProviderSetupInfo {
    pub name: &'static str,
    pub display_name: &'static str,
    pub binary: String,
    pub installed: bool,
    pub resolved_path: Option<String>,
    pub install_hint: &'static str,
    pub auth_hint: &'static str,
    pub verify_hint: &'static str,
    pub docs_url: &'static str,
}

pub fn find_in_path(binary: &str) -> Option<String> {
    let given = std::path::Path::new(binary);
    // On Windows a command may be `name.exe`, `name.cmd` and so on.
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| e.to_string())
            .chain(std::iter::once(String::new()))
            .collect()
    } else {
        vec![String::new()]
    };
    let candidates = |dir: &std::path::Path| -> Option<String> {
        exts.iter()
            .map(|ext| dir.join(format!("{binary}{ext}")))
            .find(|p| is_executable(p))
            .map(|p| p.to_string_lossy().to_string())
    };
    if given.components().count() > 1 {
        return candidates(std::path::Path::new(""));
    }
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| candidates(&dir))
}

fn is_executable(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

pub fn inspect_providers(config: &Config) -> Vec<ProviderSetupInfo> {
    let specs = [
        (
            "agy",
            "Antigravity CLI (agy)",
            "Install from Antigravity CLI installer or `agy install`",
            "Run `agy login` to sign in to your Google / Antigravity account",
            "Verify with `agy models` and `agy usage --json`",
            "https://antigravity.google",
        ),
        (
            "opencode",
            "OpenCode CLI (opencode)",
            "Run `curl -fsSL https://opencode.ai/install | bash` (or `brew install opencode`)",
            "Run `opencode auth login` (or use built-in free-tier `opencode/*-free` models)",
            "Verify with `opencode models` and `opencode stats --days 0 --json`",
            "https://opencode.ai/docs",
        ),
        (
            "claude",
            "Claude Code CLI (claude)",
            "Run `curl -fsSL https://claude.ai/install.sh | bash` (or `npm i -g @anthropic-ai/claude-code`)",
            "Run `claude auth login` (or `claude setup-token` for Claude subscription)",
            "Verify with `claude -p --output-format json \"Reply OK\"`",
            "https://docs.anthropic.com/en/docs/claude-code",
        ),
    ];

    specs
        .into_iter()
        .map(
            |(name, display_name, install_hint, auth_hint, verify_hint, docs_url)| {
                let binary = config.provider_binary(name);
                let resolved_path = find_in_path(&binary);
                ProviderSetupInfo {
                    name,
                    display_name,
                    binary,
                    installed: resolved_path.is_some(),
                    resolved_path,
                    install_hint,
                    auth_hint,
                    verify_hint,
                    docs_url,
                }
            },
        )
        .collect()
}

pub fn format_setup_guide(infos: &[ProviderSetupInfo]) -> String {
    let mut out = String::new();
    let installed_count = infos.iter().filter(|i| i.installed).count();
    out.push_str(&format!(
        "Provider CLI Status ({}/{} installed):\n",
        installed_count,
        infos.len()
    ));

    for info in infos {
        if info.installed {
            out.push_str(&format!(
                "  [OK] {} ({})\n",
                info.display_name,
                info.resolved_path.as_deref().unwrap_or(&info.binary)
            ));
        } else {
            out.push_str(&format!("  [MISSING] {}\n", info.display_name));
            out.push_str(&format!("      Install : {}\n", info.install_hint));
            out.push_str(&format!("      Auth    : {}\n", info.auth_hint));
            out.push_str(&format!("      Verify  : {}\n", info.verify_hint));
            out.push_str(&format!("      Docs    : {}\n", info.docs_url));
        }
    }

    if installed_count == 0 {
        out.push_str(
            "\nNo provider CLIs detected yet. Install at least one CLI above, authenticate it, then run `kern init`.\n",
        );
    } else if installed_count < infos.len() {
        out.push_str(
            "\nTip: You can use kern right away with your installed CLIs and add the missing ones anytime — run `kern init` afterwards to refresh routing tiers.\n",
        );
    } else {
        out.push_str("\nAll supported provider CLIs are installed and ready.\n");
    }

    out
}

/// Auto-selects the cheapest available medium-effort `agy` model from `agy models` output.
pub fn pick_cheapest_agy_medium(models: &[String]) -> String {
    let preferred = [
        "gemini-4-hydrogen-medium",
        "gemini-4-flash-medium",
        "gemini-4-carbon-medium",
        "gemini-4-neon-medium",
    ];
    for candidate in preferred {
        if models.iter().any(|m| m == candidate) {
            return candidate.to_string();
        }
    }
    if let Some(m) = models
        .iter()
        .find(|m| m.contains("hydrogen") && m.contains("medium"))
    {
        return m.clone();
    }
    if let Some(m) = models
        .iter()
        .find(|m| m.contains("flash") && m.contains("medium"))
    {
        return m.clone();
    }
    if let Some(m) = models.iter().find(|m| m.ends_with("-medium")) {
        return m.clone();
    }
    "gemini-4-hydrogen-medium".to_string()
}

/// Auto-selects a free-tier OpenCode model (e.g. `opencode/*-free`) if available.
pub fn pick_opencode_free_model(models: &[String]) -> Option<String> {
    if let Some(m) = models
        .iter()
        .find(|m| m.starts_with("opencode/") && m.ends_with("-free"))
    {
        return Some(m.clone());
    }
    models
        .iter()
        .find(|m| m.to_ascii_lowercase().contains("free"))
        .cloned()
}

/// Builds a smart default `Config` using live CLI detection and model lists.
/// Only the detected pieces (providers, router, tiers) are rebuilt; everything else in
/// `base` is kept.
pub fn build_auto_config(
    base: &Config,
    infos: &[ProviderSetupInfo],
    agy_models: &[String],
    opencode_models: &[String],
) -> Config {
    let mut cfg = base.clone();

    for info in infos {
        if let Some(p) = cfg.providers.get_mut(info.name) {
            p.enabled = info.installed;
        }
    }

    let agy_router_model = pick_cheapest_agy_medium(agy_models);
    let opencode_free = pick_opencode_free_model(opencode_models)
        .unwrap_or_else(|| "opencode/muse-ember-1.1-free".to_string());

    if let Some(oc) = cfg.providers.get_mut("opencode") {
        oc.default_model = opencode_free.clone();
    }

    cfg.router.primary = ModelTarget::new("agy", agy_router_model, EffortLevel::Medium);
    cfg.router.fallbacks = vec![
        ModelTarget::new("opencode", opencode_free.clone(), EffortLevel::Medium),
        ModelTarget::new("claude", "haiku", EffortLevel::Low),
    ];

    cfg.tiers.low = vec![
        ModelTarget::new("claude", "haiku", EffortLevel::Low),
        ModelTarget::new("agy", "gemini-4-hydrogen-low", EffortLevel::Low),
        ModelTarget::new("opencode", opencode_free.clone(), EffortLevel::Low),
    ];
    cfg.tiers.medium = vec![
        ModelTarget::new("claude", "sonnet", EffortLevel::Medium),
        ModelTarget::new("agy", "gemini-4-carbon-medium", EffortLevel::Medium),
        ModelTarget::new("opencode", opencode_free.clone(), EffortLevel::Medium),
    ];
    cfg.tiers.high = vec![
        ModelTarget::new("claude", "sonnet", EffortLevel::High),
        ModelTarget::new("agy", "gemini-4-neon-high", EffortLevel::High),
        ModelTarget::new("opencode", opencode_free.clone(), EffortLevel::High),
    ];
    cfg.tiers.deep = vec![
        ModelTarget::new("claude", "opus", EffortLevel::Deep),
        ModelTarget::new("agy", "gemini-4-neon-xhigh", EffortLevel::Deep),
        ModelTarget::new("opencode", opencode_free, EffortLevel::Deep),
    ];

    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_cheapest_agy_medium_and_opencode_free() {
        let agy = vec![
            "gemini-4-neon-medium".to_string(),
            "gemini-4-carbon-medium".to_string(),
            "gemini-4-hydrogen-medium".to_string(),
        ];
        assert_eq!(pick_cheapest_agy_medium(&agy), "gemini-4-hydrogen-medium");

        let oc = vec![
            "litellm/azure/gpt-5".to_string(),
            "opencode/muse-ember-1.1-free".to_string(),
        ];
        assert_eq!(
            pick_opencode_free_model(&oc),
            Some("opencode/muse-ember-1.1-free".to_string())
        );
    }
}
