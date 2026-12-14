//! A client for the core socket, shared by `ltc`, the TUI and the desktop shell.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::{read_frame, write_frame, Frame, RpcError};

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Frame>>>>;

/// One connection. Calls may run concurrently; `subscribe` turns the
/// connection into an event stream (open a second one for calls).
pub struct Client {
    next_id: AtomicU64,
    out: mpsc::Sender<Frame>,
    pending: Pending,
    events: Mutex<Option<mpsc::Receiver<Value>>>,
}

#[derive(Debug)]
pub enum ConnectError {
    /// Nothing listens on the socket (no core running).
    NotRunning(PathBuf),
    Io(std::io::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning(p) => write!(f, "No core is running on {}", p.display()),
            Self::Io(e) => write!(f, "Could not reach the core: {e}"),
        }
    }
}

impl Client {
    pub async fn connect(path: &Path) -> Result<Self, ConnectError> {
        let (read, write) = open(path).await?;
        Ok(Self::from_halves(read, write))
    }

    fn from_halves<R, W>(read: R, mut write: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut out_rx) = mpsc::channel::<Frame>(64);
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if write_frame(&mut write, &frame).await.is_err() {
                    break;
                }
            }
        });
        let pending: Pending = Arc::default();
        let (event_tx, event_rx) = mpsc::channel::<Value>(1024);
        let waiting = pending.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(read);
            while let Ok(Some(frame)) = read_frame(&mut reader).await {
                if frame.header.get("method").and_then(Value::as_str) == Some("event") {
                    let event = frame.header.get("params").cloned().unwrap_or(Value::Null);
                    if event_tx.send(event).await.is_err() {
                        break;
                    }
                    continue;
                }
                let id = frame.header.get("id").and_then(Value::as_u64);
                if let Some(tx) = id.and_then(|id| waiting.lock().unwrap().remove(&id)) {
                    let _ = tx.send(frame);
                }
            }
            // Connection gone: fail every waiting call.
            waiting.lock().unwrap().clear();
        });
        Self { next_id: AtomicU64::new(1), out, pending, events: Mutex::new(Some(event_rx)) }
    }

    /// Call a method; returns `result` and the binary part, if any.
    pub async fn call_raw(&self, method: &str, params: Value, binary: Option<Vec<u8>>) -> Result<(Value, Option<Vec<u8>>), RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut frame = Frame::request(id, method, params);
        frame.binary = binary;
        if self.out.send(frame).await.is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(RpcError::failed("The connection to the core is closed."));
        }
        match rx.await {
            Ok(frame) => frame.into_outcome(),
            Err(_) => Err(RpcError::failed("The core closed the connection.")),
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.call_raw(method, params, None).await.map(|(v, _)| v)
    }

    /// Subscribe to events (all, or the given types / `prefix.` groups).
    pub async fn subscribe(&self, types: &[&str]) -> Result<mpsc::Receiver<Value>, RpcError> {
        self.call("events.subscribe", serde_json::json!({ "types": types })).await?;
        self.events.lock().unwrap().take().ok_or_else(|| RpcError::failed("Already subscribed."))
    }
}

#[cfg(unix)]
async fn open(path: &Path) -> Result<(tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf), ConnectError> {
    match tokio::net::UnixStream::connect(path).await {
        Ok(s) => Ok(s.into_split()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {
            Err(ConnectError::NotRunning(path.to_owned()))
        }
        Err(e) => Err(ConnectError::Io(e)),
    }
}

#[cfg(windows)]
async fn open(
    path: &Path,
) -> Result<
    (
        tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>,
        tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>,
    ),
    ConnectError,
> {
    use tokio::net::windows::named_pipe::ClientOptions;
    // ERROR_PIPE_BUSY: the core is between one client and the next pipe
    // instance (or starting up). Retry briefly, as tokio's docs advise.
    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match ClientOptions::new().open(path) {
            Ok(c) => return Ok(tokio::io::split(c)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ConnectError::NotRunning(path.to_owned())),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => return Err(ConnectError::Io(e)),
        }
    }
}
