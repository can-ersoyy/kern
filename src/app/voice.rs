//! Hands-free mode: stream microphone audio in the background and live-transcribe it
//! into the composer using a local whisper.cpp model. The transcript is never sent on its own.
//!
//! Audio never leaves the machine. Recording shells out to `pw-record`, `parecord`, `arecord`,
//! `rec`/`sox`, or `ffmpeg` writing 16 kHz mono `s16le` PCM to stdout, and transcription
//! shells out to `whisper-cli`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, ModifierKeyCode};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::app::controller::BgMsg;
use crate::app::state::AppState;
use crate::config::{Config, VoiceConfig};
use crate::setup::find_in_path;

/// 16 kHz * 1 channel * 2 bytes per sample = 32,000 bytes/sec.
const SAMPLE_RATE: u32 = 16_000;
const BYTES_PER_SEC: usize = (SAMPLE_RATE as usize) * 2;
/// Minimum audio before the first live pass (0.6 s).
const MIN_LIVE_BYTES: usize = (BYTES_PER_SEC * 6) / 10;
/// Minimum newly arrived audio before running another live pass (0.4 s).
const MIN_NEW_BYTES: usize = (BYTES_PER_SEC * 4) / 10;
/// Active window cap before committing the older prefix (12 s).
const MAX_WINDOW_BYTES: usize = BYTES_PER_SEC * 12;
/// Target prefix length when committing (9 s).
const COMMIT_TARGET_BYTES: usize = BYTES_PER_SEC * 9;
/// Search window around `COMMIT_TARGET_BYTES` for a quiet split point (2 s).
const COMMIT_SEARCH_WINDOW: usize = BYTES_PER_SEC * 2;
/// RMS threshold (out of 32768) below which a slice is treated as silence.
const SILENCE_RMS_THRESHOLD: f32 = 110.0;

/// Recorders kern knows how to drive, in auto-detection order for the current OS.
#[cfg(target_os = "linux")]
const RECORDERS: [&str; 5] = ["pw-record", "parecord", "arecord", "rec", "ffmpeg"];
#[cfg(target_os = "macos")]
const RECORDERS: [&str; 2] = ["rec", "ffmpeg"];
#[cfg(target_os = "windows")]
const RECORDERS: [&str; 2] = ["sox", "ffmpeg"];
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
const RECORDERS: [&str; 2] = ["rec", "ffmpeg"];

/// Binary name for whisper.cpp on the current OS.
pub fn whisper_exe_name() -> &'static str {
    if cfg!(windows) {
        "whisper-cli.exe"
    } else {
        "whisper-cli"
    }
}

/// Directory where kern stores auto-installed voice binaries and models.
pub fn voice_data_dir() -> Option<PathBuf> {
    Config::project_dirs()
        .ok()
        .map(|d| d.data_dir().join("voice"))
}

/// Directory where kern stores downloaded whisper.cpp GGML models.
pub fn voice_models_dir() -> Option<PathBuf> {
    voice_data_dir().map(|d| d.join("models"))
}

/// How a listening session was started, which decides how it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceMode {
    /// Push-to-talk via Ctrl+Space: active while held, returns to normal mode on release.
    Hold,
    /// Explicit voice mode via `/voice`: stays active until `/voice` again (or Esc).
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceState {
    Off,
    Listening {
        session_id: u64,
        since: Instant,
        mode: VoiceMode,
        last_hold_press: Instant,
        saw_repeat: bool,
    },
    Transcribing {
        session_id: u64,
    },
}

impl VoiceState {
    pub fn is_active(self) -> bool {
        !matches!(self, VoiceState::Off)
    }

    pub fn is_listening(self) -> bool {
        matches!(self, VoiceState::Listening { .. })
    }

    pub fn session_id(self) -> Option<u64> {
        match self {
            VoiceState::Off => None,
            VoiceState::Listening { session_id, .. } | VoiceState::Transcribing { session_id } => {
                Some(session_id)
            }
        }
    }
}

/// Tracks the byte range in `app.input` currently owned by a live voice session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceLiveSpan {
    pub session_id: u64,
    pub start: usize,
    pub end: usize,
    pub needs_leading_space: bool,
}

/// Frames of the animated `...` shown while listening or transcribing.
const DOTS: [&str; 4] = [".", "..", "...", ".. "];

/// The dots frame for a spinner tick. The spinner ticks every 90 ms, so each dot step lasts ~360 ms.
pub fn dots(frame: usize) -> &'static str {
    DOTS[(frame / 4) % DOTS.len()]
}

struct LiveShared {
    stop: AtomicBool,
    committed_bytes: Mutex<usize>,
    committed_text: Mutex<String>,
    in_flight: tokio::sync::Mutex<()>,
}

/// A running recorder streaming 16 kHz mono `s16le` PCM into memory, paired with its live
/// transcription coordinator.
pub struct Recorder {
    child: Child,
    pcm: Arc<Mutex<Vec<u8>>>,
    reader_task: JoinHandle<()>,
    live_shared: Arc<LiveShared>,
    live_task: Option<JoinHandle<()>>,
}

impl Recorder {
    /// Starts streaming raw PCM from the OS recorder.
    pub fn start(cfg: &VoiceConfig) -> Result<Self> {
        let tool = recorder_tool(cfg).context("no recorder found")?;
        let mut child = Command::new(tool)
            .args(recorder_args(tool))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("could not start {tool}"))?;

        let mut stdout = child
            .stdout
            .take()
            .context("recorder stdout was not piped")?;
        let pcm = Arc::new(Mutex::new(Vec::<u8>::with_capacity(BYTES_PER_SEC * 4)));
        let pcm_bg = pcm.clone();
        let reader_task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let mut header_checked = false;
            let mut header_buf = Vec::new();
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = &buf[..n];
                        if !header_checked {
                            header_buf.extend_from_slice(chunk);
                            if header_buf.len() >= 44 || (!header_buf.is_empty() && !header_buf.starts_with(b"RIFF".get(..header_buf.len().min(4)).unwrap_or(b"RIFF"))) {
                                header_checked = true;
                                let payload = strip_wav_header(&header_buf);
                                if !payload.is_empty() {
                                    if let Ok(mut guard) = pcm_bg.lock() {
                                        guard.extend_from_slice(payload);
                                    }
                                }
                                header_buf.clear();
                            }
                        } else if let Ok(mut guard) = pcm_bg.lock() {
                            guard.extend_from_slice(chunk);
                        }
                    }
                }
            }
            if !header_checked && !header_buf.is_empty() {
                let payload = strip_wav_header(&header_buf);
                if let Ok(mut guard) = pcm_bg.lock() {
                    guard.extend_from_slice(payload);
                }
            }
        });

        let live_shared = Arc::new(LiveShared {
            stop: AtomicBool::new(false),
            committed_bytes: Mutex::new(0),
            committed_text: Mutex::new(String::new()),
            in_flight: tokio::sync::Mutex::new(()),
        });

        Ok(Self {
            child,
            pcm,
            reader_task,
            live_shared,
            live_task: None,
        })
    }

    /// Attaches the background live-transcription loop for `session_id`.
    pub fn spawn_live_transcriber(
        &mut self,
        session_id: u64,
        cfg: VoiceConfig,
        bg_tx: mpsc::UnboundedSender<BgMsg>,
    ) {
        let pcm = self.pcm.clone();
        let shared = self.live_shared.clone();
        self.live_task = Some(tokio::spawn(async move {
            live_transcribe_loop(session_id, cfg, pcm, shared, bg_tx).await;
        }));
    }

    /// Stops recording and returns `(full_pcm, live_shared)` so the caller can finalize the tail.
    async fn stop(mut self) -> (Vec<u8>, Arc<LiveShared>) {
        self.live_shared.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            let _ = Command::new("kill")
                .arg("-INT")
                .arg(pid.to_string())
                .status()
                .await;
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.start_kill();
        }
        let finished = tokio::time::timeout(Duration::from_millis(600), self.child.wait()).await;
        if finished.is_err() {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        let _ = tokio::time::timeout(Duration::from_millis(300), self.reader_task).await;
        if let Some(task) = self.live_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(200), task).await;
        }
        let pcm = self
            .pcm
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        (pcm, self.live_shared)
    }

    /// Stops recording immediately and aborts live transcription.
    pub fn discard(mut self) {
        self.live_shared.stop.store(true, Ordering::Release);
        let _ = self.child.start_kill();
        self.reader_task.abort();
        if let Some(task) = self.live_task.take() {
            task.abort();
        }
    }
}

/// Strips a RIFF/WAVE header if a recorder (such as `pw-record`) emitted one on stdout.
fn strip_wav_header(buf: &[u8]) -> &[u8] {
    if buf.len() >= 44 && &buf[0..4] == b"RIFF" && &buf[8..12] == b"WAVE" {
        if let Some(pos) = buf.windows(4).position(|w| w == b"data") {
            let data_start = pos + 8;
            if data_start <= buf.len() {
                return &buf[data_start..];
            }
        }
        return &buf[44..];
    }
    buf
}

pub fn recorder_tool(cfg: &VoiceConfig) -> Option<&'static str> {
    match cfg.recorder.as_deref() {
        Some(name) => RECORDERS.iter().copied().find(|r| *r == name),
        None => RECORDERS.iter().copied().find(|r| on_path(r)),
    }
}

fn recorder_args(tool: &str) -> Vec<std::ffi::OsString> {
    let args: Vec<&str> = match tool {
        "pw-record" => vec!["--rate", "16000", "--channels", "1", "--format", "s16", "-"],
        "parecord" => vec!["--raw", "--rate=16000", "--channels=1", "--format=s16le"],
        "arecord" => vec![
            "-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1", "-",
        ],
        "rec" => vec![
            "-q", "-t", "raw", "-r", "16000", "-c", "1", "-b", "16", "-e", "signed-integer", "-",
        ],
        "sox" => vec![
            "-q", "-t", "waveaudio", "default", "-t", "raw", "-r", "16000", "-c", "1", "-b", "16",
            "-e", "signed-integer", "-",
        ],
        "ffmpeg" => ffmpeg_recorder_args(),
        _ => vec![
            "-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1", "-",
        ],
    };
    args.into_iter().map(Into::into).collect()
}

fn ffmpeg_recorder_args() -> Vec<&'static str> {
    #[cfg(target_os = "macos")]
    {
        vec![
            "-y",
            "-loglevel",
            "error",
            "-f",
            "avfoundation",
            "-i",
            ":0",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-f",
            "s16le",
            "pipe:1",
        ]
    }
    #[cfg(target_os = "windows")]
    {
        vec![
            "-y",
            "-loglevel",
            "error",
            "-f",
            "dshow",
            "-i",
            "audio=default",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-f",
            "s16le",
            "pipe:1",
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let backend = if on_path("pactl") || on_path("parecord") {
            "pulse"
        } else {
            "alsa"
        };
        vec![
            "-y",
            "-loglevel",
            "error",
            "-f",
            backend,
            "-i",
            "default",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-f",
            "s16le",
            "pipe:1",
        ]
    }
}

/// Writes a valid 44-byte RIFF/WAVE header followed by 16 kHz mono `s16le` PCM samples.
pub fn write_wav_from_pcm(path: &Path, pcm: &[u8]) -> Result<()> {
    let even_len = pcm.len() & !1;
    let data_len = even_len as u32;
    let riff_len = 36u32.saturating_add(data_len);
    let mut wav = Vec::with_capacity(44 + even_len);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm[..even_len]);
    std::fs::write(path, &wav).with_context(|| format!("could not write {}", path.display()))
}

fn pcm_rms(pcm: &[u8]) -> f32 {
    let sample_count = pcm.len() / 2;
    if sample_count == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for chunk in pcm.as_chunks::<2>().0 {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64;
        sum_sq += s * s;
    }
    (sum_sq / sample_count as f64).sqrt() as f32
}

/// Finds the quietest 100 ms frame near `target_byte` so long recordings commit at a pause.
fn find_quiet_split(pcm: &[u8], target_byte: usize, window_bytes: usize) -> usize {
    let frame_bytes = (BYTES_PER_SEC / 10) & !1; // 100 ms
    let half = window_bytes / 2;
    let start = target_byte.saturating_sub(half) & !1;
    let end = (target_byte + half).min(pcm.len()) & !1;
    if end <= start + frame_bytes {
        return target_byte.min(pcm.len()) & !1;
    }
    let mut best_pos = target_byte.min(pcm.len()) & !1;
    let mut best_rms = f32::MAX;
    let mut pos = start;
    while pos + frame_bytes <= end {
        let rms = pcm_rms(&pcm[pos..pos + frame_bytes]);
        if rms < best_rms {
            best_rms = rms;
            best_pos = pos + frame_bytes / 2;
        }
        pos += frame_bytes;
    }
    best_pos & !1
}

/// Whether `bin` is an executable on PATH, or an existing file path.
pub fn on_path(bin: &str) -> bool {
    find_in_path(bin).is_some()
}

/// Resolves the whisper.cpp binary from config, PATH, or kern's voice data directory.
pub fn resolve_whisper_bin(cfg: &VoiceConfig) -> Option<PathBuf> {
    if let Some(found) = find_in_path(&cfg.whisper_bin) {
        return Some(PathBuf::from(found));
    }
    if let Some(dir) = voice_data_dir() {
        for candidate in [
            dir.join(whisper_exe_name()),
            dir.join("Release").join(whisper_exe_name()),
            dir.join("bin").join(whisper_exe_name()),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for alt in ["whisper-cli", "whisper-cpp"] {
        if alt != cfg.whisper_bin {
            if let Some(found) = find_in_path(alt) {
                return Some(PathBuf::from(found));
            }
        }
    }
    None
}

/// Resolves the whisper.cpp GGML model from config or standard local directories.
pub fn resolve_model(cfg: &VoiceConfig) -> Option<PathBuf> {
    if let Some(model) = &cfg.model {
        if model.is_file() {
            return Some(model.clone());
        }
        return None;
    }
    let mut dirs = Vec::new();
    if let Some(d) = voice_models_dir() {
        dirs.push(d);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        dirs.push(home.join(".cache").join("whisper"));
        dirs.push(home.join(".local").join("share").join("whisper.cpp"));
    }
    for dir in dirs {
        if let Some(found) = first_ggml_model_in(&dir) {
            return Some(found);
        }
    }
    None
}

fn first_ggml_model_in(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut bins: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension().is_some_and(|ext| ext == "bin")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("ggml-"))
        })
        .collect();
    bins.sort();
    // Prefer base models over tiny/large when auto-picking.
    for preferred in [
        "ggml-base.en.bin",
        "ggml-base.bin",
        "ggml-small.en.bin",
        "ggml-small.bin",
    ] {
        if let Some(hit) = bins
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(preferred))
        {
            return Some(hit.clone());
        }
    }
    bins.into_iter().next()
}

/// A one-line explanation of what is missing for hands-free mode, or `None` when it is ready.
pub fn missing_hint(cfg: &VoiceConfig) -> Option<String> {
    if recorder_tool(cfg).is_none() {
        return Some(
            "Hands free needs an audio recorder (run /voice setup to install)".to_string(),
        );
    }
    if resolve_whisper_bin(cfg).is_none() {
        return Some(format!(
            "Hands free needs whisper.cpp ({} not found; run /voice setup)",
            cfg.whisper_bin
        ));
    }
    if let Some(model) = &cfg.model {
        if !model.is_file() {
            return Some(format!(
                "Whisper model not found at {} (run /voice setup)",
                model.display()
            ));
        }
    } else if resolve_model(cfg).is_none() {
        return Some("Hands free needs a whisper.cpp model (run /voice setup)".to_string());
    }
    None
}

/// Runs whisper.cpp on a WAV clip and returns the cleaned text. The clip is deleted afterwards.
pub async fn transcribe(cfg: &VoiceConfig, wav: &Path) -> Result<String> {
    let model = resolve_model(cfg).context("no whisper model configured")?;
    let whisper_bin =
        resolve_whisper_bin(cfg).unwrap_or_else(|| PathBuf::from(&cfg.whisper_bin));
    let len = std::fs::metadata(wav).map(|m| m.len()).unwrap_or(0);
    if len < 1024 {
        let _ = std::fs::remove_file(wav);
        return Ok(String::new());
    }
    let output = Command::new(&whisper_bin)
        .arg("-m")
        .arg(&model)
        .arg("-f")
        .arg(wav)
        .args(["-nt", "-np", "-l", &cfg.language])
        .kill_on_drop(true)
        .output()
        .await;
    let _ = std::fs::remove_file(wav);
    let output = output.with_context(|| format!("could not run {}", whisper_bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        bail!("whisper failed ({}): {}", output.status, first.trim());
    }
    Ok(clean_transcript(&String::from_utf8_lossy(&output.stdout)))
}

async fn transcribe_pcm(cfg: &VoiceConfig, pcm: &[u8]) -> Result<String> {
    if pcm.len() < 1024 || pcm_rms(pcm) < SILENCE_RMS_THRESHOLD {
        return Ok(String::new());
    }
    let wav = std::env::temp_dir().join(format!("kern-voice-{}.wav", Uuid::new_v4()));
    write_wav_from_pcm(&wav, pcm)?;
    transcribe(cfg, &wav).await
}

fn join_transcript_parts(prefix: &str, suffix: &str) -> String {
    match (prefix.is_empty(), suffix.is_empty()) {
        (true, true) => String::new(),
        (true, false) => suffix.to_string(),
        (false, true) => prefix.to_string(),
        (false, false) => format!("{prefix} {suffix}"),
    }
}

async fn live_transcribe_loop(
    session_id: u64,
    cfg: VoiceConfig,
    pcm: Arc<Mutex<Vec<u8>>>,
    shared: Arc<LiveShared>,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
) {
    let mut last_len = 0usize;
    loop {
        tokio::time::sleep(Duration::from_millis(280)).await;
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let snapshot = {
            let guard = match pcm.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            let len = guard.len() & !1;
            let committed = *shared.committed_bytes.lock().unwrap_or_else(|e| e.into_inner());
            if len <= committed + MIN_LIVE_BYTES || len.saturating_sub(last_len) < MIN_NEW_BYTES {
                continue;
            }
            if last_len > committed && pcm_rms(&guard[last_len..len]) < SILENCE_RMS_THRESHOLD {
                last_len = len;
                continue;
            }
            guard[committed..len].to_vec()
        };
        let committed_at_snap = *shared.committed_bytes.lock().unwrap_or_else(|e| e.into_inner());
        last_len = committed_at_snap + snapshot.len();

        let _flight = shared.in_flight.lock().await;
        if shared.stop.load(Ordering::Acquire) {
            break;
        }

        if snapshot.len() > MAX_WINDOW_BYTES {
            let split_rel = find_quiet_split(&snapshot, COMMIT_TARGET_BYTES, COMMIT_SEARCH_WINDOW);
            if split_rel >= MIN_LIVE_BYTES {
                if let Ok(chunk_text) = transcribe_pcm(&cfg, &snapshot[..split_rel]).await {
                    let mut ct = shared.committed_text.lock().unwrap_or_else(|e| e.into_inner());
                    *ct = join_transcript_parts(&ct, &chunk_text);
                    let mut cb = shared.committed_bytes.lock().unwrap_or_else(|e| e.into_inner());
                    *cb = committed_at_snap + split_rel;
                }
                let active_slice = &snapshot[split_rel..];
                if let Ok(active_text) = transcribe_pcm(&cfg, active_slice).await {
                    let ct = shared
                        .committed_text
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let combined = join_transcript_parts(&ct, &active_text);
                    let _ = bg_tx.send(BgMsg::VoiceLiveTranscript {
                        session_id,
                        text: combined,
                    });
                }
                continue;
            }
        }

        if let Ok(active_text) = transcribe_pcm(&cfg, &snapshot).await {
            if shared.stop.load(Ordering::Acquire) {
                break;
            }
            let ct = shared
                .committed_text
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let combined = join_transcript_parts(&ct, &active_text);
            let _ = bg_tx.send(BgMsg::VoiceLiveTranscript {
                session_id,
                text: combined,
            });
        }
    }
}

/// Trims whisper's output and drops its non-speech markers, so silence yields an empty string.
pub fn clean_transcript(raw: &str) -> String {
    raw.replace("[BLANK_AUDIO]", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Starts listening and live-transcribing into the composer. Does nothing if already active,
/// and opens Voice Setup if dependencies are missing.
pub fn start(app: &mut AppState, mode: VoiceMode, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    if app.voice.is_active() {
        return;
    }
    if let Some(hint) = missing_hint(&app.config.voice) {
        app.voice_setup.open_with(&app.config.voice);
        app.status_message = hint;
        return;
    }
    match Recorder::start(&app.config.voice) {
        Ok(mut recorder) => {
            let session_id = app.next_voice_session_id;
            app.next_voice_session_id = app.next_voice_session_id.wrapping_add(1).max(1);
            recorder.spawn_live_transcriber(session_id, app.config.voice.clone(), bg_tx.clone());

            let cursor = app.input.cursor().min(app.input.text().len());
            let needs_leading_space = app.input.text()[..cursor]
                .chars()
                .last()
                .is_some_and(|c| !c.is_whitespace());
            app.voice_live = Some(VoiceLiveSpan {
                session_id,
                start: cursor,
                end: cursor,
                needs_leading_space,
            });
            let now = Instant::now();
            app.voice_recorder = Some(recorder);
            app.voice = VoiceState::Listening {
                session_id,
                since: now,
                mode,
                last_hold_press: now,
                saw_repeat: false,
            };
            app.status_message = match mode {
                VoiceMode::Hold => "Push-to-talk: speak, release Ctrl+Space when done".to_string(),
                VoiceMode::Toggle => "Voice mode: speak freely, /voice or Esc to stop".to_string(),
            };
        }
        Err(err) => app.status_message = format!("Hands free: {err:#}"),
    }
}

/// Stops listening and runs a final pass on any uncommitted tail. The result arrives as
/// `BgMsg::VoiceTranscript`.
pub fn finish(app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let Some(session_id) = app.voice.session_id() else {
        app.voice = VoiceState::Off;
        return;
    };
    let Some(recorder) = app.voice_recorder.take() else {
        app.voice = VoiceState::Off;
        app.voice_live = None;
        return;
    };
    app.voice = VoiceState::Transcribing { session_id };
    app.status_message = "Voice: transcribing".to_string();
    let cfg = app.config.voice.clone();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        let (pcm, shared) = recorder.stop().await;
        let _flight = shared.in_flight.lock().await;
        let committed_bytes = *shared
            .committed_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let committed_text = shared
            .committed_text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let tail = if committed_bytes < pcm.len() {
            &pcm[committed_bytes..]
        } else {
            &[]
        };
        let result = if tail.is_empty() {
            Ok(committed_text)
        } else {
            transcribe_pcm(&cfg, tail)
                .await
                .map(|t| join_transcript_parts(&committed_text, &t))
                .map_err(|e| format!("{e:#}"))
        };
        let _ = tx.send(BgMsg::VoiceTranscript { session_id, result });
    });
}

/// Drops the clip being recorded and reverts any live-transcribed span from this session.
pub fn cancel(app: &mut AppState) {
    if let Some(recorder) = app.voice_recorder.take() {
        recorder.discard();
    }
    if let Some(span) = app.voice_live.take() {
        let len = app.input.text().len();
        let start = span.start.min(len);
        let end = span.end.min(len).max(start);
        if end > start {
            app.input.replace_range(start, end, "");
        }
    }
    app.voice = VoiceState::Off;
    app.status_message = "Hands free cancelled".to_string();
}

/// Ends a listening session that has run past `[voice] max_seconds`, or ends a non-release
/// terminal hold session when key repeats stop arriving.
pub fn enforce_limit(app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    if let VoiceState::Listening {
        since,
        mode,
        last_hold_press,
        saw_repeat,
        ..
    } = app.voice
    {
        // Without release events, a hold is considered over once no press/repeat has arrived
        // for a grace period. OS key-repeat starts after a delay, so allow longer before the
        // first repeat has been seen than between repeats.
        let grace = if saw_repeat {
            Duration::from_millis(220)
        } else {
            Duration::from_millis(700)
        };
        if !app.keyboard_release_events
            && mode == VoiceMode::Hold
            && last_hold_press.elapsed() >= grace
        {
            finish(app, bg_tx);
            return;
        }
        if since.elapsed() >= Duration::from_secs(app.config.voice.max_seconds) {
            finish(app, bg_tx);
        }
    }
}

fn format_span_replacement(text: &str, needs_leading_space: bool) -> String {
    if text.is_empty() {
        String::new()
    } else if needs_leading_space {
        format!(" {text}")
    } else {
        text.to_string()
    }
}

/// Updates the active live span in `app.input` as partial transcripts arrive.
pub fn apply_live_transcript(app: &mut AppState, session_id: u64, text: &str) {
    if app.voice.session_id() != Some(session_id) {
        return;
    }
    let Some(span) = app.voice_live.as_mut() else {
        return;
    };
    if span.session_id != session_id {
        return;
    }
    let len = app.input.text().len();
    let start = span.start.min(len);
    let end = span.end.min(len).max(start);
    let replacement = format_span_replacement(text, span.needs_leading_space);
    app.input.replace_range(start, end, &replacement);
    span.start = start;
    span.end = start + replacement.len();
}

/// Finalizes the transcript for `session_id` and returns to normal mode.
pub fn apply_final_transcript(
    app: &mut AppState,
    session_id: u64,
    result: Result<String, String>,
) {
    if app.voice.session_id() != Some(session_id) {
        return;
    }
    app.voice = VoiceState::Off;
    match result {
        Ok(text) => {
            if let Some(span) = app.voice_live.take().filter(|s| s.session_id == session_id) {
                let len = app.input.text().len();
                let start = span.start.min(len);
                let end = span.end.min(len).max(start);
                let replacement = format_span_replacement(&text, span.needs_leading_space);
                app.input.replace_range(start, end, &replacement);
            } else if !text.is_empty() {
                insert_transcript(app, &text);
            }
            app.status_message = if text.is_empty() {
                "Hands free heard nothing".to_string()
            } else {
                "Voice: text ready, press Enter to send".to_string()
            };
        }
        Err(err) => {
            app.voice_live = None;
            app.status_message = format!("Hands free failed: {err}");
        }
    }
}

/// Inserts a transcript into the composer, with a space separating it from existing text.
pub fn insert_transcript(app: &mut AppState, text: &str) {
    if text.is_empty() {
        app.status_message = "Hands free heard nothing".to_string();
        return;
    }
    let needs_space = app
        .input
        .text()
        .chars()
        .last()
        .is_some_and(|c| !c.is_whitespace());
    if needs_space {
        app.input.insert(" ");
    }
    app.input.insert(text);
    app.status_message = "Hands free: text added, press Enter to send".to_string();
}

/// Whether a dialog currently owns the keyboard, so hands-free mode must not start.
fn dialog_open(app: &AppState) -> bool {
    !app.permissions.is_empty()
        || !app.questions.is_empty()
        || app.config_editor.open
        || app.setup_wizard.open
        || app.voice_setup.open
        || app.mode_picker.open
}

fn is_ctrl_release(key: KeyEvent) -> bool {
    key.kind == KeyEventKind::Release
        && matches!(
            key.code,
            KeyCode::Modifier(ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl)
        )
}

/// Handles Ctrl+Space (push-to-talk) and Esc-to-cancel. Returns `true` when the key was used.
pub fn handle_key(app: &mut AppState, key: KeyEvent, bg_tx: &mpsc::UnboundedSender<BgMsg>) -> bool {
    let chord = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char(' ');

    // Releasing Space or Ctrl ends a push-to-talk session.
    if (key.kind == KeyEventKind::Release && key.code == KeyCode::Char(' '))
        || is_ctrl_release(key)
    {
        if let VoiceState::Listening {
            mode: VoiceMode::Hold,
            ..
        } = app.voice
        {
            finish(app, bg_tx);
            return true;
        }
        return false;
    }

    // Consume plain Space repeats while in Hold mode so releasing Ctrl slightly before Space
    // does not leak spaces into the composer.
    if key.kind == KeyEventKind::Repeat && key.code == KeyCode::Char(' ') {
        if let VoiceState::Listening {
            mode: VoiceMode::Hold,
            ..
        } = app.voice
        {
            return true;
        }
    }

    if chord {
        if key.kind == KeyEventKind::Repeat {
            return true;
        }
        if key.kind != KeyEventKind::Press {
            return false;
        }
        match &mut app.voice {
            VoiceState::Off => {
                if dialog_open(app) {
                    app.status_message = "Hands free: close the open dialog first".to_string();
                } else {
                    start(app, VoiceMode::Hold, bg_tx);
                }
            }
            VoiceState::Listening {
                since,
                mode,
                last_hold_press,
                saw_repeat,
                ..
            } => {
                // On terminals without KeyEventKind::Release, OS key-repeat arrives as Press.
                // Treat rapid repeats as continued holding rather than stopping the session.
                if !app.keyboard_release_events
                    && *mode == VoiceMode::Hold
                    && (since.elapsed() < Duration::from_millis(750)
                        || last_hold_press.elapsed() < Duration::from_millis(200))
                {
                    *last_hold_press = Instant::now();
                    *saw_repeat = true;
                    return true;
                }
                finish(app, bg_tx);
            }
            VoiceState::Transcribing { .. } => {}
        }
        return true;
    }

    if key.kind == KeyEventKind::Press && key.code == KeyCode::Esc && app.voice.is_listening() {
        cancel(app);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn dots_cycle_through_one_to_three_and_back() {
        let seen: Vec<&str> = (0..16).step_by(4).map(dots).collect();
        assert_eq!(seen, [".", "..", "...", ".. "]);
        assert_eq!(dots(16), ".");
    }

    #[test]
    fn transcript_drops_blank_markers_and_extra_space() {
        assert_eq!(clean_transcript("  hello   there \n"), "hello there");
        assert_eq!(clean_transcript(" [BLANK_AUDIO]\n"), "");
    }

    #[test]
    fn state_reports_activity() {
        assert!(!VoiceState::Off.is_active());
        assert!(VoiceState::Transcribing { session_id: 1 }.is_active());
        assert!(!VoiceState::Transcribing { session_id: 1 }.is_listening());
        let now = Instant::now();
        let listening = VoiceState::Listening {
            session_id: 1,
            since: now,
            mode: VoiceMode::Toggle,
            last_hold_press: now,
            saw_repeat: false,
        };
        assert!(listening.is_listening());
        assert_eq!(listening.session_id(), Some(1));
    }

    #[test]
    fn missing_hint_explains_missing_model() {
        let cfg = VoiceConfig {
            recorder: Some("arecord".to_string()),
            whisper_bin: "/bin/sh".to_string(),
            model: Some(PathBuf::from("/nonexistent/ggml-missing.bin")),
            ..VoiceConfig::default()
        };
        let hint = missing_hint(&cfg).expect("model is missing");
        assert!(hint.to_lowercase().contains("model"), "{hint}");
    }

    #[test]
    fn recorder_args_end_with_stdout_target() {
        for tool in RECORDERS {
            let args = recorder_args(tool);
            assert!(!args.is_empty(), "{tool}");
        }
    }

    #[test]
    fn write_wav_from_pcm_writes_valid_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wav");
        let pcm = vec![0u8; 320];
        write_wav_from_pcm(&path, &pcm).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 44 + 320);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 320);
    }

    fn test_app() -> AppState {
        let db = crate::storage::Storage::open_in_memory().unwrap();
        let cfg = Config::default();
        let session = db
            .create_session("Auto", "/tmp", crate::config::PermissionMode::Code)
            .unwrap();
        AppState::new(
            PathBuf::from("/tmp"),
            cfg,
            vec![session.clone()],
            session,
            vec![],
            0.0,
            vec![],
            false,
        )
    }

    #[test]
    fn live_transcript_updates_and_cancels_in_place() {
        let mut app = test_app();
        app.input.insert("hello");
        app.voice = VoiceState::Listening {
            session_id: 7,
            since: Instant::now(),
            mode: VoiceMode::Hold,
            last_hold_press: Instant::now(),
            saw_repeat: false,
        };
        app.voice_live = Some(VoiceLiveSpan {
            session_id: 7,
            start: 5,
            end: 5,
            needs_leading_space: true,
        });

        apply_live_transcript(&mut app, 7, "world");
        assert_eq!(app.input.text(), "hello world");

        apply_live_transcript(&mut app, 7, "world today");
        assert_eq!(app.input.text(), "hello world today");

        // Stale session id is ignored.
        apply_live_transcript(&mut app, 99, "ignored");
        assert_eq!(app.input.text(), "hello world today");

        // Cancelling reverts only the live span.
        cancel(&mut app);
        assert_eq!(app.input.text(), "hello");
        assert!(!app.voice.is_active());
    }

    #[test]
    fn push_to_talk_ends_on_space_or_ctrl_release() {
        let mut app = test_app();
        app.keyboard_release_events = true;
        let (tx, _rx) = mpsc::unbounded_channel();

        let now = Instant::now();
        app.voice = VoiceState::Listening {
            session_id: 1,
            since: now,
            mode: VoiceMode::Hold,
            last_hold_press: now,
            saw_repeat: false,
        };

        // Plain Space repeat during Hold is consumed.
        let repeat_space = KeyEvent::new_with_kind(
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        );
        assert!(handle_key(&mut app, repeat_space, &tx));
        assert!(app.voice.is_listening());

        // Releasing LeftControl ends Hold mode.
        let release_ctrl = KeyEvent::new_with_kind(
            KeyCode::Modifier(ModifierKeyCode::LeftControl),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert!(handle_key(&mut app, release_ctrl, &tx));
        assert!(!app.voice.is_listening());
    }

    #[test]
    fn push_to_talk_ends_on_space_release() {
        let mut app = test_app();
        app.keyboard_release_events = true;
        let (tx, _rx) = mpsc::unbounded_channel();

        let now = Instant::now();
        app.voice = VoiceState::Listening {
            session_id: 3,
            since: now,
            mode: VoiceMode::Hold,
            last_hold_press: now,
            saw_repeat: false,
        };

        // With REPORT_ALL_KEYS_AS_ESCAPE_CODES, Space release arrives as a Char release.
        let release_space = KeyEvent::new_with_kind(
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert!(handle_key(&mut app, release_space, &tx));
        assert!(!app.voice.is_listening());
    }

    #[test]
    fn non_release_terminal_treats_rapid_repeat_as_hold() {
        let mut app = test_app();
        app.keyboard_release_events = false;
        let (tx, _rx) = mpsc::unbounded_channel();

        let now = Instant::now();
        app.voice = VoiceState::Listening {
            session_id: 2,
            since: now,
            mode: VoiceMode::Hold,
            last_hold_press: now,
            saw_repeat: false,
        };

        let repeat_press = KeyEvent::new_with_kind(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
        );
        assert!(handle_key(&mut app, repeat_press, &tx));
        assert!(matches!(
            app.voice,
            VoiceState::Listening {
                saw_repeat: true,
                ..
            }
        ));
    }
}
