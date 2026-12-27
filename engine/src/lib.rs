//! All download logic. Knows nothing about the interface: commands go in, events come out.

mod name;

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
            .expect("the HTTP client needs no outside input to start");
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
    id: u64,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<PathBuf, String> {
    // Ask for the file's own bytes, not a compressed form of them.
    let request = client
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    let response = request.send().await.map_err(|error| {
        if error.is_connect() {
            "Couldn't connect to the server.".to_string()
        } else if error.is_timeout() {
            "The server stopped responding.".to_string()
        } else {
            format!("The download couldn't start: {error}")
        }
    })?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("The server answered {}.", response.status()));
    }

    let name = name::from_response(&response);
    let total = response.content_length();
    let (file, temporary) = create_new(folder, &format!("{name}.zipdm-part"))
        .await
        .map_err(save_error)?;
    let _ = events.send(Event::Started {
        id,
        name: name.clone(),
        total,
    });

    let saved = async {
        receive(response, file, id, total, events).await?;
        take_final_name(&temporary, folder, &name)
            .await
            .map_err(save_error)
    }
    .await;
    if saved.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    saved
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
    let mut reported = Instant::now();
    while let Some(piece) = response.chunk().await.map_err(|_| LOST)? {
        file.write_all(&piece).await.map_err(save_error)?;
        downloaded += piece.len() as u64;
        if reported.elapsed() >= Duration::from_millis(100) {
            reported = Instant::now();
            progress(downloaded);
        }
    }
    if total.is_some_and(|total| total != downloaded) {
        return Err(LOST.to_string());
    }
    progress(downloaded);
    // On disk before the file gets its real name, so a power cut can't leave a short "finished" file.
    file.sync_all().await.map_err(save_error)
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

/// Claims a free name first, so the rename can only replace our own empty placeholder.
async fn take_final_name(temporary: &Path, folder: &Path, name: &str) -> std::io::Result<PathBuf> {
    let (placeholder, path) = create_new(folder, name).await?;
    drop(placeholder.into_std().await);
    if let Err(error) = tokio::fs::rename(temporary, &path).await {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(error);
    }
    Ok(path)
}
