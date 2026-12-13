//! Parallel agent tasks: each runs one provider CLI in its own git worktree, so several can
//! edit the repository at once. Nothing reaches the workspace until the user merges it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{Config, EffortLevel};
use crate::git::{add_worktree, remove_worktree, snapshot_tree};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    Running,
    /// Finished a turn; its changes can be reviewed and merged.
    Ready,
    Failed,
    Stopped,
    Merged,
}

impl AgentState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Merged => "merged",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentEntry {
    User(String),
    Reply(String),
    Tool { name: String, summary: String },
    Note(String),
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTask {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub effort: EffortLevel,
    /// The workspace the task was started from and merges back into.
    pub workspace: PathBuf,
    /// Snapshot commit the worktree started from.
    pub base: String,
    pub state: AgentState,
    pub entries: Vec<AgentEntry>,
    pub native_session_id: Option<String>,
    pub tokens: u64,
    pub cost_usd: f64,
}

/// Where task records and their worktrees live. Under the data directory rather than `/tmp`,
/// so unmerged work survives a reboot.
pub fn root_dir() -> Result<PathBuf> {
    Ok(Config::project_dirs()?.data_dir().join("agents"))
}

impl AgentTask {
    fn dir(&self, root: &Path) -> PathBuf {
        root.join(&self.id)
    }

    pub fn worktree(&self, root: &Path) -> PathBuf {
        self.dir(root).join("tree")
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        let dir = self.dir(root);
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("task.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, dir.join("task.json"))?;
        Ok(())
    }

    /// Creates the task's worktree from the current state of its workspace.
    pub async fn prepare(&mut self, root: &Path) -> Result<()> {
        std::fs::create_dir_all(self.dir(root))?;
        self.base = snapshot_tree(&self.workspace)
            .await
            .context("Parallel agents need a git repository with at least one commit")?;
        add_worktree(&self.workspace, &self.base, &self.worktree(root)).await
    }

    /// Deletes the worktree and the record.
    pub async fn discard(&self, root: &Path) {
        remove_worktree(&self.workspace, &self.worktree(root)).await;
        let _ = std::fs::remove_dir_all(self.dir(root));
    }
}

/// Tasks saved for `workspace`, oldest first. Ones that were running when kern exited come
/// back as stopped.
pub fn load(root: &Path, workspace: &Path) -> Vec<AgentTask> {
    let Ok(dirs) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<(std::time::SystemTime, AgentTask)> = dirs
        .filter_map(|entry| {
            let dir = entry.ok()?.path();
            let raw = std::fs::read(dir.join("task.json")).ok()?;
            let mut task: AgentTask = serde_json::from_slice(&raw).ok()?;
            if task.workspace != workspace {
                return None;
            }
            if task.state == AgentState::Running {
                task.state = AgentState::Stopped;
            }
            let created = dir.metadata().and_then(|m| m.created()).ok();
            Some((created.unwrap_or(std::time::UNIX_EPOCH), task))
        })
        .collect();
    found.sort_by_key(|(created, _)| *created);
    found.into_iter().map(|(_, task)| task).collect()
}

/// Picks the provider for an automatically assigned agent: the first candidate whose provider
/// is running the fewest turns right now, so parallel agents spread across providers.
pub fn pick_least_busy<'a, T>(
    candidates: &'a [T],
    provider_of: impl Fn(&T) -> &str,
    busy: &[String],
) -> Option<&'a T> {
    candidates
        .iter()
        .min_by_key(|c| busy.iter().filter(|b| *b == provider_of(c)).count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spreads_agents_across_providers() {
        let all = ["claude", "agy", "opencode"];
        let pick = |busy: &[&str]| {
            let busy: Vec<String> = busy.iter().map(ToString::to_string).collect();
            *pick_least_busy(&all, |p| p, &busy).unwrap()
        };
        assert_eq!(pick(&[]), "claude");
        assert_eq!(pick(&["claude"]), "agy");
        assert_eq!(pick(&["claude", "agy", "opencode", "claude"]), "agy");
    }

    #[test]
    fn running_tasks_reload_as_stopped_and_only_for_their_workspace() {
        let root = tempfile::tempdir().unwrap();
        let task = AgentTask {
            id: "t1".into(),
            title: "t".into(),
            provider: "claude".into(),
            model: "haiku".into(),
            effort: EffortLevel::Low,
            workspace: "/repo".into(),
            base: "abc".into(),
            state: AgentState::Running,
            entries: vec![AgentEntry::User("hi".into())],
            native_session_id: None,
            tokens: 0,
            cost_usd: 0.0,
        };
        task.save(root.path()).unwrap();
        let loaded = load(root.path(), Path::new("/repo"));
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].state, AgentState::Stopped);
        assert!(load(root.path(), Path::new("/other")).is_empty());
    }
}
