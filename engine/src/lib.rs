//! All download logic. Knows nothing about the interface: commands go in, events come out.

mod name;

use reqwest::{header, Response, StatusCode};

use std::collections::VecDeque;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;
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
                streams: AtomicUsize::new(8),
            },
            receiver,
        )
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
        let streams = self.streams.load(Ordering::Relaxed);
        tokio::spawn(async move {
            let last = match download(&client, url, &folder, streams, id, &events).await {
                Ok(path) => Event::Finished { id, path },
                Err(message) => Event::Failed { id, message },
            };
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
) -> Result<PathBuf, String> {
    // Asking for "everything from 0" shows whether the server can send parts, without a second request.
    let mut response = get(client, url.clone(), Some("bytes=0-".to_string())).await?;
    let ranged = whole_range(&response);
    // Some servers can't answer that, for an empty file among other things. Ask plainly instead.
    let unusable = [StatusCode::PARTIAL_CONTENT, StatusCode::RANGE_NOT_SATISFIABLE];
    if ranged.is_none() && unusable.contains(&response.status()) {
        response = get(client, url, None).await?;
    }
    if ranged.is_none() && response.status() != StatusCode::OK {
        return Err(format!("The server answered {}.", response.status()));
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

    let fetched = fetch(client, response, ranged, streams, file, &temporary, id, events).await;
    if let Err(message) = fetched {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(message);
    }
    // The data is complete from here on, so a failure keeps it.
    take_final_name(&temporary, folder, &name).await.map_err(|error| {
        format!(
            "Downloaded, but couldn't rename it: {error}. The file is at {}.",
            temporary.display()
        )
    })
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

/// Writes the file, in several streams when the server allows it, and reports progress.
#[allow(clippy::too_many_arguments)]
async fn fetch(
    client: &reqwest::Client,
    first: Response,
    ranged: Option<u64>,
    streams: usize,
    file: File,
    temporary: &Path,
    id: u64,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<(), String> {
    let total = ranged.or(first.content_length());
    let mut first_length = total;
    let mut others = Vec::new();
    if let Some(total) = ranged {
        let count = (streams as u64).min(total);
        if count > 1 {
            let start = |i: u64| total / count * i + i.min(total % count);
            let spans = (1..count).map(|i| (start(i), start(i + 1)));
            if let Some(parts) = open_parts(client, &first, spans, total).await {
                first_length = Some(start(1));
                others = parts;
            }
        }
        // The full size up front, so a full disk is noticed now and every stream has its place.
        if !others.is_empty() {
            file.set_len(total).await.map_err(save_error)?;
        }
    }

    let downloaded = Arc::new(AtomicU64::new(0));
    let mut writers = JoinSet::new();
    for (start, end, response) in others {
        let mut file = OpenOptions::new()
            .write(true)
            .open(temporary)
            .await
            .map_err(save_error)?;
        file.seek(SeekFrom::Start(start)).await.map_err(save_error)?;
        writers.spawn(receive(response, file, Some(end - start), downloaded.clone()));
    }
    writers.spawn(receive(first, file, first_length, downloaded.clone()));

    let progress = |speed| {
        let _ = events.send(Event::Progress {
            id,
            downloaded: downloaded.load(Ordering::Relaxed),
            total,
            speed,
        });
    };
    // Bytes on hand at recent moments; the oldest is what speed is measured from.
    let mut samples = VecDeque::from([(Instant::now(), 0)]);
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut finished = Vec::new();
    loop {
        tokio::select! {
            done = writers.join_next() => match done {
                None => break,
                Some(Ok(Ok(file))) => finished.push(file),
                Some(failed) => {
                    writers.shutdown().await;
                    return Err(failed.unwrap_or_else(|_| Err(LOST.to_string())).err().unwrap_or_default());
                }
            },
            _ = tick.tick() => {
                let now = downloaded.load(Ordering::Relaxed);
                if now > 0 {
                    progress(speed(&mut samples, now));
                }
            }
        }
    }
    progress(speed(&mut samples, downloaded.load(Ordering::Relaxed)));
    // On disk before the file gets its real name, so a power cut can't leave a short "finished" file.
    match finished.first() {
        Some(file) => file.sync_all().await.map_err(save_error),
        None => Ok(()),
    }
}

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

/// Asks for every span at once. `None` unless the server sends each one exactly, from the same file.
/// shortcut: one refusal means one stream; keep the accepted ones when strict servers prove common.
async fn open_parts(
    client: &reqwest::Client,
    first: &Response,
    spans: impl Iterator<Item = (u64, u64)>,
    total: u64,
) -> Option<Vec<(u64, u64, Response)>> {
    let mut requests = JoinSet::new();
    for (start, end) in spans {
        let (client, url) = (client.clone(), first.url().clone());
        requests.spawn(async move {
            let range = format!("bytes={start}-{}", end - 1);
            let response = get(&client, url, Some(range)).await.ok()?;
            Some((start, end, response))
        });
    }
    let version = |r: &Response| {
        [header::ETAG, header::LAST_MODIFIED, header::CONTENT_ENCODING]
            .map(|name| r.headers().get(name).cloned())
    };
    let mut parts = Vec::new();
    // A server that queues extra connections instead of refusing them must not stall the download.
    let answers = async {
        while let Some(answer) = requests.join_next().await {
            let (start, end, response) = answer.ok()??;
            let same = content_range(&response) == Some((start, end - 1, total))
                && version(&response) == version(first);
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

/// Writes `length` bytes of the response (all of it when unknown) where `file` stands.
async fn receive(
    mut response: Response,
    mut file: File,
    length: Option<u64>,
    downloaded: Arc<AtomicU64>,
) -> Result<File, String> {
    let mut left = length.unwrap_or(u64::MAX);
    while left > 0 {
        let Some(piece) = response.chunk().await.map_err(|_| LOST)? else {
            break;
        };
        // The first stream's response runs to the end of the file; it stops where the next one starts.
        let take = piece.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        file.write_all(&piece[..take]).await.map_err(save_error)?;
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
