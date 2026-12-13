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

    GitSnapshot {
        is_repo: true,
        branch,
        changed_files,
        files,
        diff_lines,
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

/// Runs `git` in `dir` and returns trimmed stdout, failing on a non-zero exit.
async fn git_stdout(dir: &Path, args: &[&str], envs: &[(&str, &Path)]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args).stdin(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .await
        .with_context(|| format!("Failed to run `git {}`", args.join(" ")))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Records the current working tree (staged, unstaged and non-ignored untracked files) as a
/// dangling commit on top of `HEAD`. Uses a throwaway index, so the real index, the working
/// tree and all refs are left alone.
pub async fn snapshot_tree(dir: &Path) -> Result<String> {
    let index = std::env::temp_dir().join(format!("kern-index-{}", Uuid::new_v4()));
    let real = git_stdout(dir, &["rev-parse", "--git-path", "index"], &[]).await?;
    // Seeding from the real index keeps its stat cache, so unchanged files are not re-hashed.
    let _ = std::fs::copy(dir.join(real), &index);
    let result = async {
        let env: [(&str, &Path); 1] = [("GIT_INDEX_FILE", &index)];
        git_stdout(dir, &["add", "-A", "--", ":/"], &env).await?;
        let tree = git_stdout(dir, &["write-tree"], &env).await?;
        let who = Path::new("kern");
        let mail = Path::new("kern@localhost");
        let mut commit = vec!["commit-tree", &tree, "-m", "kern snapshot"];
        // A repository without a commit yet has no HEAD to build on.
        if git_stdout(dir, &["rev-parse", "--verify", "-q", "HEAD"], &[])
            .await
            .is_ok()
        {
            commit.extend(["-p", "HEAD"]);
        }
        git_stdout(
            dir,
            &commit,
            &[
                ("GIT_AUTHOR_NAME", who),
                ("GIT_AUTHOR_EMAIL", mail),
                ("GIT_COMMITTER_NAME", who),
                ("GIT_COMMITTER_EMAIL", mail),
            ],
        )
        .await
    }
    .await;
    let _ = std::fs::remove_file(&index);
    result
}

/// Adds a detached worktree at `commit` in `wt_path`.
pub async fn add_worktree(workspace: &Path, commit: &str, wt_path: &Path) -> Result<()> {
    let path = wt_path.to_string_lossy();
    git_stdout(
        workspace,
        &["worktree", "add", "--detach", &path, commit],
        &[],
    )
    .await
    .map(|_| ())
}

/// The directory inside `wt_path` that corresponds to `workspace` (which may be a
/// subdirectory of its repository).
pub async fn worktree_cwd(workspace: &Path, wt_path: &Path) -> PathBuf {
    match git_stdout(workspace, &["rev-parse", "--show-prefix"], &[]).await {
        Ok(prefix) if !prefix.is_empty() => wt_path.join(prefix),
        _ => wt_path.to_path_buf(),
    }
}

/// Creates a temporary worktree holding a snapshot of the workspace. Returns its path and
/// the snapshot commit, which is the merge base for [`merge_worktree`].
pub async fn create_worktree(workspace: &Path, label: &str) -> Result<(PathBuf, String)> {
    let safe_label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(24)
        .collect();
    let short_id = &Uuid::new_v4().to_string()[..8];
    let wt_path = std::env::temp_dir().join(format!("kern-wt-{safe_label}-{short_id}"));
    let base = snapshot_tree(workspace).await?;
    add_worktree(workspace, &base, &wt_path).await?;
    Ok((wt_path, base))
}

/// Everything changed in a worktree since `base`, parsed for display.
pub async fn worktree_diff(wt_path: &Path, base: &str) -> Result<Vec<DiffFile>> {
    let result = snapshot_tree(wt_path).await?;
    let raw = git_stdout(
        wt_path,
        &["diff", "--no-color", "--no-renames", base, &result],
        &[],
    )
    .await?;
    let names = git_stdout(
        wt_path,
        &["diff", "--name-status", "--no-renames", base, &result],
        &[],
    )
    .await?;
    let mut by_path = parse_unified_diff(&raw);
    Ok(names
        .lines()
        .filter_map(|line| {
            let (code, path) = line.split_once('\t')?;
            let status = match code.chars().next() {
                Some('A') => FileStatus::Added,
                Some('D') => FileStatus::Deleted,
                _ => FileStatus::Modified,
            };
            let mut file = by_path.remove(path).unwrap_or_else(|| DiffFile {
                path: path.to_string(),
                status,
                additions: 0,
                deletions: 0,
                lines: Vec::new(),
            });
            file.status = status;
            Some(file)
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The changes are now in the workspace (unstaged).
    Applied,
    NoChanges,
    /// Both sides edited these files incompatibly. The workspace was not touched.
    Conflicts(Vec<String>),
}

/// Three-way merges a worktree's changes since `base` into the workspace's working tree.
/// Needs git 2.40 or newer (`merge-tree --merge-base`).
pub async fn merge_worktree(workspace: &Path, base: &str, wt_path: &Path) -> Result<MergeOutcome> {
    let theirs = snapshot_tree(wt_path).await?;
    let ours = snapshot_tree(workspace).await?;
    let merge_base = format!("--merge-base={base}");
    let out = Command::new("git")
        .current_dir(workspace)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            &merge_base,
            &ours,
            &theirs,
        ])
        .stdin(Stdio::null())
        .output()
        .await
        .context("Failed to run `git merge-tree`")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let tree = lines.next().unwrap_or_default().to_string();
    match out.status.code() {
        Some(0) => {}
        Some(1) => {
            return Ok(MergeOutcome::Conflicts(
                lines
                    .filter(|l| !l.is_empty())
                    .map(ToString::to_string)
                    .collect(),
            ))
        }
        _ => anyhow::bail!(
            "git merge-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }

    let patch = Command::new("git")
        .current_dir(workspace)
        .args([
            "diff",
            "--binary",
            "--full-index",
            "--no-renames",
            &ours,
            &tree,
        ])
        .stdin(Stdio::null())
        .output()
        .await
        .context("Failed to build merge patch")?
        .stdout;
    if patch.is_empty() {
        return Ok(MergeOutcome::NoChanges);
    }

    // `git apply` is all-or-nothing and, run from the top level, covers the whole repository.
    let top = git_stdout(workspace, &["rev-parse", "--show-toplevel"], &[]).await?;
    let mut child = Command::new("git")
        .current_dir(top)
        .args(["apply", "--whitespace=nowarn", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn `git apply`")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&patch).await?;
    }
    let applied = child.wait_with_output().await?;
    if !applied.status.success() {
        anyhow::bail!(
            "git apply failed: {}",
            String::from_utf8_lossy(&applied.stderr).trim()
        );
    }
    Ok(MergeOutcome::Applied)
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
        assert!(bin_diff
            .lines
            .iter()
            .any(|l| l.text.contains("binary file")));
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@kern.dev"],
            &["config", "user.name", "kern"],
        ] {
            sh(ws, args);
        }
        std::fs::write(ws.join("a.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        sh(ws, &["add", "a.txt"]);
        sh(ws, &["commit", "-m", "init"]);
        dir
    }

    fn sh(ws: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(ws)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[tokio::test]
    async fn worktree_sees_uncommitted_work_and_merges_beside_it() {
        let dir = repo();
        let ws = dir.path();
        // Uncommitted state the agent must see, without it being staged or committed.
        std::fs::write(ws.join("a.txt"), "ONE\ntwo\nthree\nfour\nfive\n").unwrap();
        std::fs::write(ws.join("draft.txt"), "wip\n").unwrap();

        let (wt, base) = create_worktree(ws, "t1").await.unwrap();
        assert!(read(wt.join("a.txt")).starts_with("ONE"));
        assert_eq!(read(wt.join("draft.txt")), "wip\n");

        std::fs::write(wt.join("a.txt"), "ONE\ntwo\nthree\nfour\nFIVE\n").unwrap();
        std::fs::write(wt.join("b.txt"), "new file\n").unwrap();
        // The workspace keeps changing while the agent works.
        std::fs::write(ws.join("draft.txt"), "wip, still\n").unwrap();

        let diff = worktree_diff(&wt, &base).await.unwrap();
        let paths: Vec<_> = diff.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "b.txt"]);

        let outcome = merge_worktree(ws, &base, &wt).await.unwrap();
        remove_worktree(ws, &wt).await;
        assert_eq!(outcome, MergeOutcome::Applied);
        assert!(!wt.exists());
        assert_eq!(read(ws.join("a.txt")), "ONE\ntwo\nthree\nfour\nFIVE\n");
        assert_eq!(read(ws.join("b.txt")), "new file\n");
        assert_eq!(read(ws.join("draft.txt")), "wip, still\n");
        assert_eq!(sh(ws, &["diff", "--cached", "--name-only"]), "");
    }

    #[tokio::test]
    async fn worktree_works_before_the_first_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_stdout(repo, &["init", "-q"], &[]).await.unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();

        let (tree, base) = create_worktree(repo, "unborn").await.unwrap();
        std::fs::write(tree.join("b.txt"), "b\n").unwrap();
        let outcome = merge_worktree(repo, &base, &tree).await.unwrap();
        assert_eq!(outcome, MergeOutcome::Applied);
        assert_eq!(std::fs::read_to_string(repo.join("b.txt")).unwrap(), "b\n");
        remove_worktree(repo, &tree).await;
    }

    #[tokio::test]
    async fn conflicting_merge_leaves_the_workspace_untouched() {
        let dir = repo();
        let ws = dir.path();
        let (wt, base) = create_worktree(ws, "t2").await.unwrap();
        std::fs::write(wt.join("a.txt"), "agent\n").unwrap();
        std::fs::write(wt.join("new.txt"), "agent\n").unwrap();
        std::fs::write(ws.join("a.txt"), "me\n").unwrap();
        std::fs::write(ws.join("new.txt"), "me\n").unwrap();

        let outcome = merge_worktree(ws, &base, &wt).await.unwrap();
        remove_worktree(ws, &wt).await;
        let MergeOutcome::Conflicts(mut files) = outcome else {
            panic!("expected conflicts, got {outcome:?}");
        };
        files.sort();
        assert_eq!(files, ["a.txt", "new.txt"]);
        assert_eq!(read(ws.join("a.txt")), "me\n");
        assert_eq!(read(ws.join("new.txt")), "me\n");
    }
}
