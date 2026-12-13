use std::path::Path;
use std::process::Stdio;

use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLineKind {
    FileHeader,
    HunkHeader,
    Added,
    Removed,
    Context,
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct GitSnapshot {
    pub is_repo: bool,
    pub changed_files: Vec<String>,
    pub diff_lines: Vec<DiffLine>,
    pub stat_summary: String,
}

pub async fn capture_git_snapshot(workspace: &Path) -> GitSnapshot {
    let status_out = Command::new("git")
        .current_dir(workspace)
        .args(["status", "--short"])
        .stdin(Stdio::null())
        .output()
        .await;

    let Ok(status_out) = status_out else {
        return GitSnapshot::default();
    };
    if !status_out.status.success() {
        return GitSnapshot::default();
    }

    let changed_files: Vec<String> = String::from_utf8_lossy(&status_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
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

    let mut diff_lines = Vec::new();
    for line in raw_diff.lines().take(1500) {
        let kind = if line.starts_with("diff --git")
            || line.starts_with("+++ ")
            || line.starts_with("--- ")
        {
            DiffLineKind::FileHeader
        } else if line.starts_with("@@") {
            DiffLineKind::HunkHeader
        } else if line.starts_with('+') {
            DiffLineKind::Added
        } else if line.starts_with('-') {
            DiffLineKind::Removed
        } else {
            DiffLineKind::Context
        };
        diff_lines.push(DiffLine {
            kind,
            text: line.to_string(),
        });
    }

    let stat_summary = if changed_files.is_empty() {
        "Working tree clean".to_string()
    } else {
        format!("{} changed file(s)", changed_files.len())
    };

    GitSnapshot {
        is_repo: true,
        changed_files,
        diff_lines,
        stat_summary,
    }
}
