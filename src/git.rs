use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;

use tokio::process::Command;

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
}
