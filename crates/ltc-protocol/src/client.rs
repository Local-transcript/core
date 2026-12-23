//! A client for the core socket, shared by `ltc`, the TUI and the desktop shell.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::{read_frame, write_frame, Frame, RpcError};

/// The calls waiting for a reply; `None` once the connection is closed. One
/// lock for both, so no call can join the list after it was cleared.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Frame>>>>>;

/// The call was never handed over: the core has not seen it.
const CLOSED_BEFORE: &str = "The connection to the core is closed.";
/// The call was waiting when the connection ended: the core may have acted.
const CLOSED_DURING: &str = "The core closed the connection.";

/// Mark the connection closed and fail every waiting call.
fn close(pending: &Pending) {
    pending.lock().unwrap().take();
}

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
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        // Stops the writer when the reader ends, also in the middle of a write,
        // so that no call is left waiting for room in the queue.
        let (reader_alive, reader_ended) = oneshot::channel::<()>();
        let writing = pending.clone();
        tokio::spawn(async move {
            let failed = tokio::select! {
                _ = reader_ended => false,
                failed = async {
                    while let Some(frame) = out_rx.recv().await {
                        if write_frame(&mut write, &frame).await.is_err() {
                            return true;
                        }
                    }
                    false
                } => failed,
            };
            // From here on a new call is refused: it cannot be handed over.
            drop(out_rx);
            if failed {
                // Replies the core sent before it went are still being read.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                close(&writing);
            }
        });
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
                if let Some(tx) = id.and_then(|id| waiting.lock().unwrap().as_mut()?.remove(&id)) {
                    let _ = tx.send(frame);
                }
            }
            // Connection gone: fail every waiting call, and every later one.
            close(&waiting);
            drop(reader_alive);
        });
        Self { next_id: AtomicU64::new(1), out, pending, events: Mutex::new(Some(event_rx)) }
    }

    /// Call a method; returns `result` and the binary part, if any.
    ///
    /// On a lost connection the error says whether the call may be repeated:
    /// "The connection to the core is closed." means the core never got it,
    /// "The core closed the connection." means it may have acted on it.
    pub async fn call_raw(&self, method: &str, params: Value, binary: Option<Vec<u8>>) -> Result<(Value, Option<Vec<u8>>), RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match self.pending.lock().unwrap().as_mut() {
            Some(waiting) => waiting.insert(id, tx),
            None => return Err(RpcError::failed(CLOSED_BEFORE)),
        };
        let mut frame = Frame::request(id, method, params);
        frame.binary = binary;
        if self.out.send(frame).await.is_err() {
            if let Some(waiting) = self.pending.lock().unwrap().as_mut() {
                waiting.remove(&id);
            }
            return Err(RpcError::failed(CLOSED_BEFORE));
        }
        match rx.await {
            Ok(frame) => frame.into_outcome(),
            Err(_) => Err(RpcError::failed(CLOSED_DURING)),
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use super::*;

    // The literal texts: the desktop app compares them.
    const NEVER_SENT: &str = "The connection to the core is closed.";
    const MAYBE_SENT: &str = "The core closed the connection.";

    /// The core's end of a real connection: a Unix socket or a Windows pipe.
    #[cfg(unix)]
    async fn connected() -> (Client, tokio::net::UnixStream) {
        let path = std::env::temp_dir().join(unique_name());
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let client = Client::connect(&path).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        std::fs::remove_file(&path).unwrap();
        (client, server)
    }

    #[cfg(windows)]
    async fn connected() -> (Client, tokio::net::windows::named_pipe::NamedPipeServer) {
        let name = format!(r"\\.\pipe\{}", unique_name());
        let server = tokio::net::windows::named_pipe::ServerOptions::new().create(&name).unwrap();
        let client = Client::connect(Path::new(&name)).await.unwrap();
        server.connect().await.unwrap();
        (client, server)
    }

    fn unique_name() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        format!("ltc-client-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The error text of a call that must not hang.
    async fn error_of(client: &Client, n: usize) -> String {
        tokio::time::timeout(Duration::from_secs(10), client.call("core.info", serde_json::json!({ "n": n })))
            .await
            .expect("the call was never answered")
            .unwrap_err()
            .message
    }

    #[tokio::test]
    async fn a_call_after_the_server_closed_fails_at_once() {
        let (client, server) = connected().await;
        drop(server);
        // Give the reader time to see the end of the connection.
        tokio::time::sleep(Duration::from_millis(500)).await;
        for n in 0..3 {
            assert_eq!(error_of(&client, n).await, NEVER_SENT);
        }
    }

    #[tokio::test]
    async fn a_waiting_call_is_told_the_core_may_have_got_it() {
        let (client, server) = connected().await;
        let core = async {
            let mut reader = BufReader::new(server);
            read_frame(&mut reader).await.unwrap().unwrap();
            drop(reader);
        };
        let (error, ()) = tokio::join!(error_of(&client, 0), core);
        assert_eq!(error, MAYBE_SENT);
        assert_eq!(error_of(&client, 1).await, NEVER_SENT);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn calls_racing_with_a_close_always_get_an_answer() {
        for round in 0..100 {
            let (client, server) = connected().await;
            let client = Arc::new(client);
            let core = tokio::spawn(async move {
                let mut reader = BufReader::new(server);
                let mut got = HashSet::new();
                while got.len() < round % 40 {
                    let frame = read_frame(&mut reader).await.unwrap().unwrap();
                    got.insert(frame.header["params"]["n"].as_u64().unwrap() as usize);
                }
                got
            });
            let calls: Vec<_> = (0..100)
                .map(|n| {
                    let client = client.clone();
                    tokio::spawn(async move { error_of(&client, n).await })
                })
                .collect();
            let got = core.await.unwrap();
            for (n, call) in calls.into_iter().enumerate() {
                let error = call.await.unwrap();
                assert!(error == NEVER_SENT || error == MAYBE_SENT, "{error}");
                assert!(!(got.contains(&n) && error == NEVER_SENT), "the core got call {n}");
            }
        }
    }

    #[tokio::test]
    async fn a_failed_write_never_leaves_a_call_waiting() {
        // Writing fails while reading stays open.
        let (read, _core_writes) = tokio::io::duplex(64);
        let (core_reads, write) = tokio::io::duplex(64);
        drop(core_reads);
        let client = Client::from_halves(read, write);
        assert_eq!(error_of(&client, 0).await, MAYBE_SENT);
        assert_eq!(error_of(&client, 1).await, NEVER_SENT);
    }

    #[tokio::test]
    async fn a_close_frees_calls_stuck_behind_a_blocked_write() {
        // The core stops reading, then closes only its writing side.
        let (read, core_writes) = tokio::io::duplex(64);
        let (_core_reads, write) = tokio::io::duplex(16);
        let client = Arc::new(Client::from_halves(read, write));
        let calls: Vec<_> = (0..200)
            .map(|n| {
                let client = client.clone();
                tokio::spawn(async move { error_of(&client, n).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(core_writes);
        for call in calls {
            let error = call.await.unwrap();
            assert!(error == NEVER_SENT || error == MAYBE_SENT, "{error}");
        }
    }
}
