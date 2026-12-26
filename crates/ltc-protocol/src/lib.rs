//! The wire protocol of local-transcript-core.
//!
//! One connection = one local socket stream. Every message is a JSON object on
//! one line (JSON-RPC 2.0 shaped). A message may carry binary data: it then has
//! `"binary": <byte count>` and exactly that many raw bytes follow its newline.
//!
//! - Request:  `{"jsonrpc":"2.0","id":1,"method":"meetings.list","params":{}}`
//! - Response: `{"jsonrpc":"2.0","id":1,"result":…}` or `{"jsonrpc":"2.0","id":1,"error":{"code":…,"message":…}}`
//! - Event (after `events.subscribe`): `{"jsonrpc":"2.0","method":"event","params":{"type":"meeting.changed",…}}`
//!
//! Every client (the `ltc` CLI and TUI, the desktop UI, scripts) speaks this and
//! nothing else: there is no other way into the core.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

mod catalogue;
pub mod client;
pub use catalogue::{method, Method, Param, EVENTS, METHODS};

/// Bumped on any breaking change of a method, event or the framing.
pub const PROTOCOL_VERSION: u32 = 1;

/// The version of this core, the app release that first ships it. A client
/// replaces a running core older than the one it was built with.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Largest line we accept (a JSON header; bulk data goes in the binary part).
pub const MAX_LINE: usize = 64 * 1024 * 1024;
/// Largest binary part (a long recording track).
pub const MAX_BINARY: usize = 4 * 1024 * 1024 * 1024 - 1;

pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    /// The method ran and failed; `message` is meant for people.
    pub const FAILED: i64 = 1;
    /// Refused because the core is busy (recording, transcribing).
    pub const BUSY: i64 = 2;
    /// Refused because the meeting is still being recorded; stop it first.
    pub const RECORDING_ACTIVE: i64 = 3;
    /// `notes.save` was based on an older version; the error's `data` holds `{text, version}`.
    pub const NOTES_CONFLICT: i64 = 4;
    /// `notes.enhance`: the AI reply could not be used, so nothing was added.
    pub const NOTES_CHANGED: i64 = 5;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    /// Extra detail some codes carry (`NOTES_CONFLICT`: the current `{text, version}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(codes::FAILED, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// One message plus its optional binary part.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub header: Value,
    pub binary: Option<Vec<u8>>,
}

impl Frame {
    pub fn json(header: Value) -> Self {
        Self { header, binary: None }
    }

    pub fn request(id: u64, method: &str, params: Value) -> Self {
        Self::json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
    }

    pub fn result(id: Value, result: Value) -> Self {
        Self::json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    pub fn error(id: Value, error: &RpcError) -> Self {
        Self::json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": error }))
    }

    pub fn event(event: &Value) -> Self {
        Self::json(serde_json::json!({ "jsonrpc": "2.0", "method": "event", "params": event }))
    }

    pub fn with_binary(mut self, bytes: Vec<u8>) -> Self {
        self.binary = Some(bytes);
        self
    }

    /// The response's outcome: `result` (with the binary part, if any) or `error`.
    pub fn into_outcome(self) -> Result<(Value, Option<Vec<u8>>), RpcError> {
        let mut header = self.header;
        if let Some(err) = header.get("error") {
            return Err(serde_json::from_value(err.clone())
                .unwrap_or_else(|_| RpcError::failed("The core sent an unreadable error.")));
        }
        let result = header.get_mut("result").map(Value::take).unwrap_or(Value::Null);
        Ok((result, self.binary))
    }
}

/// Read one frame; `Ok(None)` at a clean end of stream.
pub async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<Option<Frame>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        if line.len() > MAX_LINE {
            return Err(invalid("message too long"));
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue; // blank lines are allowed (hand-typed sessions)
        }
        break;
    }
    let header: Value = serde_json::from_slice(&line).map_err(|e| invalid(&format!("not JSON: {e}")))?;
    let binary = match header.get("binary").and_then(Value::as_u64) {
        Some(len) if len as usize > MAX_BINARY => return Err(invalid("binary part too large")),
        Some(len) => {
            let mut bytes = vec![0u8; len as usize];
            reader.read_exact(&mut bytes).await?;
            Some(bytes)
        }
        None => None,
    };
    Ok(Some(Frame { header, binary }))
}

/// Write one frame (and flush).
pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> std::io::Result<()> {
    let mut header = frame.header.clone();
    if let (Some(bytes), Value::Object(map)) = (&frame.binary, &mut header) {
        map.insert("binary".into(), Value::from(bytes.len() as u64));
    }
    let mut line = serde_json::to_vec(&header).map_err(|e| invalid(&e.to_string()))?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    if let Some(bytes) = &frame.binary {
        writer.write_all(bytes).await?;
    }
    writer.flush().await
}

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.to_string())
}

/// Where the core listens. `LTC_SOCKET` overrides it (tests, several cores).
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("LTC_SOCKET") {
        return PathBuf::from(path);
    }
    default_socket_path()
}

#[cfg(target_os = "linux")]
fn default_socket_path() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("local-transcript-{}", user_name())));
    runtime.join("local-transcript").join("core.sock")
}

#[cfg(target_os = "macos")]
fn default_socket_path() -> PathBuf {
    home().join("Library/Application Support/Local Transcribe/core.sock")
}

#[cfg(windows)]
fn default_socket_path() -> PathBuf {
    PathBuf::from(format!(r"\\.\pipe\local-transcript-core-{}", user_name()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn default_socket_path() -> PathBuf {
    std::env::temp_dir().join(format!("local-transcript-{}", user_name())).join("core.sock")
}

#[allow(dead_code)]
fn user_name() -> String {
    std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "user".into())
}

#[allow(dead_code)]
fn home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_with_and_without_binary() {
        let frames = vec![
            Frame::request(1, "core.hello", serde_json::json!({})),
            Frame::result(Value::from(1), serde_json::json!({"ok": true})).with_binary(vec![0, 10, 255, b'\n']),
            Frame::event(&serde_json::json!({"type": "meeting.changed", "id": "m1"})),
        ];
        let mut buf = Vec::new();
        for f in &frames {
            write_frame(&mut buf, f).await.unwrap();
        }
        let mut reader = tokio::io::BufReader::new(&buf[..]);
        for f in &frames {
            let got = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!(got.binary, f.binary);
            assert_eq!(got.header["method"], f.header["method"]);
        }
        assert!(read_frame(&mut reader).await.unwrap().is_none());
    }

    #[test]
    fn errors_come_back_as_rpc_errors() {
        let f = Frame::error(Value::from(3), &RpcError::failed("nope"));
        assert_eq!(f.into_outcome().unwrap_err().message, "nope");
    }
}
