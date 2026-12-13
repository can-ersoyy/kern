use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    FileHeader,
    HunkHeader,
    Added,
    Removed,
    Context,
    Meta,
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Untracked,
    Renamed,
}

impl FileStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Untracked => "?",
            Self::Renamed => "R",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiffFile {
    pub path: String,
    pub status: FileStatus,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Default)]
pub struct GitSnapshot {
    pub is_repo: bool,
    pub branch: String,
    pub changed_files: Vec<String>,
    pub files: Vec<DiffFile>,
    pub diff_lines: Vec<DiffLine>,
    pub stat_summary: String,
}

impl GitSnapshot {
    /// Returns the diff lines for a specific file index (`Some(i)`), or all files (`None`).
    pub fn lines_for(&self, selected_file: Option<usize>) -> &[DiffLine] {
        if let Some(idx) = selected_file {
            if let Some(f) = self.files.get(idx) {
                return &f.lines;
            }
        }
        &self.diff_lines
    }
}

const MAX_DIFF_LINES_TOTAL: usize = 3000;
const MAX_UNTRACKED_LINES: usize = 250;
const MAX_UNTRACKED_BYTES: usize = 64 * 1024;

pub async fn capture_git_snapshot(workspace: &Path) -> GitSnapshot {
    let status_out = Command::new("git")
        .current_dir(workspace)
        .args(["status", "--porcelain=v1", "-uall"])
        .stdin(Stdio::null())
        .output()
        .await;

    let Ok(status_out) = status_out else {
        return GitSnapshot::default();
    };
    if !status_out.status.success() {
        return GitSnapshot::default();
    }

    let branch = Command::new("git")
        .current_dir(workspace)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let status_raw = String::from_utf8_lossy(&status_out.stdout);
    let parsed_status = parse_porcelain_status(&status_raw);

    let changed_files: Vec<String> = parsed_status
        .iter()
        .map(|(st, path)| format!("{} {}", st.badge(), path))
        .collect();

    let diff_out = Command::new("git")
        .current_dir(workspace)
        .args(["diff", "--no-color", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .await;

    let raw_diff = match diff_out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => {
            // Unborn HEAD (fresh repo) — fall back to plain `git diff`
            Command::new("git")
                .current_dir(workspace)
                .args(["diff", "--no-color"])
                .stdin(Stdio::null())
                .output()
                .await
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default()
        }
    };

    let mut diff_by_path = parse_unified_diff(&raw_diff);

    let mut files: Vec<DiffFile> = Vec::new();
    for (status, path) in &parsed_status {
        if let Some(mut df) = diff_by_path.remove(path) {
            df.status = *status;
            files.push(df);
        } else if *status == FileStatus::Untracked {
            files.push(build_untracked_file_diff(workspace, path));
        } else {
            files.push(DiffFile {
                path: path.clone(),
                status: *status,
                additions: 0,
                deletions: 0,
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::FileHeader,
                        text: format!("=== {} [{}] ===", path, status.badge()),
                    },
                    DiffLine {
                        kind: DiffLineKind::Meta,
                        text: "(no textual diff available)".to_string(),
                    },
                ],
            });
        }
    }
    // Include any remaining files present in `git diff` that weren't matched by path string.
    let mut extras: Vec<DiffFile> = diff_by_path.into_values().collect();
    extras.sort_by(|a, b| a.path.cmp(&b.path));
    files.extend(extras);

    let total_additions: usize = files.iter().map(|f| f.additions).sum();
    let total_deletions: usize = files.iter().map(|f| f.deletions).sum();

    let mut diff_lines: Vec<DiffLine> = Vec::new();
    for f in &files {
        if diff_lines.len() >= MAX_DIFF_LINES_TOTAL {
            diff_lines.push(DiffLine {
                kind: DiffLineKind::Meta,
                text: format!(
                    "... truncated at {MAX_DIFF_LINES_TOTAL} lines (select a file to inspect individually)"
                ),
            });
            break;
        }
        for line in &f.lines {
            if diff_lines.len() >= MAX_DIFF_LINES_TOTAL {
                break;
            }
            diff_lines.push(line.clone());
        }
        diff_lines.push(DiffLine {
            kind: DiffLineKind::Context,
            text: String::new(),
        });
    }

    let stat_summary = if files.is_empty() {
        "clean".to_string()
    } else {
        format!(
            "{} file{} +{} -{}",
            files.len(),
            if files.len() == 1 { "" } else { "s" },
            total_additions,
            total_deletions
        )
    };

    GitSnapshot {
        is_repo: true,
        branch,
        changed_files,
        files,
        diff_lines,
        stat_summary,
    }
}

pub fn parse_porcelain_status(raw: &str) -> Vec<(FileStatus, String)> {
    let mut out = Vec::new();
    for line in raw.lines() {
        if line.len() < 4 {
            continue;
        }
        let xy = &line[..2];
        let rest = line[3..].trim();
        if rest.is_empty() {
            continue;
        }
        let (status, path) = if xy == "??" {
            (FileStatus::Untracked, rest.to_string())
        } else if xy.contains('R') {
            let new_path = rest.split(" -> ").last().unwrap_or(rest).trim();
            (FileStatus::Renamed, new_path.to_string())
        } else if xy.contains('D') {
            (FileStatus::Deleted, rest.to_string())
        } else if xy.contains('A') {
            (FileStatus::Added, rest.to_string())
        } else {
            (FileStatus::Modified, rest.to_string())
        };
        let path = path.trim_matches('"').to_string();
        out.push((status, path));
    }
    out
}

pub fn parse_unified_diff(raw_diff: &str) -> HashMap<String, DiffFile> {
    let mut map: HashMap<String, DiffFile> = HashMap::new();
    let mut current: Option<DiffFile> = None;

    let flush = |cur: &mut Option<DiffFile>, map: &mut HashMap<String, DiffFile>| {
        if let Some(df) = cur.take() {
            map.insert(df.path.clone(), df);
        }
    };

    for line in raw_diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut current, &mut map);
            let path = extract_diff_path(rest);
            current = Some(DiffFile {
                path: path.clone(),
                status: FileStatus::Modified,
                additions: 0,
                deletions: 0,
                lines: vec![DiffLine {
                    kind: DiffLineKind::FileHeader,
                    text: format!("=== {path} ==="),
                }],
            });
            continue;
        }

        let Some(df) = current.as_mut() else {
            continue;
        };

        if line.starts_with("index ")
            || line.starts_with("old mode")
            || line.starts_with("new mode")
            || line.starts_with("similarity index")
            || line.starts_with("rename from")
            || line.starts_with("rename to")
            || line.starts_with("new file mode")
            || line.starts_with("deleted file mode")
        {
            continue;
        }
        if line.starts_with("+++ ") || line.starts_with("--- ") {
            continue;
        }
        if line.starts_with("Binary files ") {
            df.lines.push(DiffLine {
                kind: DiffLineKind::Meta,
                text: line.to_string(),
            });
            continue;
        }

        let kind = if line.starts_with("@@") {
            DiffLineKind::HunkHeader
        } else if line.starts_with('+') {
            df.additions += 1;
            DiffLineKind::Added
        } else if line.starts_with('-') {
            df.deletions += 1;
            DiffLineKind::Removed
        } else {
            DiffLineKind::Context
        };
        df.lines.push(DiffLine {
            kind,
            text: line.to_string(),
        });
    }

    flush(&mut current, &mut map);
    map
}

fn extract_diff_path(rest: &str) -> String {
    if let Some(idx) = rest.rfind(" b/") {
        return rest[idx + 3..].trim().trim_matches('"').to_string();
    }
    rest.split_whitespace()
        .last()
        .unwrap_or(rest)
        .trim_start_matches("b/")
        .trim_matches('"')
        .to_string()
}

fn build_untracked_file_diff(workspace: &Path, rel_path: &str) -> DiffFile {
    let full = workspace.join(rel_path);
    let mut lines = vec![DiffLine {
        kind: DiffLineKind::FileHeader,
        text: format!("=== {rel_path} [new untracked file] ==="),
    }];

    let Ok(bytes) = std::fs::read(&full) else {
        lines.push(DiffLine {
            kind: DiffLineKind::Meta,
            text: "(unreadable file)".to_string(),
        });
        return DiffFile {
            path: rel_path.to_string(),
            status: FileStatus::Untracked,
            additions: 0,
            deletions: 0,
            lines,
        };
    };

    // Detect binary files via NUL byte in first 8KB
    let sample_len = bytes.len().min(8192);
    if bytes[..sample_len].contains(&0) {
        lines.push(DiffLine {
            kind: DiffLineKind::Meta,
            text: format!("(binary file, {} bytes)", bytes.len()),
        });
        return DiffFile {
            path: rel_path.to_string(),
            status: FileStatus::Untracked,
            additions: 0,
            deletions: 0,
            lines,
        };
    }

    let capped = bytes.len() > MAX_UNTRACKED_BYTES;
    let slice = if capped {
        &bytes[..MAX_UNTRACKED_BYTES]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let total_lines = text.lines().count();
    let mut additions = 0usize;

    lines.push(DiffLine {
        kind: DiffLineKind::HunkHeader,
        text: format!("@@ -0,0 +1,{total_lines} @@"),
    });
    for (idx, l) in text.lines().enumerate() {
        if idx >= MAX_UNTRACKED_LINES {
            lines.push(DiffLine {
                kind: DiffLineKind::Meta,
                text: format!(
                    "... ({} more lines omitted)",
                    total_lines.saturating_sub(MAX_UNTRACKED_LINES)
                ),
            });
            break;
        }
        additions += 1;
        lines.push(DiffLine {
            kind: DiffLineKind::Added,
            text: format!("+{l}"),
        });
    }
    if capped {
        lines.push(DiffLine {
            kind: DiffLineKind::Meta,
            text: format!("... (file truncated at {} KB)", MAX_UNTRACKED_BYTES / 1024),
        });
    }

    DiffFile {
        path: rel_path.to_string(),
        status: FileStatus::Untracked,
        additions,
        deletions: 0,
        lines,
    }
}

/// Returns true if `workspace` is inside a git repository with a valid `HEAD`.
pub async fn is_git_repo_with_head(workspace: &Path) -> bool {
    Command::new("git")
        .current_dir(workspace)
        .args(["rev-parse", "--verify", "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

/// Creates a detached temporary git worktree at `HEAD` for isolated parallel agent edits.
pub async fn create_worktree(workspace: &Path, label: &str) -> Result<PathBuf> {
    let safe_label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(24)
        .collect();
    let short_id = &Uuid::new_v4().to_string()[..8];
    let wt_path = std::env::temp_dir().join(format!("kern-wt-{safe_label}-{short_id}"));

    let out = Command::new("git")
        .current_dir(workspace)
        .args(["worktree", "add", "--detach"])
        .arg(&wt_path)
        .arg("HEAD")
        .stdin(Stdio::null())
        .output()
        .await
        .context("Failed to run `git worktree add`")?;
    if !out.status.success() {
        anyhow::bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(wt_path)
}

#[derive(Debug, Default)]
pub struct WorktreeChanges {
    pub patch: String,
    pub untracked: Vec<(String, Vec<u8>)>,
}

/// Captures tracked diffs (`git diff --binary HEAD`) and new untracked files from a worktree.
pub async fn capture_worktree_changes(wt_path: &Path) -> Result<WorktreeChanges> {
    let diff_out = Command::new("git")
        .current_dir(wt_path)
        .args(["diff", "--binary", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .await
        .context("Failed to capture worktree diff")?;
    let patch = String::from_utf8_lossy(&diff_out.stdout).to_string();

    let status_out = Command::new("git")
        .current_dir(wt_path)
        .args(["status", "--porcelain=v1", "-uall"])
        .stdin(Stdio::null())
        .output()
        .await
        .context("Failed to inspect worktree status")?;
    let parsed = parse_porcelain_status(&String::from_utf8_lossy(&status_out.stdout));
    let mut untracked = Vec::new();
    for (status, rel_path) in parsed {
        if status == FileStatus::Untracked {
            if let Ok(bytes) = std::fs::read(wt_path.join(&rel_path)) {
                untracked.push((rel_path, bytes));
            }
        }
    }

    Ok(WorktreeChanges { patch, untracked })
}

/// Applies captured worktree changes back onto `workspace`.
pub async fn apply_worktree_changes(workspace: &Path, changes: &WorktreeChanges) -> Result<()> {
    if !changes.patch.trim().is_empty() {
        let mut child = Command::new("git")
            .current_dir(workspace)
            .args(["apply", "--3way", "--whitespace=nowarn", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Failed to spawn `git apply`")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(changes.patch.as_bytes()).await?;
            drop(stdin);
        }
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            anyhow::bail!(
                "git apply conflict: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    for (rel_path, bytes) in &changes.untracked {
        let dest = workspace.join(rel_path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, bytes)
            .with_context(|| format!("Failed to write new file {}", dest.display()))?;
    }
    Ok(())
}

/// Removes a temporary git worktree cleanly.
pub async fn remove_worktree(workspace: &Path, wt_path: &Path) {
    let _ = Command::new("git")
        .current_dir(workspace)
        .args(["worktree", "remove", "--force"])
        .arg(wt_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if wt_path.exists() {
        let _ = std::fs::remove_dir_all(wt_path);
    }
}

/// Lists workspace files respecting `.gitignore` (falls back to shallow directory scan).
#[allow(dead_code)]
pub async fn list_workspace_files(workspace: &Path, limit: usize) -> Vec<String> {
    let out = Command::new("git")
        .current_dir(workspace)
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .stdin(Stdio::null())
        .output()
        .await;
    if let Ok(o) = out {
        if o.status.success() {
            let mut files: Vec<String> = String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(limit)
                .map(ToString::to_string)
                .collect();
            files.sort();
            files.dedup();
            return files;
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_status_and_unified_diff() {
        let status = " M src/main.rs\n?? src/new_file.rs\nD  old.txt\nR  a.rs -> b.rs\n";
        let parsed = parse_porcelain_status(status);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0], (FileStatus::Modified, "src/main.rs".to_string()));
        assert_eq!(
            parsed[1],
            (FileStatus::Untracked, "src/new_file.rs".to_string())
        );
        assert_eq!(parsed[2], (FileStatus::Deleted, "old.txt".to_string()));
        assert_eq!(parsed[3], (FileStatus::Renamed, "b.rs".to_string()));

        let diff = "diff --git a/src/main.rs b/src/main.rs\nindex 123..456 100644\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,3 @@\n fn main() {\n-    old();\n+    new();\n+    extra();\n }\n";
        let files = parse_unified_diff(diff);
        let main_diff = files.get("src/main.rs").unwrap();
        assert_eq!(main_diff.additions, 2);
        assert_eq!(main_diff.deletions, 1);
        assert!(main_diff
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::HunkHeader));
    }

    #[test]
    fn builds_untracked_file_diff_for_text_and_skips_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.rs"), "fn hi() {}\nfn bye() {}\n").unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"\x00\x01\x02\x03").unwrap();

        let text_diff = build_untracked_file_diff(dir.path(), "hello.rs");
        assert_eq!(text_diff.status, FileStatus::Untracked);
        assert_eq!(text_diff.additions, 2);
        assert!(text_diff.lines.iter().any(|l| l.text == "+fn hi() {}"));

        let bin_diff = build_untracked_file_diff(dir.path(), "bin.dat");
        assert_eq!(bin_diff.additions, 0);
        assert!(bin_diff.lines.iter().any(|l| l.text.contains("binary file")));
    }

    #[tokio::test]
    async fn worktree_lifecycle_captures_and_applies_edits_and_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(ws)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run(&["init"]).status.success());
        assert!(run(&["config", "user.email", "test@kern.dev"]).status.success());
        assert!(run(&["config", "user.name", "kern"]).status.success());
        std::fs::write(ws.join("a.txt"), "hello\n").unwrap();
        assert!(run(&["add", "a.txt"]).status.success());
        assert!(run(&["commit", "-m", "init"]).status.success());

        assert!(is_git_repo_with_head(ws).await);
        let wt = create_worktree(ws, "t1").await.unwrap();
        std::fs::write(wt.join("a.txt"), "hello world\n").unwrap();
        std::fs::write(wt.join("b.txt"), "new file\n").unwrap();

        let changes = capture_worktree_changes(&wt).await.unwrap();
        remove_worktree(ws, &wt).await;
        assert!(!wt.exists());

        apply_worktree_changes(ws, &changes).await.unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "hello world\n");
        assert_eq!(std::fs::read_to_string(ws.join("b.txt")).unwrap(), "new file\n");
    }
}
