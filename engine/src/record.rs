//! What is saved about each listed download, so it survives a quit, a crash or a power cut.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A record in memory, shared with the streams that add to it.
pub type Shared = Arc<Mutex<Record>>;

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub link: String,
    pub folder: PathBuf,
    /// The Downloads folder to sort into by type; `None` when the file goes straight into `folder`.
    #[serde(default)]
    pub sort_in: Option<PathBuf>,
    pub streams: usize,
    pub paused: bool,
    /// Started by hand, so it runs even while the queue is stopped.
    #[serde(default)]
    pub forced: bool,
    /// Stopped along with the queue.
    #[serde(default)]
    pub held: bool,
    /// Had a place among the running downloads, so it carries on straight away after a restart.
    #[serde(default)]
    pub running: bool,
    /// When the link was added, in seconds since 1970; 0 in a record saved before this was kept.
    #[serde(default)]
    pub added: u64,
    /// Stopped because the server has a different file now.
    #[serde(default)]
    pub changed: bool,
    /// Stopped because the server refuses the link, until a fresh one is given.
    #[serde(default)]
    pub expired: bool,
    /// Given a fresh link whose file hasn't been compared yet.
    #[serde(default)]
    pub unchecked: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// Where the finished file went, and whether it could be marked as from the internet.
    #[serde(default)]
    pub finished: Option<(PathBuf, bool)>,
    /// `None` until the server has first answered; the fields below mean nothing until then.
    pub name: Option<String>,
    pub temporary: Option<PathBuf>,
    pub total: Option<u64>,
    /// The server's tag, date and encoding for the version of the file the data came from.
    pub version: [Option<Vec<u8>>; 3],
    pub resumable: bool,
    pub parts: Vec<Part>,
    /// A file about to be made: the temporary one, or the empty one that holds the final name.
    #[serde(default)]
    pub creating: Option<PathBuf>,
    /// All the data is on disk, and only the rename is left.
    #[serde(default)]
    pub complete: bool,
}

/// The bytes from `start` up to `end`, the first `done` of which are written.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Part {
    pub start: u64,
    pub end: u64,
    pub done: u64,
}

impl Part {
    /// The bytes written, and how many there are to write, if the end is known.
    pub fn progress(&self, total: Option<u64>) -> (u64, Option<u64>) {
        // A server that sends no parts leaves the end open, though it may have said the size.
        let end = Some(self.end).filter(|&end| end != u64::MAX).or(total);
        (self.done, end.map(|end| end.saturating_sub(self.start)))
    }
}

impl Record {
    pub fn downloaded(&self) -> u64 {
        self.parts.iter().map(|part| part.done).sum()
    }

    /// Whether a missing partial file has really been deleted, rather than being on a drive that's away:
    /// its folder is there, or was a sorting folder inside Downloads that has been deleted too.
    pub fn gone_for_good(&self) -> bool {
        let deleted = || {
            let missing = std::fs::symlink_metadata(&self.folder)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            let inside = |downloads: &PathBuf| downloads.is_dir() && self.folder.starts_with(downloads);
            missing && self.sort_in.as_ref().is_some_and(inside)
        };
        self.folder.is_dir() || deleted()
    }

    /// Forgets everything learned from the server, so the download starts over.
    pub fn start_over(&mut self) {
        if let Some(temporary) = self.temporary.take() {
            let _ = std::fs::remove_file(temporary);
        }
        self.name = None;
        self.complete = false;
        self.unchecked = false;
        self.parts = Vec::new();
    }
}

pub fn path(state: &Path, id: u64) -> PathBuf {
    state.join(format!("{id}.json"))
}

pub fn load(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Every readable record in `state`, oldest first.
pub fn load_all(state: &Path) -> Vec<(u64, Record)> {
    let mut records: Vec<(u64, Record)> = ids(state)
        .filter_map(|id| Some((id, load(&path(state, id))?)))
        .collect();
    records.sort_by_key(|&(id, _)| id);
    records
}

pub fn ids(state: &Path) -> impl Iterator<Item = u64> {
    std::fs::read_dir(state)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .to_str()?
                .strip_suffix(".json")?
                .parse()
                .ok()
        })
}

/// Writes the record. The data it describes is put on disk first, so it never claims more than the
/// file holds, and it replaces the old record in one step, so a crash leaves one or the other whole.
pub fn save(path: &Path, record: &Record) -> std::io::Result<()> {
    if let Some(temporary) = &record.temporary {
        File::options().write(true).open(temporary)?.sync_data()?;
    }
    replace(path, &serde_json::to_vec(record)?)
}

/// Writes `bytes` to `path` in one step: a crash or power cut leaves the old file or the new one.
pub fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let mut file = File::create(&new)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(new, path)
}
