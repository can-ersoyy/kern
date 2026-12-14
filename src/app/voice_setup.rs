//! Guided, cross-platform setup for hands-free mode: inspects recorder, whisper.cpp, and model
//! availability, downloads GGML models, and auto-installs whisper-cli where possible.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::app::controller::BgMsg;
use crate::app::voice::{
    on_path, recorder_tool, resolve_model, resolve_whisper_bin, voice_data_dir, voice_models_dir,
    whisper_exe_name,
};
use crate::config::VoiceConfig;

#[derive(Debug, Clone, Copy)]
pub struct ModelPreset {
    pub name: &'static str,
    pub size_label: &'static str,
    pub description: &'static str,
    pub filename: &'static str,
    pub url: &'static str,
}

pub const MODEL_PRESETS: [ModelPreset; 4] = [
    ModelPreset {
        name: "tiny.en",
        size_label: "~75 MB",
        description: "Fastest, English-only",
        filename: "ggml-tiny.en.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin",
    },
    ModelPreset {
        name: "base.en",
        size_label: "~142 MB",
        description: "Recommended for English",
        filename: "ggml-base.en.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin",
    },
    ModelPreset {
        name: "base",
        size_label: "~142 MB",
        description: "Recommended for multilingual / auto",
        filename: "ggml-base.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin",
    },
    ModelPreset {
        name: "small",
        size_label: "~466 MB",
        description: "Higher accuracy, slower",
        filename: "ggml-small.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin",
    },
];

#[derive(Debug, Clone, Default)]
pub struct VoiceDiagnostics {
    pub os_label: &'static str,
    pub pkg_manager: Option<&'static str>,
    pub recorder: Option<String>,
    pub whisper_bin: Option<PathBuf>,
    pub model: Option<PathBuf>,
    pub has_curl: bool,
    pub has_git: bool,
    pub has_cmake: bool,
    pub has_cpp: bool,
}

impl VoiceDiagnostics {
    pub fn inspect(cfg: &VoiceConfig) -> Self {
        Self {
            os_label: current_os_label(),
            pkg_manager: detect_pkg_manager(),
            recorder: recorder_tool(cfg).map(str::to_string),
            whisper_bin: resolve_whisper_bin(cfg),
            model: resolve_model(cfg),
            has_curl: on_path("curl"),
            has_git: on_path("git"),
            has_cmake: on_path("cmake"),
            has_cpp: has_cpp_compiler(),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.recorder.is_some() && self.whisper_bin.is_some() && self.model.is_some()
    }

    pub fn can_auto_install_whisper(&self) -> bool {
        if self.whisper_bin.is_some() {
            return true;
        }
        if self.pkg_manager == Some("brew") {
            return true;
        }
        if cfg!(windows) {
            return self.has_curl && (on_path("tar") || on_path("powershell"));
        }
        self.has_git && self.has_cmake && self.has_cpp
    }

    pub fn recorder_install_hint(&self) -> &'static str {
        match self.pkg_manager {
            Some("brew") => "brew install sox   (or: brew install ffmpeg)",
            Some("dnf") => "sudo dnf install pipewire-utils alsa-utils",
            Some("apt") => "sudo apt install pulseaudio-utils alsa-utils",
            Some("pacman") => "sudo pacman -S pipewire alsa-utils",
            Some("zypper") => "sudo zypper install pipewire-tools alsa-utils",
            Some("winget") => "winget install Gyan.FFmpeg   (or: scoop install sox)",
            Some("scoop") => "scoop install sox   (or: scoop install ffmpeg)",
            _ if cfg!(target_os = "macos") => "brew install sox",
            _ if cfg!(target_os = "windows") => "winget install Gyan.FFmpeg (or install sox)",
            _ => "Install pipewire (pw-record), pulseaudio (parecord), alsa-utils (arecord), or sox",
        }
    }

    pub fn whisper_install_hint(&self) -> &'static str {
        match self.pkg_manager {
            Some("brew") => "brew install whisper-cpp",
            Some("dnf") => "sudo dnf install git cmake gcc-c++   (then press [Enter] in kern)",
            Some("apt") => "sudo apt install git cmake g++   (then press [Enter] in kern)",
            Some("pacman") => "sudo pacman -S git cmake base-devel   (then press [Enter] in kern)",
            Some("zypper") => "sudo zypper install git cmake gcc-c++   (then press [Enter] in kern)",
            _ if cfg!(target_os = "windows") => {
                "Press [Enter] to download official whisper.cpp Windows binaries"
            }
            _ => "Install git + cmake + C++ compiler, or whisper-cli on PATH",
        }
    }
}

fn current_os_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        std::env::consts::OS
    }
}

fn detect_pkg_manager() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        return on_path("brew").then_some("brew");
    }
    if cfg!(target_os = "windows") {
        if on_path("winget") {
            return Some("winget");
        }
        if on_path("scoop") {
            return Some("scoop");
        }
        return None;
    }
    for pm in ["brew", "dnf", "apt-get", "pacman", "zypper"] {
        if on_path(pm) {
            return Some(if pm == "apt-get" { "apt" } else { pm });
        }
    }
    None
}

fn has_cpp_compiler() -> bool {
    ["c++", "g++", "clang++", "cl"]
        .iter()
        .any(|c| on_path(c))
}

#[derive(Debug, Clone)]
pub struct VoiceInstallOutcome {
    pub whisper_bin: Option<PathBuf>,
    pub model: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct VoiceSetupState {
    pub open: bool,
    pub diagnostics: VoiceDiagnostics,
    pub selected_model_idx: usize,
    pub installing: bool,
    pub progress_lines: Vec<String>,
    pub error: Option<String>,
}

impl VoiceSetupState {
    pub fn open_with(&mut self, cfg: &VoiceConfig) {
        self.open = true;
        self.diagnostics = VoiceDiagnostics::inspect(cfg);
        self.selected_model_idx = if cfg.language.eq_ignore_ascii_case("en") {
            1 // base.en
        } else {
            2 // base
        };
        self.error = None;
        if !self.installing {
            self.progress_lines.clear();
        }
    }

    pub fn refresh(&mut self, cfg: &VoiceConfig) {
        self.diagnostics = VoiceDiagnostics::inspect(cfg);
    }

    pub fn push_progress(&mut self, line: String) {
        self.progress_lines.push(line);
        if self.progress_lines.len() > 6 {
            let excess = self.progress_lines.len() - 6;
            self.progress_lines.drain(0..excess);
        }
    }
}

/// Spawns a background task that installs `whisper-cli` (when possible) and downloads the
/// selected GGML model, reporting progress through `BgMsg`.
pub fn spawn_install(
    cfg: VoiceConfig,
    preset_idx: usize,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
) {
    let preset = MODEL_PRESETS
        .get(preset_idx)
        .copied()
        .unwrap_or(MODEL_PRESETS[2]);
    tokio::spawn(async move {
        let res = run_install(&cfg, preset, &bg_tx)
            .await
            .map_err(|e| format!("{e:#}"));
        let _ = bg_tx.send(BgMsg::VoiceSetupDone(res));
    });
}

async fn run_install(
    cfg: &VoiceConfig,
    preset: ModelPreset,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) -> Result<VoiceInstallOutcome> {
    let diag = VoiceDiagnostics::inspect(cfg);
    let mut installed_bin = diag.whisper_bin.clone();

    if installed_bin.is_none() {
        installed_bin = install_whisper_cli(&diag, bg_tx).await?;
    }

    let installed_model = if let Some(existing) = diag.model {
        existing
    } else {
        download_model(preset, bg_tx).await?
    };

    Ok(VoiceInstallOutcome {
        whisper_bin: installed_bin,
        model: Some(installed_model),
    })
}

async fn install_whisper_cli(
    diag: &VoiceDiagnostics,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) -> Result<Option<PathBuf>> {
    if diag.pkg_manager == Some("brew") {
        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(
            "Installing whisper-cpp via Homebrew...".to_string(),
        ));
        let out = Command::new("brew")
            .args(["install", "whisper-cpp"])
            .output()
            .await
            .context("could not run brew")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("brew install whisper-cpp failed: {}", err.trim());
        }
        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(
            "whisper-cpp installed via Homebrew.".to_string(),
        ));
        return Ok(resolve_whisper_bin(&VoiceConfig::default()));
    }

    #[cfg(windows)]
    if diag.has_curl {
        let dir = voice_data_dir().context("could not resolve data directory")?;
        std::fs::create_dir_all(&dir)?;
        let zip_path = std::env::temp_dir().join("kern-whisper-win.zip");
        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(
            "Downloading prebuilt whisper.cpp Windows binaries...".to_string(),
        ));
        let out = Command::new("curl")
            .args([
                "-fL",
                "--silent",
                "--show-error",
                "https://github.com/ggml-org/whisper.cpp/releases/latest/download/whisper-bin-x64.zip",
                "-o",
            ])
            .arg(&zip_path)
            .output()
            .await
            .context("could not run curl")?;
        if !out.status.success() {
            bail!(
                "failed to download whisper.cpp Windows release: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(
            "Extracting whisper-cli.exe...".to_string(),
        ));
        let extract = if on_path("tar") {
            Command::new("tar")
                .arg("-xf")
                .arg(&zip_path)
                .arg("-C")
                .arg(&dir)
                .output()
                .await
        } else {
            Command::new("powershell")
                .args(["-NoProfile", "-Command"])
                .arg(format!(
                    "Expand-Archive -Force -Path '{}' -DestinationPath '{}'",
                    zip_path.display(),
                    dir.display()
                ))
                .output()
                .await
        };
        let _ = std::fs::remove_file(&zip_path);
        let extract = extract.context("could not extract whisper.cpp archive")?;
        if !extract.status.success() {
            bail!(
                "extract failed: {}",
                String::from_utf8_lossy(&extract.stderr).trim()
            );
        }
        return Ok(resolve_whisper_bin(&VoiceConfig::default()));
    }

    if diag.has_git && diag.has_cmake && diag.has_cpp {
        let dir = voice_data_dir().context("could not resolve data directory")?;
        std::fs::create_dir_all(&dir)?;
        let build_root = std::env::temp_dir().join(format!("kern-whisper-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&build_root);

        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(
            "Cloning whisper.cpp (--depth 1)...".to_string(),
        ));
        let clone = Command::new("git")
            .args([
                "clone",
                "--depth",
                "1",
                "https://github.com/ggml-org/whisper.cpp.git",
            ])
            .arg(&build_root)
            .output()
            .await
            .context("could not run git")?;
        if !clone.status.success() {
            let _ = std::fs::remove_dir_all(&build_root);
            bail!(
                "git clone failed: {}",
                String::from_utf8_lossy(&clone.stderr).trim()
            );
        }

        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(
            "Configuring whisper.cpp with cmake...".to_string(),
        ));
        let build_dir = build_root.join("build");
        let cfg_out = Command::new("cmake")
            .arg("-S")
            .arg(&build_root)
            .arg("-B")
            .arg(&build_dir)
            .args(["-DCMAKE_BUILD_TYPE=Release", "-DBUILD_SHARED_LIBS=OFF"])
            .output()
            .await
            .context("could not run cmake")?;
        if !cfg_out.status.success() {
            let _ = std::fs::remove_dir_all(&build_root);
            bail!(
                "cmake configure failed: {}",
                String::from_utf8_lossy(&cfg_out.stderr).trim()
            );
        }

        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(
            "Building whisper-cli (this may take a minute)...".to_string(),
        ));
        let build_out = Command::new("cmake")
            .arg("--build")
            .arg(&build_dir)
            .args(["--target", "whisper-cli", "-j"])
            .output()
            .await
            .context("could not build whisper-cli")?;
        if !build_out.status.success() {
            let _ = std::fs::remove_dir_all(&build_root);
            bail!(
                "cmake build failed: {}",
                String::from_utf8_lossy(&build_out.stderr).trim()
            );
        }

        let dest = dir.join(whisper_exe_name());
        let src = find_built_whisper_cli(&build_dir).context("built whisper-cli binary not found")?;
        std::fs::copy(&src, &dest).with_context(|| format!("failed to copy {}", src.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&dest)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&dest, perms)?;
        }
        let _ = std::fs::remove_dir_all(&build_root);
        let _ = bg_tx.send(BgMsg::VoiceSetupProgress(format!(
            "Built whisper-cli at {}",
            dest.display()
        )));
        return Ok(Some(dest));
    }

    bail!(
        "Cannot auto-install whisper-cli on {}. {}",
        diag.os_label,
        diag.whisper_install_hint()
    );
}

fn find_built_whisper_cli(build_dir: &Path) -> Option<PathBuf> {
    let exe = whisper_exe_name();
    for rel in [
        PathBuf::from("bin").join(exe),
        PathBuf::from("bin").join("Release").join(exe),
        PathBuf::from(exe),
    ] {
        let candidate = build_dir.join(rel);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

async fn download_model(
    preset: ModelPreset,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) -> Result<PathBuf> {
    if !on_path("curl") {
        bail!("curl is required to download {}", preset.filename);
    }
    let models_dir = voice_models_dir().context("could not resolve data directory")?;
    std::fs::create_dir_all(&models_dir)?;
    let dest = models_dir.join(preset.filename);
    if dest.is_file() {
        return Ok(dest);
    }
    let part = models_dir.join(format!("{}.part", preset.filename));
    let _ = std::fs::remove_file(&part);

    let _ = bg_tx.send(BgMsg::VoiceSetupProgress(format!(
        "Downloading {} ({})...",
        preset.filename, preset.size_label
    )));

    let mut child = Command::new("curl")
        .args(["-fL", "--silent", "--show-error", preset.url, "-o"])
        .arg(&part)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start curl")?;

    let mut last_mb = 0u64;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                let output = child.wait_with_output().await?;
                let _ = std::fs::remove_file(&part);
                bail!(
                    "model download failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            break;
        }
        if let Ok(meta) = std::fs::metadata(&part) {
            let mb = meta.len() / (1024 * 1024);
            if mb >= last_mb + 10 {
                last_mb = mb;
                let _ = bg_tx.send(BgMsg::VoiceSetupProgress(format!(
                    "Downloading {}... {} MB",
                    preset.filename, mb
                )));
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    std::fs::rename(&part, &dest)?;
    let _ = bg_tx.send(BgMsg::VoiceSetupProgress(format!(
        "Saved model to {}",
        dest.display()
    )));
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_provides_non_empty_hints() {
        let diag = VoiceDiagnostics::inspect(&VoiceConfig::default());
        assert!(!diag.recorder_install_hint().is_empty());
        assert!(!diag.whisper_install_hint().is_empty());
        assert!(!diag.os_label.is_empty());
    }

    #[test]
    fn setup_state_selects_english_model_when_lang_is_en() {
        let mut st = VoiceSetupState::default();
        let cfg = VoiceConfig {
            language: "en".to_string(),
            ..VoiceConfig::default()
        };
        st.open_with(&cfg);
        assert!(st.open);
        assert_eq!(MODEL_PRESETS[st.selected_model_idx].name, "base.en");
    }

    #[test]
    fn setup_state_caps_progress_lines() {
        let mut st = VoiceSetupState::default();
        for i in 0..10 {
            st.push_progress(format!("line {i}"));
        }
        assert_eq!(st.progress_lines.len(), 6);
        assert_eq!(st.progress_lines.last().map(String::as_str), Some("line 9"));
    }
}
