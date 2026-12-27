//! All download logic. Knows nothing about the interface: commands go in, events come out.

mod checksum;
mod name;

pub use checksum::verify;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::fs::{File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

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
    },
    Finished {
        id: u64,
        path: PathBuf,
        /// False when the file couldn't be marked as from the internet, so Windows won't warn.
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
            },
            receiver,
        )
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
        tokio::spawn(async move {
            let last = match download(&client, url, &folder, id, &events).await {
                Ok((path, marked)) => Event::Finished { id, path, marked },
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
    id: u64,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<(PathBuf, bool), String> {
    // Ask for the file's own bytes, not a compressed form of them.
    let request = client
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    let response = request.send().await.map_err(|error| {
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
    })?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("The server answered {}.", response.status()));
    }

    let name = name::from_response(&response);
    if is_compressed(&response, &name) {
        return Err("The server sent a compressed copy instead of the file.".to_string());
    }
    let total = response.content_length();
    let (file, temporary) = create_new(folder, &format!("{name}.zipdm-part"))
        .await
        .map_err(save_error)?;
    let _ = events.send(Event::Started {
        id,
        name: name.clone(),
        total,
    });

    if let Err(message) = receive(response, file, id, total, events).await {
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

/// True when the body is a packed form of the file that we didn't ask for.
fn is_compressed(response: &reqwest::Response, name: &str) -> bool {
    let encoding = response.headers().get(reqwest::header::CONTENT_ENCODING);
    let packed = encoding.is_some_and(|e| !e.as_bytes().eq_ignore_ascii_case(b"identity"));
    // Many servers label .gz files this way, and there the bytes are the file itself.
    packed && !name.to_ascii_lowercase().ends_with("gz")
}

async fn receive(
    mut response: reqwest::Response,
    mut file: File,
    id: u64,
    total: Option<u64>,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<(), String> {
    let mut downloaded = 0;
    let progress = |downloaded| {
        let _ = events.send(Event::Progress {
            id,
            downloaded,
            total,
        });
    };
    let mut reported: Option<Instant> = None;
    while let Some(piece) = response.chunk().await.map_err(|_| LOST)? {
        file.write_all(&piece).await.map_err(save_error)?;
        downloaded += piece.len() as u64;
        // The first piece reports at once, later ones at most ten times a second.
        if reported.is_none_or(|at| at.elapsed() >= Duration::from_millis(100)) {
            reported = Some(Instant::now());
            progress(downloaded);
        }
    }
    if total.is_some_and(|total| total != downloaded) {
        return Err(LOST.to_string());
    }
    progress(downloaded);
    // Tokio writes in the background, and `sync_all` alone would swallow the last write's error.
    file.flush().await.map_err(save_error)?;
    // On disk before the file gets its real name, so a power cut can't leave a short "finished" file.
    file.sync_all().await.map_err(save_error)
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

#[cfg(not(windows))]
async fn mark_from_internet(_path: &Path) -> std::io::Result<()> {
    Ok(())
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
