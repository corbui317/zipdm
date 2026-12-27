//! A local HTTP server that can be told to misbehave.

use std::collections::HashMap;
use std::sync::Arc;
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
    /// Stop halfway through the body until this is notified.
    hold: Option<Arc<Notify>>,
    /// Close the connection without answering at all.
    hang_up: bool,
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
            hold: None,
            hang_up: false,
        }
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

    pub fn hold_halfway(mut self, release: Arc<Notify>) -> Reply {
        self.hold = Some(release);
        self
    }
}

pub struct Server {
    address: String,
}

impl Server {
    pub async fn start(routes: Vec<(&str, Reply)>) -> Server {
        let routes: HashMap<String, Reply> = routes.into_iter().map(|(p, r)| (p.to_string(), r)).collect();
        let routes = Arc::new(routes);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, routes.clone()));
            }
        });
        Server { address }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.address)
    }
}

async fn serve(mut socket: TcpStream, routes: Arc<HashMap<String, Reply>>) {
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
    let reply = routes
        .get(path)
        .cloned()
        .unwrap_or_else(|| Reply::status("404 Not Found", Vec::new()));
    if !reply.hang_up {
        let _ = send(&mut socket, reply).await;
    }
}

async fn send(socket: &mut TcpStream, reply: Reply) -> std::io::Result<()> {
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
    for piece in reply.body[..sent].chunks((reply.body.len() / 2).max(1)) {
        if offset > 0 {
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
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    if reply.framing == Framing::Chunked && reply.cut_after.is_none() {
        socket.write_all(b"0\r\n\r\n").await?;
    }
    socket.shutdown().await
}
