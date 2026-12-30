//! All download logic. Knows nothing about the interface: commands go in, events come out.

mod checksum;
mod name;
mod queue;
mod record;
mod sort;
mod throttle;

pub use checksum::verify;
pub use sort::{Category, Rules};

use bytes::Bytes;
use queue::{Queue, Slot};
use record::{Part, Record, Shared};
use reqwest::{header, Response, StatusCode};

use sort::Sorting;
use std::collections::{HashMap, VecDeque};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use throttle::Throttle;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    /// Also sent again each time a paused or restored download shows up or carries on.
    Started {
        id: u64,
        name: String,
        total: Option<u64>,
        /// False when a pause or a restart means downloading from the beginning. None until the server
        /// has answered.
        resumable: Option<bool>,
        /// Seconds since 1970; 0 when unknown.
        added: u64,
        link: String,
        /// Where the file is being saved.
        folder: PathBuf,
        /// Why it last failed, kept across restarts.
        error: Option<String>,
    },
    Progress {
        id: u64,
        downloaded: u64,
        total: Option<u64>,
        /// Bytes a second, over the last couple of seconds.
        speed: u64,
        /// For each stream, the bytes it has and how many it is to fetch, if that is known.
        streams: Vec<(u64, Option<u64>)>,
    },
    Paused {
        id: u64,
    },
    /// Waiting for the queue to start it.
    Queued {
        id: u64,
        /// It was running when the queue was stopped.
        held: bool,
    },
    Removed {
        id: u64,
    },
    /// The connection is down, and it will be tried again after a wait. `pause` or `remove` ends that.
    Retrying {
        id: u64,
        /// What went wrong.
        message: String,
    },
    /// The server has a different file now. What was downloaded is kept until `start_over` or `remove`.
    Changed {
        id: u64,
    },
    /// The server refuses the link. What was downloaded is kept until `set_link` or `remove`.
    Expired {
        id: u64,
    },
    Finished {
        id: u64,
        path: PathBuf,
        /// False when the file couldn't be marked as from the internet, so the system won't warn.
        marked: bool,
        /// Said again about a download that finished earlier, so it isn't news.
        earlier: bool,
    },
    Failed {
        id: u64,
        message: String,
        /// The progress is kept, and `resume` carries on from it.
        resumable: bool,
    },
}

enum Command {
    Pause,
    /// Stop, because the queue was stopped. Starting the queue carries on.
    Hold,
    Resume,
    Remove,
    /// Save and stop, because zipdm is quitting.
    Close,
    StartOver,
    NewLink(String),
    /// Say again what this download is, for an interface that has just started listening.
    Show,
}

pub struct Engine {
    client: reqwest::Client,
    events: mpsc::UnboundedSender<Event>,
    state: PathBuf,
    next_id: AtomicU64,
    queue: Arc<Queue>,
    throttle: Arc<Throttle>,
    sorting: Arc<Sorting>,
    streams: AtomicUsize,
    downloads: Mutex<HashMap<u64, mpsc::UnboundedSender<Command>>>,
    /// Held so that a second zipdm can't write to the same downloads.
    _lock: std::fs::File,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.queue.close();
    }
}

impl Engine {
    /// An engine that keeps its list of downloads in the folder `state`.
    pub fn new(state: PathBuf) -> Result<(Engine, mpsc::UnboundedReceiver<Event>), String> {
        std::fs::create_dir_all(&state).map_err(save_error)?;
        let lock = std::fs::File::create(state.join("lock")).map_err(save_error)?;
        // A Mac starts the updated zipdm before the old one has exited, so give that one time to let go.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::WouldBlock) => return Err("zipdm is already running.".to_string()),
                Err(std::fs::TryLockError::Error(error)) => return Err(save_error(error)),
            }
        }
        let (events, receiver) = mpsc::unbounded_channel();
        let client = reqwest::Client::builder()
            .user_agent(concat!("zipdm/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .build()
            .expect("couldn't start the HTTP client");
        let engine = Engine {
            client,
            events,
            next_id: AtomicU64::new(record::ids(&state).max().unwrap_or(0) + 1),
            queue: Arc::new(Queue::load(
                state.join("queue.settings"),
                &record::ids(&state).collect(),
            )),
            throttle: Arc::new(Throttle::load(state.join("speed.settings"))),
            sorting: Arc::new(Sorting::load(state.join("sort.settings"))),
            state,
            streams: AtomicUsize::new(8),
            downloads: Mutex::default(),
            _lock: lock,
        };
        Ok((engine, receiver))
    }

    /// How many downloads are under way: not paused, queued, waiting to retry, finished or failed.
    pub fn running(&self) -> usize {
        self.queue.running()
    }

    /// Whether the queue is stopped, and how many downloads it runs at once.
    pub fn queue(&self) -> (bool, usize) {
        let settings = self.queue.settings();
        (settings.stopped, settings.limit)
    }

    /// How many downloads the queue runs at once, from 1 to 32. Ones already running carry on.
    pub fn set_limit(&self, limit: usize) -> Result<(), String> {
        self.queue
            .set(|settings| settings.limit = limit.clamp(1, 32))
            .map_err(save_error)
    }

    /// The ids [`Engine::reorder`] was last given. Downloads not among them come after, oldest first.
    pub fn order(&self) -> Vec<u64> {
        self.queue.order()
    }

    /// Sets which downloads the queue starts first. Ones already running carry on.
    pub fn reorder(&self, ids: Vec<u64>) -> Result<(), String> {
        self.queue.reorder(ids).map_err(save_error)
    }

    /// Lets the queue start downloads again. Ones the user stopped stay stopped.
    pub fn start_queue(&self) -> Result<(), String> {
        self.queue
            .set(|settings| settings.stopped = false)
            .map_err(save_error)
    }

    /// Stops every running download, keeping what it has, and starts no more until `start_queue`.
    pub fn stop_queue(&self) -> Result<(), String> {
        let saved = self
            .queue
            .set(|settings| settings.stopped = true)
            .map_err(save_error);
        for download in self.downloads.lock().unwrap().values() {
            let _ = download.send(Command::Hold);
        }
        saved
    }

    /// Whether the speed limit is on, and its KB a second.
    pub fn speed_limit(&self) -> (bool, u64) {
        self.throttle.get()
    }

    /// The speed all downloads share, in KB (1024 bytes) a second. Applies to running ones too.
    pub fn set_speed_limit(&self, on: bool, kb: u64) -> Result<(), String> {
        self.throttle.set(on, kb).map_err(save_error)
    }

    /// Which folder each type of file goes to.
    pub fn sorting(&self) -> Rules {
        self.sorting.get()
    }

    /// Changes where files go. One already saving into a folder stays there unless it has to start over.
    pub fn set_sorting(&self, rules: Rules) -> Result<(), String> {
        self.sorting.set(rules)
    }

    /// How many connections each download added from now on uses, from 1 to 32.
    pub fn set_streams(&self, streams: usize) {
        self.streams.store(streams.clamp(1, 32), Ordering::Relaxed);
    }

    /// Starts downloading `link` into `folder`. Must be called inside a Tokio runtime.
    /// A refused link is returned as the error; anything later arrives as an [`Event`].
    pub fn add(&self, link: &str, folder: PathBuf) -> Result<u64, String> {
        self.insert(link, folder, None, false)
    }

    /// As [`Engine::add`], but starts straight away, even past the limit or with the queue stopped.
    pub fn add_now(&self, link: &str, folder: PathBuf) -> Result<u64, String> {
        self.insert(link, folder, None, true)
    }

    /// As [`Engine::add`], or `add_now` if `now`, but into the folder for the file's type in `downloads`.
    pub fn add_sorted(&self, link: &str, downloads: PathBuf, now: bool) -> Result<u64, String> {
        self.insert(link, downloads.clone(), Some(downloads), now)
    }

    /// The name and size the server gives for `link`, without downloading it.
    pub async fn probe(&self, link: &str) -> Result<(String, Option<u64>), String> {
        let url = parse(link.trim())?;
        match request(&self.client, url).await {
            Ok((response, ranged)) => Ok((
                name::from_response(&response),
                ranged.or(response.content_length()),
            )),
            Err(
                Error::Lost(message)
                | Error::Expired(message)
                | Error::Failed(message)
                | Error::Blocked(message),
            ) => Err(message),
            Err(Error::Changed) => Err(LOST.to_string()),
        }
    }

    /// Those of `links` that are already listed.
    pub fn listed(&self, links: Vec<String>) -> Vec<String> {
        let listed: std::collections::HashSet<_> = record::load_all(&self.state)
            .iter()
            .filter_map(|(_, record)| parse(&record.link).ok())
            .collect();
        links
            .into_iter()
            .filter(|link| parse(link.trim()).is_ok_and(|url| listed.contains(&url)))
            .collect()
    }

    fn insert(
        &self,
        link: &str,
        folder: PathBuf,
        sort_in: Option<PathBuf>,
        now: bool,
    ) -> Result<u64, String> {
        let link = link.trim();
        parse(link)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let record = Record {
            link: link.to_string(),
            folder,
            sort_in,
            streams: self.streams.load(Ordering::Relaxed),
            paused: false,
            forced: now,
            held: false,
            // Takes its place in `spawn`, as one that was running does.
            running: now,
            added: std::time::UNIX_EPOCH.elapsed().map_or(0, |since| since.as_secs()),
            changed: false,
            expired: false,
            unchecked: false,
            error: None,
            finished: None,
            name: None,
            temporary: None,
            total: None,
            version: Default::default(),
            resumable: false,
            parts: Vec::new(),
            creating: None,
            complete: false,
        };
        record::save(&record::path(&self.state, id), &record).map_err(save_error)?;
        self.spawn(id, record, false);
        Ok(id)
    }

    /// Brings back the downloads from before: finished and paused ones stay so, the rest carry on.
    /// Must be called inside a Tokio runtime.
    pub fn restore(&self) {
        let mut records = record::load_all(&self.state);
        records.retain(|(id, _)| {
            let listed = self.downloads.lock().unwrap().contains_key(id);
            if listed {
                self.send(*id, Command::Show);
            }
            !listed
        });
        // Before any download starts, so none can make a file that another's claim then removes.
        let owned: Vec<PathBuf> = records.iter().filter_map(|(_, r)| r.temporary.clone()).collect();
        for (_, record) in &mut records {
            // Killed between making a file and saving that it had. Only an empty one goes, and never
            // once the temporary file is gone, as the claimed name then holds the finished download.
            if let Some(path) = record.creating.take() {
                let unrenamed = record
                    .temporary
                    .as_ref()
                    .is_none_or(|temporary| temporary.exists());
                let empty = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == 0);
                if unrenamed && empty && !owned.contains(&path) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        // The ones that were running take their places before any that were waiting.
        // The rest join in queue order, so a free place never goes to one further back.
        records.sort_by_key(|(id, record)| (!record.running, self.queue.place(*id)));
        for (id, record) in records {
            self.spawn(id, record, true);
        }
    }

    /// Stops the download's traffic, keeping what it has.
    pub fn pause(&self, id: u64) {
        self.send(id, Command::Pause);
    }

    pub fn resume(&self, id: u64) {
        self.send(id, Command::Resume);
    }

    /// Forgets a download and deletes its temporary file. A finished file is left alone.
    pub fn remove(&self, id: u64) {
        self.send(id, Command::Remove);
    }

    /// Where a finished download's file went. `None` for one that hasn't finished or isn't listed.
    pub fn finished_path(&self, id: u64) -> Option<PathBuf> {
        Some(record::load(&record::path(&self.state, id))?.finished?.0)
    }

    /// Moves a finished download's file to the Recycle Bin or Trash, never deleting it outright. The
    /// download stays listed until `remove`. False when the file is no longer there.
    pub async fn trash(&self, id: u64) -> Result<bool, String> {
        let record = record::load(&record::path(&self.state, id));
        let Some((path, size)) = record.and_then(|r| Some((r.finished.clone()?.0, r.downloaded()))) else {
            return Err("That download hasn't finished.".to_string());
        };
        tokio::task::spawn_blocking(move || move_to_trash(&path, size))
            .await
            .map_err(|_| "Couldn't move the file to the trash.".to_string())?
    }

    /// Stops every download and returns once each has saved its progress. They are not marked as
    /// paused, so [`Engine::restore`] carries them on.
    pub async fn close(&self) {
        self.queue.close();
        let downloads: Vec<_> = self.downloads.lock().unwrap().values().cloned().collect();
        for download in &downloads {
            let _ = download.send(Command::Close);
        }
        for download in &downloads {
            download.closed().await;
        }
    }

    /// Deletes what a stopped download has and downloads the server's current file.
    pub fn start_over(&self, id: u64) {
        self.send(id, Command::StartOver);
    }

    /// Gives a stopped download a fresh link and carries on, after the same check as `resume`: a
    /// different file is `Changed`, and nothing is joined to what is kept.
    pub fn set_link(&self, id: u64, link: &str) -> Result<(), String> {
        let link = link.trim();
        parse(link)?;
        self.send(id, Command::NewLink(link.to_string()));
        Ok(())
    }

    fn send(&self, id: u64, command: Command) {
        if let Some(download) = self.downloads.lock().unwrap().get(&id) {
            let _ = download.send(command);
        }
    }

    fn spawn(&self, id: u64, record: Record, restored: bool) {
        let (commands, receiver) = mpsc::unbounded_channel();
        self.downloads.lock().unwrap().insert(id, commands);
        // Taken here, not in the task, so places go in the order of adding and show as soon as `add` returns.
        let slot = if record.paused || record.finished.is_some() {
            None
        } else if record.running && (record.forced || !self.queue.settings().stopped) {
            Some(self.queue.force(id))
        } else {
            self.queue.join(id, record.forced);
            self.queue.take(id)
        };
        let download = Download {
            id,
            client: self.client.clone(),
            events: self.events.clone(),
            queue: self.queue.clone(),
            throttle: self.throttle.clone(),
            sorting: self.sorting.clone(),
            path: record::path(&self.state, id),
            record: Arc::new(Mutex::new(record)),
        };
        tokio::spawn(download.drive(receiver, restored, slot));
    }
}

const LOST: &str = "The connection was lost before the file was complete.";

/// Why a transfer ended early.
enum Error {
    /// The server has a different file now. Never retried: only the user can say what to do.
    Changed,
    /// The connection or the server let us down, so trying again may work.
    Lost(String),
    /// The server refuses the link. Only a fresh one will do.
    Expired(String),
    Failed(String),
    /// The sorting folder can't be made. The link is kept, to try again once the rules are fixed.
    Blocked(String),
}

impl From<String> for Error {
    fn from(message: String) -> Error {
        Error::Failed(message)
    }
}

/// An answer that wasn't what we asked for. A busy or broken server may answer properly later.
fn refused(status: StatusCode, message: String) -> Error {
    let passing = status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        );
    let expired = matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE
    );
    if passing {
        Error::Lost(message)
    } else if expired {
        Error::Expired(message)
    } else {
        Error::Failed(message)
    }
}

/// The wait before the next try, after `tries` waits with nothing to show for them.
fn backoff(tries: u32) -> Duration {
    Duration::from_secs((1 << tries.min(5)).min(30))
}

fn parse(link: &str) -> Result<reqwest::Url, String> {
    reqwest::Url::parse(link)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .ok_or_else(|| "That isn't an HTTP or HTTPS link.".to_string())
}

/// One of the downloads under way, for as long as it is held.
struct Counted(Arc<AtomicUsize>);

impl Counted {
    fn new(running: &Arc<AtomicUsize>) -> Counted {
        running.fetch_add(1, Ordering::SeqCst);
        Counted(running.clone())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How a stretch of downloading ended.
enum End {
    /// The path, and whether it could be marked as from the internet.
    Finished(PathBuf, bool),
    /// All the data is there, but it couldn't be given its name.
    Unnamed(String),
    /// It had already finished before zipdm last stopped.
    Gone,
    Paused,
    /// The queue was stopped.
    Held,
    Removed,
    Changed,
    Expired(String),
    /// The engine was dropped.
    Closed,
    Lost(String),
    Failed(String),
    Blocked(String),
}

struct Download {
    id: u64,
    client: reqwest::Client,
    events: mpsc::UnboundedSender<Event>,
    queue: Arc<Queue>,
    throttle: Arc<Throttle>,
    sorting: Arc<Sorting>,
    /// Where the record is saved.
    path: PathBuf,
    record: Shared,
}

impl Download {
    /// Lives as long as the download is listed, so only one place ever changes its files.
    /// `keep` is true once the download has outlived a pause or a restart: from then on a failure never
    /// throws it away, so being offline can't lose the link.
    async fn drive(
        self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut keep: bool,
        // Dropped before the event that says so, so whoever hears it already sees the lower count.
        mut slot: Option<Slot>,
    ) {
        if keep {
            self.announce();
        }
        // True when what comes next must be checked against what was there before: from a lost connection
        // until it is paused or stopped some other way, and when trying a changed file again.
        let mut retrying = false;
        let mut tries = 0;
        // Set once it has said it is waiting for a place: whether it said the queue's stop holds it.
        let mut queued = None;
        loop {
            let (paused, finished) = {
                let record = self.record.lock().unwrap();
                (record.paused, record.finished.is_some())
            };
            if finished {
                match commands.recv().await {
                    Some(Command::Remove) if self.removed() => return,
                    Some(Command::Show) => self.announce(),
                    Some(Command::Close) | None => return,
                    Some(_) => {}
                }
                continue;
            }
            if paused {
                (retrying, tries) = (false, 0);
                match commands.recv().await {
                    Some(Command::Resume) => {
                        slot = Some(self.by_hand());
                        queued = None;
                        {
                            let mut record = self.record.lock().unwrap();
                            record.paused = false;
                            retrying = record.changed || record.expired;
                            record.changed = false;
                            record.expired = false;
                        }
                        self.save().await;
                    }
                    Some(Command::Remove) if self.removed() => return,
                    Some(Command::NewLink(link)) => {
                        slot = Some(self.by_hand());
                        queued = None;
                        // Checked against what is kept before anything is joined to it.
                        retrying = true;
                        {
                            let mut record = self.record.lock().unwrap();
                            record.link = link;
                            // Saved, so a stop or a restart before the server answers can't skip the check.
                            record.unchecked = true;
                            record.error = None;
                            record.paused = false;
                            record.changed = false;
                            record.expired = false;
                        }
                        self.save().await;
                        self.show();
                    }
                    // Not while the link is dead: it would only lose what is kept.
                    Some(Command::StartOver) if self.record.lock().unwrap().expired => {}
                    Some(Command::StartOver) => match self.delete_partial() {
                        Ok(()) => {
                            slot = Some(self.by_hand());
                            queued = None;
                            {
                                let mut record = self.record.lock().unwrap();
                                record.start_over();
                                record.paused = false;
                                record.changed = false;
                            }
                            self.save().await;
                        }
                        Err(error) => self.cant_delete(error),
                    },
                    Some(Command::Show) => self.announce(),
                    Some(Command::Pause | Command::Hold | Command::Remove) => {}
                    Some(Command::Close) | None => return,
                }
                continue;
            }
            let id = self.id;
            if slot.is_none() {
                // A link that has had to wait isn't a typo just made, so a failure never throws it away.
                keep = true;
                let forced = self.record.lock().unwrap().forced;
                self.queue.join(id, forced);
                let mut changes = self.queue.changes();
                let command = match commands.try_recv() {
                    Ok(command) => Some(command),
                    Err(mpsc::error::TryRecvError::Disconnected) => None,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        slot = self.queue.take(id);
                        if slot.is_some() {
                            self.record.lock().unwrap().held = false;
                            // Or it would go on showing as waiting until data arrived.
                            if queued.take().is_some() {
                                if retrying {
                                    self.emit_retrying();
                                } else {
                                    self.show();
                                }
                            }
                            continue;
                        }
                        // Said again when the queue is stopped or started meanwhile.
                        if queued != Some(self.held()) {
                            self.show();
                            queued = Some(self.emit_queued());
                        }
                        tokio::select! {
                            command = commands.recv() => command,
                            _ = changes.changed() => continue,
                        }
                    }
                };
                match command {
                    Some(Command::Pause) => {
                        keep = true;
                        self.record.lock().unwrap().paused = true;
                        self.queue.leave(id);
                        self.save().await;
                        self.emit(Event::Paused { id });
                        queued = None;
                    }
                    Some(Command::Resume) => {
                        slot = Some(self.by_hand());
                        self.save().await;
                        if queued.take().is_some() {
                            self.show();
                        }
                    }
                    Some(Command::Hold) => {
                        self.record.lock().unwrap().forced = false;
                        self.save().await;
                    }
                    Some(Command::Remove) => {
                        if self.removed() {
                            self.queue.leave(id);
                            return;
                        }
                        self.queue.leave(id);
                        queued = None;
                    }
                    Some(Command::Show) => {
                        self.announce();
                        queued = Some(self.emit_queued());
                    }
                    // Only a stopped download is offered these.
                    Some(Command::StartOver | Command::NewLink(_)) => {}
                    Some(Command::Close) | None => return,
                }
                continue;
            }
            let before = {
                let mut record = self.record.lock().unwrap();
                record.running = true;
                record.downloaded()
            };
            let end = match self.run(&mut commands, retrying).await {
                // A new link that has never answered may be a typo, so that fails straight away.
                End::Lost(message) | End::Expired(message)
                    if !(keep || self.record.lock().unwrap().name.is_some()) =>
                {
                    End::Failed(message)
                }
                End::Blocked(message) => {
                    keep = true;
                    End::Failed(message)
                }
                end => end,
            };
            match end {
                End::Finished(path, marked) => {
                    {
                        let mut record = self.record.lock().unwrap();
                        record.finished = Some((path.clone(), marked));
                        record.temporary = None;
                        record.creating = None;
                    }
                    // Saved before it is announced, so what was heard of is still listed after a quit.
                    // shortcut: a crash or failed save just after the rename still drops it from the
                    // list (the file is kept); record the final name before renaming if that is seen.
                    self.save().await;
                    drop(slot.take());
                    self.emit(Event::Finished {
                        id,
                        path,
                        marked,
                        earlier: false,
                    });
                }
                End::Unnamed(message) => {
                    drop(slot.take());
                    let _ = std::fs::remove_file(&self.path);
                    return self.emit(Event::Failed {
                        id,
                        message,
                        resumable: false,
                    });
                }
                End::Gone => {
                    let _ = std::fs::remove_file(&self.path);
                    // Or the interface would show it as downloading for good.
                    return self.emit(Event::Removed { id });
                }
                End::Paused => {
                    keep = true;
                    self.record.lock().unwrap().paused = true;
                    self.save().await;
                    drop(slot.take());
                    self.emit(Event::Paused { id });
                }
                End::Held => {
                    keep = true;
                    self.hold();
                    self.save().await;
                    drop(slot.take());
                }
                End::Removed => {
                    drop(slot.take());
                    if self.removed() {
                        return;
                    }
                }
                End::Changed => {
                    keep = true;
                    {
                        let mut record = self.record.lock().unwrap();
                        record.paused = true;
                        record.changed = true;
                    }
                    self.save().await;
                    drop(slot.take());
                    self.emit(Event::Changed { id });
                }
                End::Expired(message) => {
                    keep = true;
                    {
                        let mut record = self.record.lock().unwrap();
                        record.paused = true;
                        record.expired = true;
                        record.error = Some(message);
                    }
                    self.save().await;
                    drop(slot.take());
                    self.emit(Event::Expired { id });
                }
                End::Closed => return self.save().await,
                // shortcut: one that can't resume starts over on every try, so a server that always cuts it
                // short uses data until the user stops it; limit the tries if that happens in practice.
                End::Lost(message) => {
                    (keep, retrying) = (true, true);
                    {
                        let mut record = self.record.lock().unwrap();
                        record.error = Some(message);
                        record.running = false;
                        // One that can't resume starts from zero each time, so its waits keep growing.
                        if record.resumable && record.downloaded() > before {
                            tries = 0;
                        }
                    }
                    self.save().await;
                    // Waiting gives up its place.
                    drop(slot.take());
                    self.emit_retrying();
                    let delay = tokio::time::sleep(backoff(tries));
                    tokio::pin!(delay);
                    tries += 1;
                    loop {
                        tokio::select! {
                            _ = &mut delay => {}
                            command = commands.recv() => match command {
                                Some(Command::Pause) => {
                                    keep = true;
                                    self.record.lock().unwrap().paused = true;
                                    self.save().await;
                                    self.emit(Event::Paused { id });
                                }
                                Some(Command::Hold) => {
                                    self.hold();
                                    self.save().await;
                                }
                                Some(Command::Resume) => {
                                    slot = Some(self.by_hand());
                                    self.save().await;
                                }
                                Some(Command::Remove) if self.removed() => return,
                                Some(Command::Remove) => {}
                                Some(Command::Show) => {
                                    self.announce();
                                    self.emit_retrying();
                                    continue;
                                }
                                Some(Command::StartOver | Command::NewLink(_)) => continue,
                                Some(Command::Close) | None => return,
                            },
                        }
                        break;
                    }
                }
                End::Blocked(_) => unreachable!("turned into Failed above"),
                End::Failed(message) => {
                    let resumable = {
                        let mut record = self.record.lock().unwrap();
                        let kept = keep || (record.resumable && record.name.is_some());
                        record.paused = kept;
                        record.error = Some(message.clone());
                        kept
                    };
                    if resumable {
                        self.save().await;
                    } else {
                        let _ = self.discard();
                    }
                    drop(slot.take());
                    self.emit(Event::Failed {
                        id,
                        message,
                        resumable,
                    });
                    if !resumable {
                        return;
                    }
                }
            }
        }
    }

    async fn run(&self, commands: &mut mpsc::UnboundedReceiver<Command>, retrying: bool) -> End {
        let (fresh, whole) = {
            let mut record = self.record.lock().unwrap();
            if let Some(temporary) = record.temporary.clone().filter(|_| record.name.is_some()) {
                let length = match std::fs::metadata(&temporary) {
                    Ok(metadata) => Some(metadata.len()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound && record.gone_for_good() => {
                        None
                    }
                    // An unplugged or offline drive: the data may well still be there.
                    Err(error) => return End::Failed(format!("Couldn't open the partial file: {error}.")),
                };
                let complete = record.complete
                    || record.resumable && record.parts.iter().all(|p| p.done == p.end - p.start);
                let held = record
                    .parts
                    .iter()
                    .filter(|p| p.done > 0)
                    .map(|p| p.start + p.done);
                if length.is_none() && complete {
                    return End::Gone;
                }
                // A file shorter than the record says was changed by something else.
                if (record.resumable || record.complete) && length.is_none_or(|l| l < held.max().unwrap_or(0))
                {
                    record.start_over();
                }
            }
            // One that can't resume keeps what it has until the server answers.
            let fresh = record.name.is_none() || !(record.resumable || record.complete);
            (fresh, record.complete)
        };
        // A fresh one shows itself once the server has named the file.
        // A retry keeps showing as one until data arrives.
        if !fresh && !retrying {
            self.show();
        }

        let transfer = async {
            // All here already: only the name is left to give.
            if whole {
                Ok(())
            } else if fresh {
                self.start(retrying).await
            } else {
                self.carry_on().await
            }
        };
        tokio::pin!(transfer);
        // Bytes on hand at recent moments; the oldest is what speed is measured from.
        let at_start = self.record.lock().unwrap().downloaded();
        let mut samples = VecDeque::from([(Instant::now(), at_start)]);
        let period = Duration::from_millis(200);
        let mut tick = tokio::time::interval_at(Instant::now() + period, period);
        let mut saved = Instant::now();
        loop {
            tokio::select! {
                done = &mut transfer => match done {
                    Ok(()) => break,
                    Err(Error::Changed) => return End::Changed,
                    Err(Error::Lost(message)) => return End::Lost(message),
                    Err(Error::Expired(message)) => return End::Expired(message),
                    Err(Error::Failed(message)) => return End::Failed(message),
                    Err(Error::Blocked(message)) => return End::Blocked(message),
                },
                // Returning drops the transfer, which stops every stream.
                command = commands.recv() => match command {
                    Some(Command::Pause) => return End::Paused,
                    Some(Command::Hold) => return End::Held,
                    Some(Command::Remove) => return End::Removed,
                    Some(Command::Resume | Command::StartOver | Command::NewLink(_)) => {}
                    Some(Command::Show) => {
                        self.show();
                        if retrying {
                            self.emit_retrying();
                        }
                    }
                    Some(Command::Close) | None => return End::Closed,
                },
                _ = tick.tick() => {
                    let now = self.record.lock().unwrap().downloaded();
                    // Old progress isn't news while a retry or a fresh start is still connecting.
                    if now > 0 && (now != at_start || !(retrying || fresh)) {
                        self.progress(now, speed(&mut samples, now));
                    }
                    // A crash loses no more than this much.
                    if saved.elapsed() >= Duration::from_secs(1) {
                        self.save().await;
                        saved = Instant::now();
                    }
                }
            }
        }
        let record = self.record.lock().unwrap().clone();
        let now = record.downloaded();
        self.progress(now, speed(&mut samples, now));
        let (Some(temporary), Some(name)) = (record.temporary, record.name) else {
            return End::Failed("The download stopped unexpectedly.".to_string());
        };
        // On disk before the file gets its real name, so a power cut can't leave a short "finished" file.
        let synced = match OpenOptions::new().write(true).open(&temporary).await {
            Ok(file) => file.sync_all().await,
            Err(error) => Err(error),
        };
        if let Err(error) = synced {
            return End::Failed(save_error(error));
        }
        // Recorded as complete first, so a crash just after the rename doesn't download it all again.
        self.record.lock().unwrap().complete = true;
        self.save().await;
        // The data is complete from here on, so a failure keeps it.
        // Marked before it gets its real name, so it never appears under that name unmarked.
        let marked = mark_from_internet(&temporary).await.is_ok();
        let claim = |path: &Path| self.claim(path);
        match take_final_name(&temporary, &record.folder, &name, claim).await {
            Ok(path) => {
                kill_point("renamed");
                End::Finished(path, marked)
            }
            Err(error) => End::Unnamed(format!(
                "Downloaded, but couldn't rename it: {error}. The file is at {}.",
                temporary.display()
            )),
        }
    }

    /// Downloads from the beginning.
    /// With `check`, a server offering a different file than before is `Changed`.
    async fn start(&self, check: bool) -> Result<(), Error> {
        let (link, mut folder, sort_in, streams) = {
            let record = self.record.lock().unwrap();
            (
                record.link.clone(),
                record.folder.clone(),
                record.sort_in.clone(),
                record.streams,
            )
        };
        let url = parse(&link)?;
        let client = &self.client;
        let (response, ranged) = request(client, url).await?;

        let name = name::from_response(&response);
        if is_compressed(&response, &name) {
            return Err("The server sent a compressed copy instead of the file."
                .to_string()
                .into());
        }
        let total = ranged.or(response.content_length());
        let size = ranged.unwrap_or(0);
        let streams = ranged.map_or(1, |size| size.min(streams as u64).max(1));
        let start = |i: u64| size / streams * i + i.min(size % streams);
        let spans: Vec<(u64, u64)> = (0..streams).map(|i| (start(i), start(i + 1))).collect();
        {
            let mut record = self.record.lock().unwrap();
            let resized = record.total.is_some() && record.total != total;
            if (check || record.unchecked)
                && record.name.is_some()
                && (resized || record.version != version(&response))
            {
                return Err(Error::Changed);
            }
            record.start_over();
        }
        // The type is only known now that the server has named the file.
        if let Some(downloads) = sort_in {
            folder = self.sorting.folder(&downloads, &name);
            std::fs::create_dir_all(&folder).map_err(|error| Error::Blocked(save_error(error)))?;
            self.record.lock().unwrap().folder = folder.clone();
        }

        // Made and recorded with no await between, so a pause can't leave a file nothing knows about.
        let claim = |path: &Path| self.claim(path);
        let (file, temporary) =
            create_new(&folder, &format!("{name}.zipdm-part"), claim).map_err(|error| {
                self.record.lock().unwrap().creating = None;
                save_error(error)
            })?;
        kill_point("created");
        let file = File::from_std(file);
        {
            let mut record = self.record.lock().unwrap();
            record.name = Some(name);
            record.temporary = Some(temporary.clone());
            record.creating = None;
            record.total = total;
            record.version = version(&response);
            // With no tag or date, a changed file of the same size would be joined onto the old one.
            record.resumable = size > 0 && record.version[..2].iter().any(Option::is_some);
            record.parts = spans
                .iter()
                .map(|&(start, end)| Part {
                    start,
                    end: if ranged.is_some() { end } else { u64::MAX },
                    done: 0,
                })
                .collect();
        }
        self.show();
        if streams > 1 {
            make_sparse(&file);
        }
        // Not `save`: a pause or remove could drop that half way, and it would finish after them.
        let record = self.record.lock().unwrap().clone();
        let _ = record::save(&self.path, &record);

        let mut writers = JoinSet::new();
        let opening = open_parts(
            client,
            response.url().clone(),
            version(&response),
            spans[1..].iter().copied(),
            size,
        );
        // How much more the first stream writes once it reaches the second part: nothing, or all the rest.
        let (decide, rest) = oneshot::channel();
        let rest = (streams > 1).then_some(rest);
        // How many streams are receiving, or about to.
        let live = Arc::default();
        // Held until the others are under way, so an early drop of the first doesn't restart them all.
        let others = Counted::new(&live);
        let first_length = if streams > 1 { Some(spans[0].1) } else { total };
        writers.spawn(stream(
            client.clone(),
            response.url().clone(),
            Counted::new(&live),
            live.clone(),
            receive(
                response,
                file,
                first_length,
                rest,
                self.record.clone(),
                0,
                self.throttle.clone(),
            ),
            self.record.clone(),
            0,
            self.throttle.clone(),
        ));
        if streams > 1 {
            match opening.await {
                Ok(parts) => {
                    for (i, (from, to, response)) in parts_in_order(parts).into_iter().enumerate() {
                        self.write_part(&mut writers, &live, &temporary, i + 1, from, to, response)
                            .await?;
                    }
                    let _ = decide.send(0);
                }
                // shortcut: a file replaced in this first moment isn't noticed until a resume;
                // check here too if that happens in practice.
                Err(refusal) => {
                    let mut record = self.record.lock().unwrap();
                    record.parts.truncate(1);
                    record.parts[0].end = size;
                    // shortcut: with one stream this is only learned on resume, so the first Stop isn't
                    // warned; ask for a second part up front if such servers turn up.
                    let whole_only = matches!(refusal, Refusal::WholeFile);
                    if whole_only {
                        record.resumable = false;
                    }
                    drop(record);
                    if whole_only {
                        self.show();
                    }
                    let _ = decide.send(size - spans[0].1);
                }
            }
        }
        drop(others);
        finish(writers).await
    }

    /// Saves the path of a file about to be made, so a kill can't leave one that nothing knows about.
    fn claim(&self, path: &Path) {
        let mut record = self.record.lock().unwrap();
        record.creating = Some(path.to_path_buf());
        let _ = record::save(&self.path, &record);
    }

    /// Fetches what is missing of each part, after checking the server still has the same file.
    async fn carry_on(&self) -> Result<(), Error> {
        let record = self.record.lock().unwrap().clone();
        let url = parse(&record.link)?;
        let (Some(temporary), Some(total)) = (record.temporary, record.total) else {
            return Err("The download stopped unexpectedly.".to_string().into());
        };
        let mut missing = record
            .parts
            .iter()
            .enumerate()
            .filter(|(_, part)| part.done < part.end - part.start)
            .map(|(i, part)| (i, part.start + part.done, part.end));
        // With nothing left to fetch there is nothing to join, so the server isn't asked.
        let Some((i, from, to)) = missing.next() else {
            return Ok(());
        };
        let range = format!("bytes={from}-{}", to - 1);
        let first = get(&self.client, url, Some(range)).await?;
        if changed(&first, &record.version, total) {
            return Err(Error::Changed);
        }
        // The very same file, whole: this server only sends from the start, so the next try does that.
        let whole = first.status() == StatusCode::OK
            && first.content_length() == Some(total)
            && version(&first) == record.version;
        if whole {
            self.record.lock().unwrap().resumable = false;
            self.show();
            let message = "The server can't resume this download, so it is starting over.".to_string();
            return Err(Error::Lost(message));
        }
        if content_range(&first) != Some((from, to - 1, total)) {
            let status = first.status();
            let message = format!("The server wouldn't continue: it answered {status}.");
            return Err(refused(status, message));
        }
        let url = first.url().clone();
        let mut writers = JoinSet::new();
        let live = Arc::default();
        self.write_part(&mut writers, &live, &temporary, i, from, to, first)
            .await?;
        let opening = Counted::new(&live);

        let mut others: Vec<_> = missing.collect();
        let spans = others.iter().map(|&(_, from, to)| (from, to));
        let open = |spans| open_parts(&self.client, url.clone(), record.version.clone(), spans, total);
        let opened = open(spans.collect::<Vec<_>>().into_iter()).await;
        if let Err(Refusal::Changed) = opened {
            return Err(Error::Changed);
        }
        if let Ok(parts) = opened {
            for ((i, ..), (from, to, response)) in others.drain(..).zip(parts_in_order(parts)) {
                self.write_part(&mut writers, &live, &temporary, i, from, to, response)
                    .await?;
            }
        }
        drop(opening);
        finish(writers).await?;
        // A server that limits connections gets the remaining parts one at a time.
        for (i, from, to) in others {
            let mut tries = 3;
            let (from, to, response) = loop {
                match open(vec![(from, to)].into_iter()).await {
                    Ok(mut parts) => {
                        if let Some(part) = parts.pop() {
                            break part;
                        }
                    }
                    Err(Refusal::Changed) => return Err(Error::Changed),
                    Err(_) => {}
                }
                tries -= 1;
                if tries == 0 {
                    let message = "The server wouldn't send the rest of the file.".to_string();
                    return Err(Error::Lost(message));
                }
                // It may not have noticed yet that the last connection closed.
                tokio::time::sleep(Duration::from_secs(1)).await;
            };
            let mut writer = JoinSet::new();
            self.write_part(&mut writer, &live, &temporary, i, from, to, response)
                .await?;
            finish(writer).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_part(
        &self,
        writers: &mut JoinSet<Result<(), Error>>,
        live: &Arc<AtomicUsize>,
        temporary: &Path,
        part: usize,
        from: u64,
        to: u64,
        response: Response,
    ) -> Result<(), Error> {
        let file = open_at(temporary, from).await?;
        let length = Some(to - from);
        writers.spawn(stream(
            self.client.clone(),
            response.url().clone(),
            Counted::new(live),
            live.clone(),
            receive(
                response,
                file,
                length,
                None,
                self.record.clone(),
                part,
                self.throttle.clone(),
            ),
            self.record.clone(),
            part,
            self.throttle.clone(),
        ));
        Ok(())
    }

    /// Tells the interface what this download is and how far it has got.
    fn show(&self) {
        let record = self.record.lock().unwrap().clone();
        let downloaded = record.downloaded();
        self.emit(Event::Started {
            id: self.id,
            resumable: record.name.is_some().then_some(record.resumable),
            error: record.error,
            added: record.added,
            total: record.total,
            name: record.name.unwrap_or_else(|| record.link.clone()),
            link: record.link,
            folder: record.folder,
        });
        if downloaded > 0 {
            self.progress(downloaded, 0);
        }
    }

    fn announce(&self) {
        self.show();
        let (paused, changed, expired, finished) = {
            let record = self.record.lock().unwrap();
            (
                record.paused,
                record.changed,
                record.expired,
                record.finished.clone(),
            )
        };
        if let Some((path, marked)) = finished {
            self.emit(Event::Finished {
                id: self.id,
                path,
                marked,
                earlier: true,
            });
        } else if changed {
            self.emit(Event::Changed { id: self.id });
        } else if expired {
            self.emit(Event::Expired { id: self.id });
        } else if paused {
            self.emit(Event::Paused { id: self.id });
        }
    }

    /// A place straight away, for a download the user started themself.
    fn by_hand(&self) -> Slot {
        let mut record = self.record.lock().unwrap();
        record.forced = true;
        record.held = false;
        self.queue.force(self.id)
    }

    /// Marks it as stopped along with the queue.
    fn hold(&self) {
        let mut record = self.record.lock().unwrap();
        record.forced = false;
        record.held = true;
        record.running = false;
    }

    /// Whether the queue's stop is what keeps it from running.
    fn held(&self) -> bool {
        self.record.lock().unwrap().held && self.queue.settings().stopped
    }

    fn emit_queued(&self) -> bool {
        let held = self.held();
        self.emit(Event::Queued { id: self.id, held });
        held
    }

    fn emit_retrying(&self) {
        let message = self.record.lock().unwrap().error.clone().unwrap_or_default();
        self.emit(Event::Retrying { id: self.id, message });
    }

    fn progress(&self, downloaded: u64, speed: u64) {
        let (total, streams) = {
            let record = self.record.lock().unwrap();
            let streams = record
                .parts
                .iter()
                .map(|part| part.progress(record.total))
                .collect();
            (record.total, streams)
        };
        self.emit(Event::Progress {
            id: self.id,
            downloaded,
            total,
            speed,
            streams,
        });
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// shortcut: a failed save isn't reported; while running it is tried again a second later.
    async fn save(&self) {
        let record = self.record.lock().unwrap().clone();
        let path = self.path.clone();
        let _ = tokio::task::spawn_blocking(move || record::save(&path, &record)).await;
    }

    /// Deletes the temporary file and the record. On failure both are left.
    fn discard(&self) -> std::io::Result<()> {
        self.delete_partial()?;
        let _ = std::fs::remove_file(&self.path);
        Ok(())
    }

    fn delete_partial(&self) -> std::io::Result<()> {
        let temporary = self.record.lock().unwrap().temporary.clone();
        if let Some(temporary) = temporary {
            match std::fs::remove_file(temporary) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    /// False when the file couldn't be deleted: the download stays, so it can be removed again.
    fn removed(&self) -> bool {
        let id = self.id;
        match self.discard() {
            Ok(()) => self.emit(Event::Removed { id }),
            Err(error) => {
                self.cant_delete(error);
                return false;
            }
        }
        true
    }

    fn cant_delete(&self, error: std::io::Error) {
        self.record.lock().unwrap().paused = true;
        self.emit(Event::Failed {
            id: self.id,
            message: format!("Couldn't delete the partial file: {error}."),
            resumable: true,
        });
    }
}

fn parts_in_order(mut parts: Vec<(u64, u64, Response)>) -> Vec<(u64, u64, Response)> {
    parts.sort_by_key(|&(from, ..)| from);
    parts
}

async fn open_at(temporary: &Path, from: u64) -> Result<File, String> {
    let mut file = OpenOptions::new()
        .write(true)
        .open(temporary)
        .await
        .map_err(save_error)?;
    file.seek(SeekFrom::Start(from)).await.map_err(save_error)?;
    Ok(file)
}

/// One stream. If its connection drops while others are still receiving, it fetches the rest of its own
/// part again without disturbing them. When none are, the whole download waits and retries instead.
#[allow(clippy::too_many_arguments)]
async fn stream(
    client: reqwest::Client,
    url: reqwest::Url,
    counted: Counted,
    live: Arc<AtomicUsize>,
    first: impl std::future::Future<Output = Result<(), Error>>,
    record: Shared,
    part: usize,
    throttle: Arc<Throttle>,
) -> Result<(), Error> {
    let mut outcome = first.await;
    drop(counted);
    let mut tries = 0;
    loop {
        let now = record.lock().unwrap().clone();
        // Without a way to tell versions apart, a new request could join two different files.
        if !matches!(outcome, Err(Error::Lost(_))) || !now.resumable || live.load(Ordering::SeqCst) == 0 {
            return outcome;
        }
        for _ in 0..backoff(tries).as_secs() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            // The others are done or down, so the whole download waits and says so.
            if live.load(Ordering::SeqCst) == 0 {
                return outcome;
            }
        }
        tries += 1;
        let (Some(temporary), Some(total), Some(&Part { start, end, done })) =
            (now.temporary, now.total, now.parts.get(part))
        else {
            return outcome;
        };
        let from = start + done;
        if from == end {
            return Ok(());
        }
        let range = format!("bytes={from}-{}", end - 1);
        let Ok(response) = get(&client, url.clone(), Some(range)).await else {
            continue;
        };
        if changed(&response, &now.version, total) {
            return Err(Error::Changed);
        }
        if content_range(&response) != Some((from, end - 1, total)) {
            continue;
        }
        let file = open_at(&temporary, from).await?;
        let _counted = Counted::new(&live);
        let throttle = throttle.clone();
        outcome = receive(
            response,
            file,
            Some(end - from),
            None,
            record.clone(),
            part,
            throttle,
        )
        .await;
        if record.lock().unwrap().parts[part].done > done {
            tries = 0;
        }
    }
}

/// Waits for every stream, stopping the others as soon as one gives up.
async fn finish(mut writers: JoinSet<Result<(), Error>>) -> Result<(), Error> {
    while let Some(done) = writers.join_next().await {
        done.map_err(|_| "The download stopped unexpectedly.".to_string())??;
    }
    Ok(())
}

/// Asks for the whole file. The size is given only if the server can send it in parts.
async fn request(client: &reqwest::Client, url: reqwest::Url) -> Result<(Response, Option<u64>), Error> {
    // Asking for "everything from 0" shows whether the server can send parts, without a second request.
    let mut response = get(client, url.clone(), Some("bytes=0-".to_string())).await?;
    let ranged = whole_range(&response);
    // Some servers can't answer that, or refuse it, or the file is empty. Ask plainly instead.
    if ranged.is_none() && response.status() != StatusCode::OK {
        response = get(client, url, None).await?;
        if response.status() != StatusCode::OK {
            let status = response.status();
            return Err(refused(status, format!("The server answered {status}.")));
        }
    }
    Ok((response, ranged))
}

async fn get(client: &reqwest::Client, url: reqwest::Url, range: Option<String>) -> Result<Response, Error> {
    // Ask for the file's own bytes, not a compressed form of them.
    let mut request = client.get(url).header(header::ACCEPT_ENCODING, "identity");
    if let Some(range) = range {
        request = request.header(header::RANGE, range);
    }
    request.send().await.map_err(|error| {
        if error.is_redirect() {
            return Error::Failed("The link redirects too many times.".to_string());
        }
        Error::Lost(if error.is_connect() {
            "Couldn't connect to the server.".to_string()
        } else if error.is_timeout() {
            "The server stopped responding.".to_string()
        } else {
            // Not the library's own text: it repeats the link, which can hold a private token.
            "The server closed the connection without answering.".to_string()
        })
    })
}

/// The first and last byte and the file size a 206 response says it carries.
fn content_range(response: &Response) -> Option<(u64, u64, u64)> {
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let value = response.headers().get(header::CONTENT_RANGE)?.to_str().ok()?;
    let (span, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let (first, last, total) = (first.parse().ok()?, last.parse().ok()?, total.parse().ok()?);
    let length = response.content_length();
    let fits = first <= last && last < total && length.is_none_or(|l| l == last - first + 1);
    fits.then_some((first, last, total))
}

/// The file size, when the response is a part that covers the whole file.
fn whole_range(response: &Response) -> Option<u64> {
    content_range(response)
        .filter(|&(first, last, total)| first == 0 && last == total - 1)
        .map(|(_, _, total)| total)
}

/// NTFS zero-fills everything before a far write unless the file is sparse, stalling streams on big files.
/// shortcut: FAT32 and exFAT have no sparse files and still pay that cost.
#[cfg(windows)]
fn make_sparse(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{Ioctl::FSCTL_SET_SPARSE, IO::DeviceIoControl};
    let mut returned = 0;
    // SAFETY: the handle stays open for the call, and this control code takes no buffers.
    unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
}

#[cfg(not(windows))]
fn make_sparse(_: &File) {}

/// Bytes a second since the oldest sample of the last two seconds.
fn speed(samples: &mut VecDeque<(Instant, u64)>, downloaded: u64) -> u64 {
    let now = Instant::now();
    samples.push_back((now, downloaded));
    while samples.len() > 2 && now - samples[1].0 >= Duration::from_secs(2) {
        samples.pop_front();
    }
    let (then, before) = samples[0];
    // Starting over can leave less than the older samples saw.
    (downloaded.saturating_sub(before) as f64 / (now - then).as_secs_f64().max(0.001)) as u64
}

/// What a server says about which version of a file it sent.
fn version(response: &Response) -> [Option<Vec<u8>>; 3] {
    [header::ETAG, header::LAST_MODIFIED, header::CONTENT_ENCODING].map(|name| {
        response
            .headers()
            .get(name)
            .map(|value| value.as_bytes().to_vec())
    })
}

/// Whether an answer to a request for part of the file shows that it is no longer the same file.
fn changed(response: &Response, expected: &[Option<Vec<u8>>; 3], total: u64) -> bool {
    let now = version(response);
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            content_range(response).is_some_and(|(_, _, size)| size != total || now != *expected)
        }
        StatusCode::RANGE_NOT_SATISFIABLE => true,
        // The whole file again, at another size or under a new tag or date.
        StatusCode::OK => {
            response.content_length().is_some_and(|size| size != total)
                || (now[..2].iter().any(Option::is_some) && now[..2] != expected[..2])
        }
        _ => false,
    }
}

/// Why the server didn't send the parts asked for.
enum Refusal {
    Changed,
    /// It sent the whole file again instead, so it can only send from the start.
    WholeFile,
    Other,
}

/// Asks for every span at once. An error unless the server sends each one exactly, with the same size,
/// date and tag as the first response (a server that sends no date or tag is compared on size alone).
/// shortcut: one refusal means one stream; keep the accepted ones when strict servers prove common.
async fn open_parts(
    client: &reqwest::Client,
    url: reqwest::Url,
    expected: [Option<Vec<u8>>; 3],
    spans: impl Iterator<Item = (u64, u64)>,
    total: u64,
) -> Result<Vec<(u64, u64, Response)>, Refusal> {
    let mut requests = JoinSet::new();
    for (start, end) in spans {
        let (client, url) = (client.clone(), url.clone());
        requests.spawn(async move {
            let range = format!("bytes={start}-{}", end - 1);
            let response = get(&client, url, Some(range)).await.ok()?;
            Some((start, end, response))
        });
    }
    let mut parts = Vec::new();
    // A server that queues extra connections instead of refusing them must not stall the download.
    let answers = async {
        while let Some(answer) = requests.join_next().await {
            let (start, end, response) = answer.ok().flatten().ok_or(Refusal::Other)?;
            if changed(&response, &expected, total) {
                return Err(Refusal::Changed);
            }
            if response.status() == StatusCode::OK {
                return Err(Refusal::WholeFile);
            }
            if content_range(&response) != Some((start, end - 1, total)) {
                return Err(Refusal::Other);
            }
            parts.push((start, end, response));
        }
        Ok(parts)
    };
    tokio::time::timeout(Duration::from_secs(10), answers)
        .await
        .unwrap_or(Err(Refusal::Other))
}

/// True when the body is a packed form of the file that we didn't ask for.
fn is_compressed(response: &Response, name: &str) -> bool {
    let encoding = response.headers().get(header::CONTENT_ENCODING);
    let packed = encoding.is_some_and(|e| !e.as_bytes().eq_ignore_ascii_case(b"identity"));
    // Many servers label .gz files this way, and there the bytes are the file itself.
    packed && !name.to_ascii_lowercase().ends_with("gz")
}

/// Writes `length` bytes of the response (all of it when unknown) where `file` stands, counting them into
/// part `part`. `rest` then says how many more to carry on with, for the first stream, whose response
/// runs to the end of the file.
async fn receive(
    mut response: Response,
    mut file: File,
    length: Option<u64>,
    mut rest: Option<oneshot::Receiver<u64>>,
    record: Shared,
    part: usize,
    throttle: Arc<Throttle>,
) -> Result<(), Error> {
    let lost = || Error::Lost(LOST.to_string());
    let mut left = length.unwrap_or(u64::MAX);
    let mut piece = Bytes::new();
    loop {
        if left == 0 {
            left = match rest.take() {
                Some(rest) => rest.await.unwrap_or(0),
                None => 0,
            };
            if left == 0 {
                break;
            }
        }
        if piece.is_empty() {
            match response.chunk().await.map_err(|_| lost())? {
                Some(next) => piece = next,
                None => break,
            }
        }
        let take = piece
            .len()
            .min(usize::try_from(left).unwrap_or(usize::MAX))
            .min(throttle.piece());
        throttle.take(take).await;
        file.write_all(&piece.split_to(take)).await.map_err(save_error)?;
        // Tokio writes in the background: only flushed bytes may be counted, or saved progress could
        // claim data that isn't in the file. It also surfaces the write's error.
        file.flush().await.map_err(save_error)?;
        left -= take as u64;
        record.lock().unwrap().parts[part].done += take as u64;
    }
    if length.is_some() && left > 0 {
        return Err(lost());
    }
    Ok(())
}

/// Marks the file the way browsers do, so that Windows gives its usual warnings before running it.
/// Fails on FAT32 and exFAT, which can't hold the mark.
#[cfg(windows)]
async fn mark_from_internet(path: &Path) -> std::io::Result<()> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let mut stream = File::create(stream).await?;
    stream.write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n").await?;
    stream.flush().await?;
    stream.sync_all().await
}

/// Marks the file the way browsers do, so that Gatekeeper asks before it is first opened.
#[cfg(target_os = "macos")]
async fn mark_from_internet(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let seconds = std::time::UNIX_EPOCH.elapsed().map_or(0, |since| since.as_secs());
    // Flags, time, who downloaded it, and an event id we have none of.
    let value = format!("0081;{seconds:x};zipdm;");
    // SAFETY: both strings are NUL-terminated and `value` outlives the call, which only reads them.
    let failed = unsafe {
        libc::setxattr(
            name.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if failed != 0 {
        return Err(std::io::Error::last_os_error());
    }
    File::open(path).await?.sync_all().await
}

/// No mark on other systems, and saying so beats claiming one.
#[cfg(not(any(windows, target_os = "macos")))]
async fn mark_from_internet(_path: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn move_to_trash(path: &Path, size: u64) -> Result<bool, String> {
    let failed = |error: &dyn std::fmt::Display| format!("Couldn't move the file to the trash: {error}.");
    let found = match std::fs::symlink_metadata(path) {
        Ok(found) => found,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failed(&error)),
    };
    // Something else may have taken the name since. shortcut: a different file of the same size passes;
    // compare the modified time too if that happens in practice.
    if !found.is_file() || found.len() != size {
        return Err(format!(
            "{} has changed since it was downloaded, so it was left where it is.",
            path.display()
        ));
    }
    let context = trash::TrashContext::new();
    // The default asks Finder, which needs the user's permission to control it.
    #[cfg(target_os = "macos")]
    let context = {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        let mut context = context;
        context.set_delete_method(DeleteMethod::NsFileManager);
        context
    };
    context.delete(path).map_err(|error| failed(&error))?;
    Ok(true)
}

fn save_error(error: std::io::Error) -> String {
    format!("Couldn't save the file: {error}.")
}

/// Creates `name`, or the next "name (n)" that nothing is using. `claim` hears each path before it is made.
fn create_new(folder: &Path, name: &str, claim: impl Fn(&Path)) -> std::io::Result<(std::fs::File, PathBuf)> {
    for candidate in name::candidates(name) {
        let path = folder.join(candidate);
        if std::fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        claim(&path);
        match std::fs::File::options().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// The name `temporary` has already been given, if `take_final_name` was cut off half way.
/// A link to it that someone else made to look at the data is not one.
fn final_name_of(temporary: &Path, folder: &Path, name: &str) -> Option<PathBuf> {
    let length = std::fs::metadata(temporary).ok()?.len();
    // shortcut: looks at the first 100 copies of a name; raise it if anyone has more.
    name::candidates(name)
        .take(100)
        .map(|candidate| folder.join(candidate))
        // The size is checked too: some file systems give different files the same identity.
        .find(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == length)
                && same_file::is_same_file(temporary, path).unwrap_or(false)
        })
}

/// Lets the tests kill zipdm at moments too narrow to hit by chance.
#[cfg_attr(not(debug_assertions), allow(unused_variables))]
fn kill_point(at: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("ZIPDM_KILL_AT").is_ok_and(|wanted| wanted == at) {
        std::process::abort();
    }
}

/// Renames without ever replacing a file. A hard link does that in one step: it fails if the name is taken.
async fn take_final_name(
    temporary: &Path,
    folder: &Path,
    name: &str,
    claim: impl Fn(&Path),
) -> std::io::Result<PathBuf> {
    if let Some(path) = final_name_of(temporary, folder, name) {
        let _ = tokio::fs::remove_file(temporary).await;
        return Ok(path);
    }
    for candidate in name::candidates(name) {
        let path = folder.join(candidate);
        // Stands in for FAT32 and exFAT in tests.
        let linked = if cfg!(debug_assertions) && std::env::var_os("ZIPDM_NO_HARD_LINKS").is_some() {
            Err(std::io::ErrorKind::Unsupported.into())
        } else {
            tokio::fs::hard_link(temporary, &path).await
        };
        match linked {
            Ok(()) => {
                kill_point("linked");
                let _ = tokio::fs::remove_file(temporary).await;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            // FAT32 and exFAT have no hard links, so claim the name and rename over it. A kill between
            // the two leaves an empty file, which the saved claim lets the next run remove.
            Err(_) if std::fs::symlink_metadata(&path).is_ok() => {}
            Err(_) => {
                claim(&path);
                match OpenOptions::new().write(true).create_new(true).open(&path).await {
                    Ok(placeholder) => {
                        drop(placeholder.into_std().await);
                        kill_point("placeholder");
                        if let Err(error) = tokio::fs::rename(temporary, &path).await {
                            let _ = tokio::fs::remove_file(&path).await;
                            return Err(error);
                        }
                        return Ok(path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}
