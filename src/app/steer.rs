//! Talking to work in progress: btw messages for running workers and agents, and stopping one
//! of them without stopping the rest.

use tokio::sync::mpsc;

use crate::agents::AgentState;
use crate::app::agents;
use crate::app::controller::{queue, BgMsg};
use crate::app::state::{AppState, ChatEntry, ChatEntryKind};
use crate::providers::control::Delivery;
use crate::storage::{Storage, UsageStats};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A parallel agent, by id.
    Agent(String),
    /// A worker of the main chat's current run, by worker id.
    Worker(String),
}

/// Everything a word can name: `all`, a worker id, an agent id (or its start), or a CLI name
/// (its running workers and agents).
fn named(app: &AppState, word: &str) -> Vec<Target> {
    let word = word.trim_start_matches('@').to_ascii_lowercase();
    if word.is_empty() {
        return Vec::new();
    }
    let all = word == "all";
    let mut out: Vec<Target> = app
        .live_workers()
        .iter()
        .filter(|w| all || w.worker_id.to_ascii_lowercase() == word || w.provider == word)
        .map(|w| Target::Worker(w.worker_id.clone()))
        .collect();
    out.extend(
        app.agents
            .iter()
            .filter(|a| a.state == AgentState::Running)
            .filter(|a| all || a.provider == word || (word.len() >= 3 && a.id.starts_with(&word)))
            .map(|a| Target::Agent(a.id.clone())),
    );
    out
}

/// What a btw or stop aims at when none is named: the agent on screen, then the worker picked
/// with Ctrl+T, then every running worker of the main chat, then the only running agent.
pub fn default_targets(app: &AppState) -> Vec<Target> {
    if let Some(agent) = app.viewed_agent() {
        return if agent.state == AgentState::Running {
            vec![Target::Agent(agent.id.clone())]
        } else {
            Vec::new()
        };
    }
    if let Some(w) = app.target_worker() {
        return vec![Target::Worker(w.worker_id.clone())];
    }
    let workers: Vec<Target> = app
        .live_workers()
        .iter()
        .map(|w| Target::Worker(w.worker_id.clone()))
        .collect();
    if !workers.is_empty() {
        return workers;
    }
    let running: Vec<Target> = app
        .agents
        .iter()
        .filter(|a| a.state == AgentState::Running)
        .map(|a| Target::Agent(a.id.clone()))
        .collect();
    if running.len() == 1 {
        running
    } else {
        Vec::new()
    }
}

/// Splits `[target] text`: the first word is a target only if it names something running.
pub fn split_target(app: &AppState, args: &str) -> (Vec<Target>, String) {
    let args = args.trim();
    let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let named = named(app, first);
    if named.is_empty() {
        (default_targets(app), args.to_string())
    } else {
        (named, rest.trim().to_string())
    }
}

fn worker_label(app: &AppState, id: &str) -> String {
    app.workers.iter().find(|w| w.worker_id == id).map_or_else(
        || id.to_string(),
        |w| format!("{} ({})", w.title, w.provider),
    )
}

/// `/btw [target] text`, or Enter while a worker is picked.
pub fn btw(app: &mut AppState, targets: Vec<Target>, text: String, storage: &Storage) {
    let text = text.trim().to_string();
    if text.is_empty() {
        app.status_message = "Usage: /btw [agent|cli|all] <message>".to_string();
        return;
    }
    if targets.is_empty() {
        app.status_message = if app.agents_running() {
            "Several agents are running: name one, e.g. /btw <agent-id> <message>".to_string()
        } else {
            "Nothing is running to send a btw to".to_string()
        };
        app.input.insert(&text);
        return;
    }
    let mut sent = Vec::new();
    let mut unreadable = Vec::new();
    for target in targets {
        match target {
            Target::Agent(id) => agents::btw(app, &id, text.clone()),
            Target::Worker(id) => match app.control.steer(&id, &text) {
                Delivery::Live => sent.push(worker_label(app, &id)),
                Delivery::NotSteerable | Delivery::NotRunning => {
                    unreadable.push(worker_label(app, &id));
                }
            },
        }
    }
    if !sent.is_empty() {
        // Kept with the session, so later turns and other CLIs see it too.
        let _ = storage.append_turn(
            &app.active_session_id,
            "user",
            &format!("(btw) {text}"),
            None,
            None,
            None,
            &UsageStats::default(),
            0,
        );
        app.entries.push(ChatEntry {
            kind: ChatEntryKind::User,
            text: format!("btw → {}: {text}", sent.join(", ")),
        });
        app.status_message = format!("Sent to {} while it works", sent.join(", "));
    }
    if !unreadable.is_empty() {
        app.entries.push(ChatEntry {
            kind: ChatEntryKind::System,
            text: format!(
                "{} cannot read messages mid-turn; your btw runs as the next message.",
                unreadable.join(", ")
            ),
        });
        queue(app, text);
    }
}

/// `/stop <target>` or Ctrl+X: stops the named workers or agents and leaves the rest running.
pub fn stop(app: &mut AppState, targets: Vec<Target>, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    if targets.is_empty() {
        app.status_message =
            "Ctrl+T picks a worker to stop, or name one: /stop <agent|cli>. Esc stops everything"
                .to_string();
        return;
    }
    let mut stopping = Vec::new();
    for target in targets {
        match target {
            Target::Agent(id) => agents::stop(app, &id, bg_tx),
            Target::Worker(id) => {
                if app.stopping.contains(&id) {
                    stopping.push(worker_label(app, &id));
                } else if app.control.interrupt(&id) {
                    app.stopping.insert(id.clone());
                    stopping.push(worker_label(app, &id));
                }
            }
        }
    }
    if !stopping.is_empty() {
        app.status_message = format!(
            "Stopping {}; the rest keep going (Esc stops everything)",
            stopping.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::controller::load_state;
    use crate::config::Config;
    use crate::orchestrator::executor::{WorkerState, WorkerUpdate};
    use crate::providers::control::{next_command, TurnCommand};

    fn worker(id: &str, provider: &str) -> WorkerUpdate {
        WorkerUpdate {
            worker_id: id.to_string(),
            title: format!("Council: {provider}"),
            provider: provider.to_string(),
            model: "m".to_string(),
            state: WorkerState::Running,
            detail: None,
        }
    }

    #[tokio::test]
    async fn btw_reaches_the_named_worker_and_queues_for_one_that_cannot_read() {
        let storage = Storage::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = load_state(dir.path(), &Config::default(), false, None, &storage).unwrap();
        app.busy = true;
        app.upsert_worker(worker("council-claude", "claude"));
        app.upsert_worker(worker("council-agy", "agy"));
        let mut claude = Some(app.control.attach("council-claude", true));
        let _agy = app.control.attach("council-agy", false);

        let (targets, text) = split_target(&app, "claude use the v2 API");
        assert_eq!(targets, vec![Target::Worker("council-claude".into())]);
        btw(&mut app, targets, text, &storage);
        assert_eq!(
            next_command(&mut claude).await,
            TurnCommand::Steer("use the v2 API".into())
        );
        assert!(app.queued_prompts.is_empty());

        let (targets, text) = split_target(&app, "agy and skip tests");
        btw(&mut app, targets, text, &storage);
        assert_eq!(app.queued_prompts.back().unwrap(), "and skip tests");
    }

    #[tokio::test]
    async fn stopping_one_worker_leaves_the_others_running() {
        let storage = Storage::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = load_state(dir.path(), &Config::default(), false, None, &storage).unwrap();
        app.busy = true;
        app.upsert_worker(worker("council-claude", "claude"));
        app.upsert_worker(worker("council-agy", "agy"));
        let _claude = app.control.attach("council-claude", true);
        let mut agy = Some(app.control.attach("council-agy", false));
        let (tx, _rx) = mpsc::unbounded_channel();

        app.cycle_stream_target();
        app.cycle_stream_target();
        assert_eq!(app.stream_target.as_deref(), Some("council-agy"));
        let targets = default_targets(&app);
        stop(&mut app, targets, &tx);
        assert_eq!(next_command(&mut agy).await, TurnCommand::Interrupt);
        assert!(app.stopping.contains("council-agy"));
        assert!(!app.stopping.contains("council-claude"));
        assert!(app.busy);
    }
}
