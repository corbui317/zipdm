//! All download logic. Knows nothing about the interface: commands go in, events come out.

mod checksum;
mod name;

pub use checksum::verify;

use bytes::Bytes;
use reqwest::{header, Response, StatusCode};

use std::collections::VecDeque;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    Started {
        id: u64,
        name: String,
        total: Option<u64>,
    },
    Progress {
        id: u64,
        downloaded: u64,
        total: Option<u64>,
        /// Bytes a second, over the last couple of seconds.
        speed: u64,
    },
    Finished {
        id: u64,
        path: PathBuf,
        /// False when the file couldn't be marked as from the internet, so the system won't warn.
        marked: bool,
    },
    Failed {
        id: u64,
        message: String,
    },
}

pub struct Engine {
    client: reqwest::Client,
    events: mpsc::UnboundedSender<Event>,
    next_id: AtomicU64,
    running: Arc<AtomicUsize>,
    streams: AtomicUsize,
}

impl Engine {
    pub fn new() -> (Engine, mpsc::UnboundedReceiver<Event>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let client = reqwest::Client::builder()
            .user_agent(concat!("zipdm/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .build()
            .expect("couldn't start the HTTP client");
        (
            Engine {
                client,
                events,
                next_id: AtomicU64::new(1),
                running: Arc::default(),
                streams: AtomicUsize::new(8),
            },
            receiver,
        )
    }

    /// How many downloads have neither finished nor failed.
    pub fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }

    /// How many connections each download added from now on uses, from 1 to 32.
    pub fn set_streams(&self, streams: usize) {
        self.streams.store(streams.clamp(1, 32), Ordering::Relaxed);
    }

    /// Starts downloading `link` into `folder`. Must be called inside a Tokio runtime.
    /// A refused link is returned as the error; anything later arrives as an [`Event`].
    pub fn add(&self, link: &str, folder: PathBuf) -> Result<u64, String> {
        let url = reqwest::Url::parse(link.trim())
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or("That isn't an HTTP or HTTPS link.")?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (client, events) = (self.client.clone(), self.events.clone());
        let running = self.running.clone();
        running.fetch_add(1, Ordering::SeqCst);
        let streams = self.streams.load(Ordering::Relaxed);
        tokio::spawn(async move {
            let last = match download(&client, url, &folder, streams, id, &events).await {
                Ok((path, marked)) => Event::Finished { id, path, marked },
                Err(message) => Event::Failed { id, message },
            };
            // Before the event, so whoever hears it already sees the lower count.
            running.fetch_sub(1, Ordering::SeqCst);
            let _ = events.send(last);
        });
        Ok(id)
    }
}

const LOST: &str = "The connection was lost before the file was complete.";

async fn download(
    client: &reqwest::Client,
    url: reqwest::Url,
    folder: &Path,
    streams: usize,
    id: u64,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<(PathBuf, bool), String> {
    // Asking for "everything from 0" shows whether the server can send parts, without a second request.
    let mut response = get(client, url.clone(), Some("bytes=0-".to_string())).await?;
    let ranged = whole_range(&response);
    // Some servers can't answer that, or refuse it, or the file is empty. Ask plainly instead.
    if ranged.is_none() && response.status() != StatusCode::OK {
        response = get(client, url, None).await?;
        if response.status() != StatusCode::OK {
            return Err(format!("The server answered {}.", response.status()));
        }
    }

    let name = name::from_response(&response);
    if is_compressed(&response, &name) {
        return Err("The server sent a compressed copy instead of the file.".to_string());
    }
    let total = ranged.or(response.content_length());
    let (file, temporary) = create_new(folder, &format!("{name}.zipdm-part"))
        .await
        .map_err(save_error)?;
    let _ = events.send(Event::Started {
        id,
        name: name.clone(),
        total,
    });

    let streams = ranged.map_or(1, |size| size.min(streams as u64).max(1));
    let report = |downloaded, speed| {
        let _ = events.send(Event::Progress {
            id,
            downloaded,
            total,
            speed,
        });
    };
    let fetched = fetch(client, response, total, streams, file, &temporary, report).await;
    if let Err(message) = fetched {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(message);
    }
    // The data is complete from here on, so a failure keeps it.
    // Marked before it gets its real name, so it never appears under that name unmarked.
    let marked = mark_from_internet(&temporary).await.is_ok();
    let path = take_final_name(&temporary, folder, &name)
        .await
        .map_err(|error| {
            format!(
                "Downloaded, but couldn't rename it: {error}. The file is at {}.",
                temporary.display()
            )
        })?;
    Ok((path, marked))
}

async fn get(client: &reqwest::Client, url: reqwest::Url, range: Option<String>) -> Result<Response, String> {
    // Ask for the file's own bytes, not a compressed form of them.
    let mut request = client.get(url).header(header::ACCEPT_ENCODING, "identity");
    if let Some(range) = range {
        request = request.header(header::RANGE, range);
    }
    request.send().await.map_err(|error| {
        if error.is_connect() {
            "Couldn't connect to the server.".to_string()
        } else if error.is_timeout() {
            "The server stopped responding.".to_string()
        } else if error.is_redirect() {
            "The link redirects too many times.".to_string()
        } else {
            // Not the library's own text: it repeats the link, which can hold a private token.
            "The server closed the connection without answering.".to_string()
        }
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

/// Writes the file, in `streams` parts when the server sends every one of them, and reports progress.
/// shortcut: a stream that drops fails the whole download; the retry ticket should refetch just its part.
async fn fetch(
    client: &reqwest::Client,
    first: Response,
    total: Option<u64>,
    streams: u64,
    file: File,
    temporary: &Path,
    report: impl Fn(u64, u64),
) -> Result<(), String> {
    let downloaded = Arc::new(AtomicU64::new(0));
    let mut writers = JoinSet::new();
    // How much more the first stream writes once it reaches the second part: nothing, or all the rest.
    let (decide, rest) = oneshot::channel();
    let mut decide = Some(decide);
    let size = total.unwrap_or(0);
    let start = |i: u64| size / streams * i + i.min(size % streams);
    let first_length = if streams > 1 { Some(start(1)) } else { total };
    if streams > 1 {
        make_sparse(&file);
    }
    let spans = (1..streams).map(|i| (start(i), start(i + 1)));
    let opening = open_parts(client, first.url().clone(), version(&first), spans, size);
    tokio::pin!(opening);
    let rest = (streams > 1).then_some(rest);
    writers.spawn(receive(first, file, first_length, rest, downloaded.clone()));

    // Bytes on hand at recent moments; the oldest is what speed is measured from.
    let mut samples = VecDeque::from([(Instant::now(), 0)]);
    let period = Duration::from_millis(200);
    let mut tick = tokio::time::interval_at(Instant::now() + period, period);
    let mut finished = Vec::new();
    loop {
        tokio::select! {
            parts = &mut opening, if streams > 1 && decide.is_some() => {
                let more = match parts {
                    Some(parts) => {
                        for (from, to, response) in parts {
                            let mut file = OpenOptions::new()
                                .write(true)
                                .open(temporary)
                                .await
                                .map_err(save_error)?;
                            file.seek(SeekFrom::Start(from)).await.map_err(save_error)?;
                            let length = Some(to - from);
                            writers.spawn(receive(response, file, length, None, downloaded.clone()));
                        }
                        0
                    }
                    None => size - start(1),
                };
                if let Some(decide) = decide.take() {
                    let _ = decide.send(more);
                }
            }
            done = writers.join_next() => match done {
                None => break,
                Some(Ok(Ok(file))) => finished.push(file),
                Some(failed) => {
                    writers.shutdown().await;
                    return match failed {
                        Ok(Err(message)) => Err(message),
                        _ => Err("The download stopped unexpectedly.".to_string()),
                    };
                }
            },
            _ = tick.tick() => {
                let now = downloaded.load(Ordering::Relaxed);
                if now > 0 {
                    report(now, speed(&mut samples, now));
                }
            }
        }
    }
    let now = downloaded.load(Ordering::Relaxed);
    report(now, speed(&mut samples, now));
    // On disk before the file gets its real name, so a power cut can't leave a short "finished" file.
    match finished.first() {
        Some(file) => file.sync_all().await.map_err(save_error),
        None => Ok(()),
    }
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
    ((downloaded - before) as f64 / (now - then).as_secs_f64().max(0.001)) as u64
}

/// What a server says about which version of a file it sent.
fn version(response: &Response) -> [Option<header::HeaderValue>; 3] {
    [header::ETAG, header::LAST_MODIFIED, header::CONTENT_ENCODING]
        .map(|name| response.headers().get(name).cloned())
}

/// Asks for every span at once. `None` unless the server sends each one exactly, with the same size,
/// date and tag as the first response (a server that sends no date or tag is compared on size alone).
/// shortcut: one refusal means one stream; keep the accepted ones when strict servers prove common.
async fn open_parts(
    client: &reqwest::Client,
    url: reqwest::Url,
    expected: [Option<header::HeaderValue>; 3],
    spans: impl Iterator<Item = (u64, u64)>,
    total: u64,
) -> Option<Vec<(u64, u64, Response)>> {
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
            let (start, end, response) = answer.ok()??;
            let same =
                content_range(&response) == Some((start, end - 1, total)) && version(&response) == expected;
            parts.push(same.then_some((start, end, response))?);
        }
        Some(parts)
    };
    tokio::time::timeout(Duration::from_secs(10), answers)
        .await
        .ok()?
}

/// True when the body is a packed form of the file that we didn't ask for.
fn is_compressed(response: &Response, name: &str) -> bool {
    let encoding = response.headers().get(header::CONTENT_ENCODING);
    let packed = encoding.is_some_and(|e| !e.as_bytes().eq_ignore_ascii_case(b"identity"));
    // Many servers label .gz files this way, and there the bytes are the file itself.
    packed && !name.to_ascii_lowercase().ends_with("gz")
}

/// Writes `length` bytes of the response (all of it when unknown) where `file` stands. `rest` then says
/// how many more to carry on with, for the first stream, whose response runs to the end of the file.
async fn receive(
    mut response: Response,
    mut file: File,
    length: Option<u64>,
    mut rest: Option<oneshot::Receiver<u64>>,
    downloaded: Arc<AtomicU64>,
) -> Result<File, String> {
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
            match response.chunk().await.map_err(|_| LOST)? {
                Some(next) => piece = next,
                None => break,
            }
        }
        let take = piece.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        file.write_all(&piece.split_to(take)).await.map_err(save_error)?;
        left -= take as u64;
        downloaded.fetch_add(take as u64, Ordering::Relaxed);
    }
    if length.is_some() && left > 0 {
        return Err(LOST.to_string());
    }
    // Tokio writes in the background, and `sync_all` alone would swallow the last write's error.
    file.flush().await.map_err(save_error)?;
    Ok(file)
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

fn save_error(error: std::io::Error) -> String {
    format!("Couldn't save the file: {error}.")
}

/// Creates `name`, or the next "name (n)" that nothing is using.
async fn create_new(folder: &Path, name: &str) -> std::io::Result<(File, PathBuf)> {
    for candidate in name::candidates(name) {
        let path = folder.join(candidate);
        match OpenOptions::new().write(true).create_new(true).open(&path).await {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Renames without ever replacing a file. A hard link does that in one step: it fails if the name is taken.
async fn take_final_name(temporary: &Path, folder: &Path, name: &str) -> std::io::Result<PathBuf> {
    for candidate in name::candidates(name) {
        let path = folder.join(candidate);
        match tokio::fs::hard_link(temporary, &path).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(temporary).await;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            // shortcut: FAT32 and exFAT have no hard links, so claim the name and rename over it. A crash
            // between the two leaves an empty file; a no-replace rename would need Windows-only code.
            Err(_) => match OpenOptions::new().write(true).create_new(true).open(&path).await {
                Ok(placeholder) => {
                    drop(placeholder.into_std().await);
                    if let Err(error) = tokio::fs::rename(temporary, &path).await {
                        let _ = tokio::fs::remove_file(&path).await;
                        return Err(error);
                    }
                    return Ok(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            },
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}
