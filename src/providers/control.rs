//! Live control of a running provider turn: a "btw" message for the agent, or a clean stop.
//!
//! The app keeps one [`ControlHub`] and hands a clone to every turn it starts. A provider that
//! can take messages mid-turn attaches as steerable; the others attach only to be stopped.

use std::collections::HashMap;
use std::fmt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;

/// How long a stopped turn gets to wind down before its process is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnCommand {
    /// A message for the agent to take into account while it works.
    Steer(String),
    /// Stop the turn, keeping what it has done and its session.
    Interrupt,
}

/// What became of a btw message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Handed to the running CLI.
    Live,
    /// The turn is running, but its CLI cannot take messages until it ends.
    NotSteerable,
    /// Nothing with that id is running.
    NotRunning,
}

struct Slot {
    generation: u64,
    steerable: bool,
    tx: mpsc::UnboundedSender<TurnCommand>,
}

#[derive(Default)]
struct Inner {
    next_generation: u64,
    slots: HashMap<String, Slot>,
}

/// The running turns, by worker id (or agent id), that can be steered or stopped.
#[derive(Clone, Default)]
pub struct ControlHub {
    inner: Arc<Mutex<Inner>>,
}

impl fmt::Debug for ControlHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlHub").finish_non_exhaustive()
    }
}

impl ControlHub {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a running turn. It stays registered until the returned handle is dropped.
    pub fn attach(&self, id: &str, steerable: bool) -> TurnControl {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.lock();
        inner.next_generation += 1;
        let generation = inner.next_generation;
        inner.slots.insert(
            id.to_string(),
            Slot {
                generation,
                steerable,
                tx,
            },
        );
        TurnControl {
            hub: self.clone(),
            id: id.to_string(),
            generation,
            rx,
        }
    }

    pub fn steer(&self, id: &str, text: &str) -> Delivery {
        let inner = self.lock();
        match inner.slots.get(id) {
            None => Delivery::NotRunning,
            Some(slot) if !slot.steerable => Delivery::NotSteerable,
            Some(slot) => match slot.tx.send(TurnCommand::Steer(text.to_string())) {
                Ok(()) => Delivery::Live,
                Err(_) => Delivery::NotRunning,
            },
        }
    }

    /// Asks a turn to stop cleanly. False if nothing with that id is running.
    pub fn interrupt(&self, id: &str) -> bool {
        self.lock()
            .slots
            .get(id)
            .is_some_and(|slot| slot.tx.send(TurnCommand::Interrupt).is_ok())
    }

    pub fn is_live(&self, id: &str) -> bool {
        self.lock().slots.contains_key(id)
    }

    pub fn is_steerable(&self, id: &str) -> bool {
        self.lock().slots.get(id).is_some_and(|s| s.steerable)
    }
}

/// A running turn's end of the hub. Dropping it unregisters the turn.
pub struct TurnControl {
    hub: ControlHub,
    id: String,
    generation: u64,
    rx: mpsc::UnboundedReceiver<TurnCommand>,
}

impl TurnControl {
    /// Unregisters the turn now, so new messages go elsewhere, and returns the btw messages
    /// that arrived but were never read.
    pub fn detach(mut self) -> Vec<String> {
        self.unregister();
        let mut unsent = Vec::new();
        while let Ok(cmd) = self.rx.try_recv() {
            if let TurnCommand::Steer(text) = cmd {
                unsent.push(text);
            }
        }
        unsent
    }

    fn unregister(&self) {
        let mut inner = self.hub.lock();
        if inner
            .slots
            .get(&self.id)
            .is_some_and(|s| s.generation == self.generation)
        {
            inner.slots.remove(&self.id);
        }
    }
}

impl Drop for TurnControl {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// The next command for a turn; never resolves for a turn nobody can control.
pub async fn next_command(control: &mut Option<TurnControl>) -> TurnCommand {
    if let Some(c) = control.as_mut() {
        if let Some(cmd) = c.rx.recv().await {
            return cmd;
        }
    }
    std::future::pending().await
}

/// Sleeps until `deadline`; never resolves without one.
pub async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Asks a CLI process to stop the way Ctrl+C would, so it can save its session.
pub async fn send_interrupt_signal(child: &tokio::process::Child) {
    if let Some(pid) = child.id() {
        let _ = tokio::process::Command::new("kill")
            .arg("-INT")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn steering_reaches_only_steerable_live_turns() {
        let hub = ControlHub::default();
        assert_eq!(hub.steer("a", "hi"), Delivery::NotRunning);
        let mut a = Some(hub.attach("a", true));
        let _b = hub.attach("b", false);
        assert_eq!(hub.steer("a", "hi"), Delivery::Live);
        assert_eq!(hub.steer("b", "hi"), Delivery::NotSteerable);
        assert_eq!(next_command(&mut a).await, TurnCommand::Steer("hi".into()));
        assert!(hub.interrupt("b"));
        drop(a);
        assert!(!hub.is_live("a"));
    }

    #[test]
    fn a_stale_handle_does_not_unregister_its_successor() {
        let hub = ControlHub::default();
        let first = hub.attach("w", true);
        let second = hub.attach("w", false);
        drop(first);
        assert!(hub.is_live("w"));
        assert!(!hub.is_steerable("w"));
        drop(second);
        assert!(!hub.is_live("w"));
    }

    #[test]
    fn detach_returns_unread_messages() {
        let hub = ControlHub::default();
        let c = hub.attach("w", true);
        hub.steer("w", "one");
        hub.interrupt("w");
        hub.steer("w", "two");
        assert_eq!(c.detach(), vec!["one".to_string(), "two".to_string()]);
        assert_eq!(hub.steer("w", "three"), Delivery::NotRunning);
    }
}
