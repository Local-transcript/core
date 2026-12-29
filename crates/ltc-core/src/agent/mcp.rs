//! Universal, zero-TCP-port MCP JSON-RPC 2.0 bridge for the app's `look_*` tools.
//!
//! On Unix, [`LookServer`] binds a `0o600` Unix domain socket in the chat's
//! private folder (`chat_dir/.look-mcp.sock`). External agent CLIs (Antigravity,
//! Codex) launch `ltcd --mcp-look <socket>`, which calls [`run_stdio_bridge`] to
//! forward stdio JSON-RPC lines over that socket.
#[cfg(not(unix))]
use std::path::Path;
use std::sync::mpsc;

use crate::agent::{Call, Reaction};

pub(crate) type Request = (Call, mpsc::SyncSender<Reaction>);

#[cfg(unix)]
mod unix {
    use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use serde_json::{json, Value};

    use super::Request;
    use crate::agent::{look_tools, Call, Reaction};

    const SOCKET_NAME: &str = ".look-mcp.sock";

    pub(crate) struct LookServer {
        socket: PathBuf,
        rx: mpsc::Receiver<Request>,
        shutdown: Arc<AtomicBool>,
        accept_thread: Option<JoinHandle<()>>,
    }

    impl LookServer {
        pub(crate) fn start(chat_dir: &Path) -> Option<Self> {
            let socket = chat_dir.join(SOCKET_NAME);
            let _ = std::fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket).ok()?;
            if std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).is_err() {
                drop(listener);
                let _ = std::fs::remove_file(&socket);
                return None;
            }
            if listener.set_nonblocking(true).is_err() {
                drop(listener);
                let _ = std::fs::remove_file(&socket);
                return None;
            }
            let (tx, rx) = mpsc::channel();
            let shutdown = Arc::new(AtomicBool::new(false));
            let stop = shutdown.clone();
            let accept_thread = thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let tx = tx.clone();
                            let stop = stop.clone();
                            thread::spawn(move || handle_client(stream, tx, stop));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Some(Self { socket, rx, shutdown, accept_thread: Some(accept_thread) })
        }

        pub(crate) fn socket_path(&self) -> &Path {
            &self.socket
        }

        pub(crate) fn try_recv(&self) -> Option<Request> {
            self.rx.try_recv().ok()
        }
    }

    impl Drop for LookServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    fn handle_client(stream: UnixStream, tx: mpsc::Sender<Request>, stop: Arc<AtomicBool>) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let Ok(mut writer) = stream.try_clone() else { return };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    if let Some(resp) = handle_message(&msg, &tx) {
                        let out = format!("{resp}\n");
                        if writer.write_all(out.as_bytes()).and_then(|()| writer.flush()).is_err() {
                            break;
                        }
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                    continue;
                }
                Err(_) => break,
            }
        }
    }

    fn rpc_ok(id: Value, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    fn rpc_err(id: Value, code: i32, message: &str) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
    }

    fn tool_result(text: String, is_error: bool) -> Value {
        json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
    }

    fn handle_message(msg: &Value, tx: &mpsc::Sender<Request>) -> Option<Value> {
        let method = msg.get("method").and_then(Value::as_str)?;
        let id = msg.get("id").cloned();
        let params = &msg["params"];

        match method {
            "notifications/initialized" | "notifications/cancelled" => {
                // Notifications do not have an id; if a client sends one anyway, ack it.
                id.map(|id| rpc_ok(id, json!({})))
            }
            "initialize" => {
                let version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                Some(rpc_ok(
                    id.unwrap_or(json!(0)),
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": look_tools::SERVER, "version": "1" },
                    }),
                ))
            }
            "ping" => Some(rpc_ok(id.unwrap_or(json!(0)), json!({}))),
            "tools/list" => Some(rpc_ok(id.unwrap_or(json!(0)), json!({ "tools": look_tools::list() }))),
            "tools/call" => {
                let rpc_id = id.unwrap_or(json!(0));
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = params.get("arguments").unwrap_or(&Value::Null);
                let Some(call) = look_tools::parse_call(name, arguments) else {
                    return Some(rpc_ok(
                        rpc_id,
                        tool_result("Unknown or invalid look tool call.".to_string(), true),
                    ));
                };
                let (reply_tx, reply_rx) = mpsc::sync_channel::<Reaction>(1);
                if tx.send((call, reply_tx)).is_err() {
                    return Some(rpc_ok(rpc_id, tool_result("The chat reply has ended.".to_string(), true)));
                }
                let result = match reply_rx.recv() {
                    Ok(Reaction::Answer { data, refused }) => tool_result(data.to_string(), refused),
                    Ok(Reaction::NotOurs) => tool_result("Action not allowed.".to_string(), true),
                    Ok(Reaction::Stop(why)) => tool_result(why, true),
                    Err(_) => tool_result("The chat reply has ended.".to_string(), true),
                };
                Some(rpc_ok(rpc_id, result))
            }
            _ => id.map(|id| rpc_err(id, -32601, "Method not found")),
        }
    }

    pub fn run_stdio_bridge(socket: &Path) -> Result<(), String> {
        let mut reader = UnixStream::connect(socket)
            .map_err(|e| format!("Failed to connect to look MCP socket {}: {e}", socket.display()))?;
        let mut writer = reader
            .try_clone()
            .map_err(|e| format!("Failed to clone look MCP socket stream: {e}"))?;

        let stdin_thread = thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if writer.write_all(&buf[..n]).and_then(|()| writer.flush()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = writer.shutdown(Shutdown::Write);
        });

        let mut stdout = io::stdout().lock();
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).and_then(|()| stdout.flush()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = stdin_thread.join();
        Ok(())
    }

    /// Unused import guard for `Call` when only matched via `look_tools::parse_call`.
    #[allow(dead_code)]
    fn _assert_call_type(_: Call) {}
}

#[cfg(unix)]
pub(crate) use unix::LookServer;
#[cfg(unix)]
pub use unix::run_stdio_bridge;

#[cfg(not(unix))]
pub(crate) struct LookServer;

#[cfg(not(unix))]
impl LookServer {
    pub(crate) fn start(_chat_dir: &Path) -> Option<Self> {
        None
    }

    pub(crate) fn socket_path(&self) -> &Path {
        Path::new("")
    }

    pub(crate) fn try_recv(&self) -> Option<Request> {
        None
    }
}

#[cfg(not(unix))]
pub fn run_stdio_bridge(_socket: &Path) -> Result<(), String> {
    Err("MCP look bridge requires Unix sockets".into())
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::thread;

    use serde_json::{json, Value};

    use super::*;

    fn rpc(stream: &mut UnixStream, reader: &mut BufReader<UnixStream>, msg: Value) -> Value {
        let line = format!("{msg}\n");
        stream.write_all(line.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut resp = String::new();
        reader.read_line(&mut resp).unwrap();
        serde_json::from_str(&resp).unwrap()
    }

    #[test]
    fn look_server_handles_initialize_list_calls_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let server = LookServer::start(dir.path()).expect("LookServer should start");
        let sock = server.socket_path().to_path_buf();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut client = UnixStream::connect(&sock).unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());

        // initialize
        let init = rpc(
            &mut client,
            &mut reader,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2024-11-05" } }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "lt");
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

        // tools/list
        let list = rpc(&mut client, &mut reader, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);

        // tools/call: look_get
        let sock_clone = sock.clone();
        let call_thread = thread::spawn(move || {
            let mut c = UnixStream::connect(&sock_clone).unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let get_resp = rpc(
                &mut c,
                &mut r,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "look_get", "arguments": {} } }),
            );
            let set_resp = rpc(
                &mut c,
                &mut r,
                json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "look_set", "arguments": { "changes": { "mode": "dark" } } } }),
            );
            let bad_resp = rpc(
                &mut c,
                &mut r,
                json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "shell_exec", "arguments": {} } }),
            );
            (get_resp, set_resp, bad_resp)
        });

        let wait_req = || {
            for _ in 0..100 {
                if let Some(req) = server.try_recv() {
                    return req;
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("timed out waiting for LookServer request");
        };

        let (call, reply) = wait_req();
        assert_eq!(call, Call::Get);
        reply.send(Reaction::Answer { data: json!({ "mode": "light" }), refused: false }).unwrap();

        let (call, reply) = wait_req();
        assert_eq!(call, Call::Set { changes: json!({ "mode": "dark" }), partial: true });
        reply.send(Reaction::Answer { data: json!({ "ok": true }), refused: false }).unwrap();

        let (get_resp, set_resp, bad_resp) = call_thread.join().unwrap();
        assert_eq!(get_resp["result"]["isError"], false);
        assert_eq!(get_resp["result"]["content"][0]["text"], r#"{"mode":"light"}"#);
        assert_eq!(set_resp["result"]["isError"], false);
        assert_eq!(bad_resp["result"]["isError"], true);

        drop(client);
        drop(reader);
        drop(server);
        assert!(!sock.exists(), "socket should be removed on drop");
    }
}
