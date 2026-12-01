//! A one-file HTTP server for the image allowlist.
//!
//! `bentod fetch-images` downloads over HTTP (SPEC 7.1), so the end-to-end
//! run needs something to download from. It serves one body per path and
//! records every path asked for, so a test can say which machine-wide
//! sources were fetched. It keeps the test off the network.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A running image server. Dropping it stops the listener.
pub struct ImageServer {
    url: String,
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ImageServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ImageServer {
    /// Binds a loopback port and serves `body` at `/image.qcow2`.
    pub async fn start(body: Vec<u8>) -> std::io::Result<Self> {
        Self::start_paths(vec![("/image.qcow2".to_owned(), body)]).await
    }

    /// Binds a loopback port and serves each body at its path.
    pub async fn start_paths(bodies: Vec<(String, Vec<u8>)>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let url = format!("{base}/image.qcow2");
        let bodies: Arc<HashMap<String, Vec<u8>>> = Arc::new(bodies.into_iter().collect());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn({
            let requests = requests.clone();
            async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(serve(stream, bodies.clone(), requests.clone()));
                }
            }
        });
        Ok(Self {
            url,
            base,
            requests,
            task,
        })
    }

    /// The URL to put in the `[[images]]` allowlist entry.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The URL of one served path.
    pub fn url_of(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Every path asked for so far, in order.
    pub fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

async fn serve(
    mut stream: TcpStream,
    bodies: Arc<HashMap<String, Vec<u8>>>,
    requests: Arc<Mutex<Vec<String>>>,
) {
    // Read to the end of the request head. The requests are GETs with no
    // body, so nothing follows it.
    let mut request = Vec::new();
    let mut byte = [0_u8; 1];
    while !request.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(1) => request.push(byte[0]),
            _ => return,
        }
        if request.len() > 8192 {
            return;
        }
    }
    let head = String::from_utf8_lossy(&request);
    let path = head
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(path.clone());
    let Some(body) = bodies.get(&path) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}
