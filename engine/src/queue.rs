//! The Main queue: how many downloads run at once, and whether it is stopped.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    /// Downloads waiting for a place, oldest first; true for one that may start while the queue is stopped.
    waiting: BTreeMap<u64, bool>,
    closing: bool,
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
    pub fn load(path: PathBuf) -> Queue {
        let settings = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Queue {
            path,
            state: Mutex::new(State {
                settings,
                running: 0,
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
        let new = self.path.with_extension("new");
        std::fs::write(&new, serde_json::to_vec(&state.settings)?)?;
        std::fs::rename(new, &self.path)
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
        let next = state.waiting.iter().find(|(_, &by_hand)| by_hand || !stopped);
        if state.closing || state.running >= state.settings.limit || next.map(|(&next, _)| next) != Some(id) {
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
