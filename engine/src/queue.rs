//! The Main queue: how many downloads run at once, and whether it is stopped.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// What is kept across restarts.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Settings {
    pub stopped: bool,
    pub limit: usize,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            stopped: false,
            limit: 3,
        }
    }
}

struct State {
    settings: Settings,
    running: usize,
    /// Ids in the order the user put them. Any not in it come after, oldest first.
    order: Vec<u64>,
    /// Downloads waiting for a place; true for one that may start while the queue is stopped.
    waiting: BTreeMap<u64, bool>,
    closing: bool,
}

impl State {
    /// shortcut: a linear search; keep a map of positions if thousands are ever queued.
    fn place(&self, id: u64) -> (usize, u64) {
        let at = self.order.iter().position(|&listed| listed == id);
        (at.unwrap_or(self.order.len()), id)
    }
}

pub struct Queue {
    path: PathBuf,
    state: Mutex<State>,
    changed: watch::Sender<()>,
}

/// A place among the running downloads, for as long as it is held.
pub struct Slot(Arc<Queue>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().running -= 1;
        self.0.changed.send_replace(());
    }
}

impl Queue {
    /// `listed` are the downloads there are.
    pub fn load(path: PathBuf, listed: &HashSet<u64>) -> Queue {
        let mut settings: Settings = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        settings.limit = settings.limit.clamp(1, 32);
        let order_path = path.with_extension("order");
        let mut order: Vec<u64> = std::fs::read(&order_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let saved = order.len();
        // A removed download's id can be given out again, and mustn't bring its place with it.
        order.retain(|id| listed.contains(id));
        if order.len() < saved {
            if let Ok(bytes) = serde_json::to_vec(&order) {
                let _ = crate::record::replace(&order_path, &bytes);
            }
        }
        Queue {
            path,
            state: Mutex::new(State {
                settings,
                running: 0,
                order,
                waiting: BTreeMap::new(),
                closing: false,
            }),
            changed: watch::Sender::new(()),
        }
    }

    pub fn settings(&self) -> Settings {
        self.state.lock().unwrap().settings
    }

    /// Changes the settings and saves them. They apply even if saving fails.
    pub fn set(&self, change: impl FnOnce(&mut Settings)) -> std::io::Result<()> {
        // Written under the lock, so two changes can't be saved in the wrong order.
        let mut state = self.state.lock().unwrap();
        change(&mut state.settings);
        self.changed.send_replace(());
        crate::record::replace(&self.path, &serde_json::to_vec(&state.settings)?)
    }

    pub fn order(&self) -> Vec<u64> {
        self.state.lock().unwrap().order.clone()
    }

    /// Puts downloads in this order and saves it. It applies even if saving fails.
    pub fn reorder(&self, order: Vec<u64>) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.order = order;
        self.changed.send_replace(());
        crate::record::replace(
            &self.path.with_extension("order"),
            &serde_json::to_vec(&state.order)?,
        )
    }

    /// Sorts downloads earlier in the queue first.
    pub fn place(&self, id: u64) -> (usize, u64) {
        self.state.lock().unwrap().place(id)
    }

    pub fn running(&self) -> usize {
        self.state.lock().unwrap().running
    }

    pub fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub fn join(&self, id: u64, by_hand: bool) {
        self.state.lock().unwrap().waiting.insert(id, by_hand);
    }

    pub fn leave(&self, id: u64) {
        self.state.lock().unwrap().waiting.remove(&id);
        self.changed.send_replace(());
    }

    /// A place for a waiting download, if there is one and it is next.
    pub fn take(self: &Arc<Self>, id: u64) -> Option<Slot> {
        let mut state = self.state.lock().unwrap();
        let stopped = state.settings.stopped;
        // Checked first: every waiting download asks on every change.
        if state.closing || state.running >= state.settings.limit {
            return None;
        }
        let next = state
            .waiting
            .iter()
            .filter(|(_, &by_hand)| by_hand || !stopped)
            .map(|(&id, _)| id)
            .min_by_key(|&id| state.place(id));
        if next != Some(id) {
            return None;
        }
        state.waiting.remove(&id);
        state.running += 1;
        self.changed.send_replace(());
        Some(Slot(self.clone()))
    }

    /// A place straight away, over the limit if need be, because the user asked for this one.
    pub fn force(self: &Arc<Self>, id: u64) -> Slot {
        let mut state = self.state.lock().unwrap();
        state.waiting.remove(&id);
        state.running += 1;
        self.changed.send_replace(());
        Slot(self.clone())
    }

    /// No more places, because zipdm is quitting.
    pub fn close(&self) {
        self.state.lock().unwrap().closing = true;
    }
}
