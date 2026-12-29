//! A local HTTP server that can be told to misbehave.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

#[derive(Clone)]
pub struct Reply {
    status: &'static str,
    headers: Vec<String>,
    body: Vec<u8>,
    framing: Framing,
    /// Drop the connection after this many body bytes.
    cut_after: Option<usize>,
    /// Drop the connection after this many body bytes, the first time only that a later part is asked for.
    cut_once: Option<(Arc<AtomicBool>, usize)>,
    /// Stop halfway through the body until this is notified.
    hold: Option<Arc<Notify>>,
    /// Close the connection without answering at all.
    hang_up: bool,
    /// Send the answer to the first request at full speed, whatever `pace` says.
    fast_first: bool,
    /// How a request for part of the file is treated. `None` ignores it and sends the whole file.
    parts: Option<Parts>,
    /// Send the body in pieces of this size, pausing this long after each. `None` sends two halves.
    pace: Option<(usize, Duration)>,
}

/// What a server that serves parts does with requests that don't start at the beginning.
#[derive(Clone, Copy, PartialEq)]
pub enum Parts {
    Honest,
    /// Honest, but sends no tag or date.
    Untagged,
    /// Sends the whole file with a 200.
    Ignored,
    /// Refuses them, like a server that limits connections.
    Refused,
    /// Answers 206 with a range other than the one asked for.
    WrongRange,
    /// Answers 206 with the right range of a newer version of the file.
    Changed,
    /// Honest for the first half of the file, then `Changed`.
    ChangedLater,
    /// Never answers them.
    Queued,
    /// Answers 400 to any request with a range, the first one included.
    Rejected,
}

#[derive(Clone, PartialEq)]
enum Framing {
    ContentLength,
    Chunked,
}

impl Reply {
    pub fn ok(body: Vec<u8>) -> Reply {
        Reply::status("200 OK", body)
    }

    pub fn status(status: &'static str, body: Vec<u8>) -> Reply {
        Reply {
            status,
            headers: Vec::new(),
            body,
            framing: Framing::ContentLength,
            cut_after: None,
            cut_once: None,
            hold: None,
            hang_up: false,
            fast_first: false,
            parts: None,
            pace: None,
        }
    }

    pub fn fast_first(mut self) -> Reply {
        self.fast_first = true;
        self
    }

    /// Sends 100 KB a second.
    pub fn slowly(mut self) -> Reply {
        self.pace = Some((2_000, Duration::from_millis(20)));
        self
    }

    /// Sends 40 KB a second.
    pub fn very_slowly(mut self) -> Reply {
        self.pace = Some((2_000, Duration::from_millis(50)));
        self
    }

    pub fn parts(mut self, parts: Parts) -> Reply {
        self.parts = Some(parts);
        self
    }

    pub fn hang_up() -> Reply {
        Reply {
            hang_up: true,
            ..Reply::ok(Vec::new())
        }
    }

    pub fn header(mut self, header: &str) -> Reply {
        self.headers.push(header.to_string());
        self
    }

    pub fn unknown_size(mut self) -> Reply {
        self.framing = Framing::Chunked;
        self
    }

    pub fn cut_after(mut self, bytes: usize) -> Reply {
        self.cut_after = Some(bytes);
        self
    }

    pub fn cut_later_part_once(mut self, bytes: usize) -> Reply {
        self.cut_once = Some((Arc::default(), bytes));
        self
    }

    pub fn hold_halfway(mut self, release: Arc<Notify>) -> Reply {
        self.hold = Some(release);
        self
    }
}

pub struct Server {
    address: String,
    ranges: Ranges,
    traffic: Arc<Traffic>,
    routes: Routes,
}

type Routes = Arc<Mutex<HashMap<String, Reply>>>;

#[derive(Default)]
struct Traffic {
    /// Body bytes sent.
    sent: AtomicUsize,
    one_at_a_time: AtomicBool,
    down: AtomicBool,
    open: AtomicUsize,
}

/// The `Range` header of every request, empty when there was none.
type Ranges = Arc<Mutex<Vec<String>>>;

impl Server {
    pub async fn start(routes: Vec<(&str, Reply)>) -> Server {
        let routes: HashMap<String, Reply> = routes.into_iter().map(|(p, r)| (p.to_string(), r)).collect();
        let routes = Arc::new(Mutex::new(routes));
        let served = routes.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let ranges = Ranges::default();
        let seen = ranges.clone();
        let traffic = Arc::<Traffic>::default();
        let counted = traffic.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, served.clone(), seen.clone(), counted.clone()));
            }
        });
        Server {
            address,
            ranges,
            traffic,
            routes,
        }
    }

    /// From now on, answer `path` with `reply`.
    pub fn replace(&self, path: &str, reply: Reply) {
        self.routes.lock().unwrap().insert(path.to_string(), reply);
    }

    pub fn sent(&self) -> usize {
        self.traffic.sent.load(Ordering::SeqCst)
    }

    /// The network returns after `go_down`.
    pub fn come_back(&self) {
        self.traffic.down.store(false, Ordering::SeqCst);
    }

    /// From now on, cut every answer under way and hang up on every request.
    pub fn go_down(&self) {
        self.traffic.down.store(true, Ordering::SeqCst);
    }

    /// From now on, refuse a request that arrives while another is being answered.
    pub fn limit_to_one_connection(&self) {
        self.traffic.one_at_a_time.store(true, Ordering::SeqCst);
    }

    pub fn ranges(&self) -> Vec<String> {
        self.ranges.lock().unwrap().clone()
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.address)
    }
}

async fn serve(mut socket: TcpStream, routes: Routes, ranges: Ranges, traffic: Arc<Traffic>) {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&buffer[..n]),
        }
    }
    let request = String::from_utf8_lossy(&request);
    let path = request.split_whitespace().nth(1).unwrap_or("");
    let range = request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("range"))
        .map(|(_, value)| value.trim().to_string())
        .unwrap_or_default();
    ranges.lock().unwrap().push(range.clone());
    let found = routes.lock().unwrap().get(path).cloned();
    let mut reply = found.unwrap_or_else(|| Reply::status("404 Not Found", Vec::new()));
    if let Some(parts) = reply.parts {
        reply = part(reply, parts, &range);
    }
    if reply.parts == Some(Parts::Queued) && !(range.is_empty() || range.starts_with("bytes=0-")) {
        std::future::pending::<()>().await;
    }
    if traffic.open.fetch_add(1, Ordering::SeqCst) > 0 && traffic.one_at_a_time.load(Ordering::SeqCst) {
        reply = Reply::status("503 Service Unavailable", Vec::new());
    }
    if reply.fast_first && range == "bytes=0-" {
        reply.pace = None;
    }
    if let Some((done, bytes)) = &reply.cut_once {
        if !(range.is_empty() || range.starts_with("bytes=0-")) && !done.swap(true, Ordering::SeqCst) {
            reply.cut_after = Some(*bytes);
        }
    }
    if !reply.hang_up && !traffic.down.load(Ordering::SeqCst) {
        let _ = send(&mut socket, reply, &traffic).await;
    }
    traffic.open.fetch_sub(1, Ordering::SeqCst);
}

/// Turns a whole-file reply into the answer to `range`.
fn part(mut reply: Reply, parts: Parts, range: &str) -> Reply {
    reply.parts = Some(parts);
    let Some((from, to)) = range.strip_prefix("bytes=").and_then(|r| r.split_once('-')) else {
        return reply;
    };
    if parts == Parts::Rejected {
        return Reply::status("400 Bad Request", Vec::new());
    }
    let total = reply.body.len();
    let from: usize = from.parse().unwrap();
    let to: usize = to.parse().unwrap_or(total.saturating_sub(1));
    let mut version = 1;
    if from > 0 {
        match parts {
            Parts::Ignored => return reply.header("ETag: \"1\""),
            Parts::Refused => return Reply::status("503 Service Unavailable", Vec::new()),
            // Past the middle only, so the second of two streams still starts there.
            Parts::ChangedLater if from <= total / 2 => {}
            Parts::Changed | Parts::ChangedLater => {
                version = 2;
                reply.body.iter_mut().for_each(|b| *b = !*b);
            }
            Parts::Honest | Parts::Untagged | Parts::WrongRange | Parts::Queued | Parts::Rejected => {}
        }
    }
    if from >= total {
        return Reply::status("416 Range Not Satisfiable", Vec::new());
    }
    let shift = usize::from(from > 0 && parts == Parts::WrongRange);
    reply.body = reply.body[from - shift..=to - shift].to_vec();
    reply.status = "206 Partial Content";
    let tag = match parts {
        Parts::Untagged => String::new(),
        _ => format!("\r\nETag: \"{version}\""),
    };
    reply.header(&format!(
        "Content-Range: bytes {}-{}/{total}{tag}",
        from - shift,
        to - shift
    ))
}

async fn send(socket: &mut TcpStream, reply: Reply, traffic: &Traffic) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {}\r\nConnection: close\r\n", reply.status);
    for header in &reply.headers {
        head += &format!("{header}\r\n");
    }
    head += &match reply.framing {
        Framing::ContentLength => format!("Content-Length: {}\r\n\r\n", reply.body.len()),
        Framing::Chunked => "Transfer-Encoding: chunked\r\n\r\n".to_string(),
    };
    socket.write_all(head.as_bytes()).await?;

    let sent = reply.cut_after.unwrap_or(reply.body.len()).min(reply.body.len());
    let mut offset = 0;
    let (size, pause) = reply
        .pace
        .unwrap_or(((reply.body.len() / 2).max(1), Duration::from_millis(1)));
    for piece in reply.body[..sent].chunks(size) {
        if traffic.down.load(Ordering::SeqCst) {
            return socket.shutdown().await;
        }
        if offset > 0 && reply.pace.is_none() {
            if let Some(release) = &reply.hold {
                release.notified().await;
            }
        }
        if reply.framing == Framing::Chunked {
            socket
                .write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                .await?;
            socket.write_all(piece).await?;
            socket.write_all(b"\r\n").await?;
        } else {
            socket.write_all(piece).await?;
        }
        socket.flush().await?;
        offset += piece.len();
        traffic.sent.fetch_add(piece.len(), Ordering::SeqCst);
        tokio::time::sleep(pause).await;
    }
    if reply.framing == Framing::Chunked && reply.cut_after.is_none() {
        socket.write_all(b"0\r\n\r\n").await?;
    }
    socket.shutdown().await
}
