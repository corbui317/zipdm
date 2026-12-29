//! The one speed limit that every stream of every download shares.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

const MAX_KB: u64 = 1 << 30;

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Settings {
    on: bool,
    /// KB a second, kept while the limit is off.
    kb: u64,
}

/// shortcut: paces what is read, so each open connection can still fill its socket buffers, and many
/// streams at a low limit may be dropped by the server as too slow; open fewer connections while
/// limited (reqwest can't shrink the buffers) if calls still stutter or downloads keep reconnecting.
pub struct Throttle {
    path: PathBuf,
    settings: Mutex<Settings>,
    /// When the bytes let through so far are paid for. Waiters queue on it in turn, so each stream
    /// gets an equal share.
    paid: tokio::sync::Mutex<Instant>,
}

impl Throttle {
    pub fn load(path: PathBuf) -> Throttle {
        let mut settings: Settings = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Settings { on: false, kb: 1024 });
        settings.kb = settings.kb.clamp(1, MAX_KB);
        Throttle {
            path,
            settings: Mutex::new(settings),
            paid: tokio::sync::Mutex::new(Instant::now()),
        }
    }

    /// Whether the limit is on, and its KB a second.
    pub fn get(&self) -> (bool, u64) {
        let settings = *self.settings.lock().unwrap();
        (settings.on, settings.kb)
    }

    /// Changes the limit and saves it. It applies even if saving fails.
    pub fn set(&self, on: bool, kb: u64) -> std::io::Result<()> {
        // Written under the lock, so two changes can't be saved in the wrong order.
        let mut settings = self.settings.lock().unwrap();
        *settings = Settings {
            on,
            kb: kb.clamp(1, MAX_KB),
        };
        crate::record::replace(&self.path, &serde_json::to_vec(&*settings)?)
    }

    fn rate(&self) -> Option<u64> {
        let (on, kb) = self.get();
        on.then_some(kb * 1024)
    }

    /// The most to ask for at once: small enough that many streams each get a turn every few seconds.
    pub fn piece(&self) -> usize {
        self.rate()
            .map_or(usize::MAX, |rate| (rate / 32).clamp(1024, 16 * 1024) as usize)
    }

    /// Returns once `bytes` more fit within the limit.
    pub async fn take(&self, bytes: usize) {
        if self.rate().is_none() {
            return;
        }
        let mut paid = self.paid.lock().await;
        // Idle time earns no more than this, which also covers a timer that wakes late.
        let slack = Duration::from_millis(100);
        let since = Instant::now()
            .checked_sub(slack)
            .map_or(*paid, |earliest| earliest.max(*paid));
        // Looked at again every so often, so a changed limit applies to those already waiting.
        while let Some(rate) = self.rate() {
            let due = since + Duration::from_secs_f64(bytes as f64 / rate as f64);
            let now = Instant::now();
            if now >= due {
                *paid = due;
                return;
            }
            tokio::time::sleep_until(due.min(now + slack)).await;
        }
    }
}
