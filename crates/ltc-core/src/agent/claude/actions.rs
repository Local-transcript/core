//! This app's look actions, offered to Claude Code as a tool server that lives
//! in the reply process's own stdin and stdout. No helper program, socket or
//! port.
//!
//! Claude Code is not the gate: it passes bad values through and carries on
//! after refusing a tool of its own. The core ends the reply on any tool use
//! but ours and checks every call itself.
use serde_json::{json, Value};

use crate::agent::{look_tools, Call};

pub(super) const SERVER: &str = look_tools::SERVER;
const NAMES: [&str; 5] = look_tools::NAMES;

/// The names Claude Code uses for them.
pub(super) fn tools() -> Vec<String> {
    NAMES.iter().map(|n| format!("mcp__{SERVER}__{n}")).collect()
}

/// Added to the restriction set, which stays as it is.
pub(super) fn args() -> [String; 6] {
    [
        "--input-format",
        "stream-json",
        "--mcp-config",
        r#"{"mcpServers":{"lt":{"type":"sdk","name":"lt"}}}"#,
        "--allowedTools",
        &tools().join(","),
    ]
    .map(String::from)
}

/// The user's message as one input line.
pub(super) fn user_message(text: &str) -> String {
    json!({ "type": "user", "message": { "role": "user", "content": text }, "parent_tool_use_id": null, "session_id": "" })
        .to_string()
}

/// `None` = an unknown action, an unknown or missing field, or a wrong type.
/// Values are the core's to judge.
fn call(name: &str, arguments: &Value) -> Option<Call> {
    look_tools::parse_call(name, arguments)
}

/// What a `control_request` asks for.
pub(super) enum Request {
    /// The tool server's own business: the input line that answers it.
    Protocol(String),
    /// An action of the app.
    Call { call: Call, id: Id },
}

/// Where the answer to a call goes.
pub(super) struct Id {
    request: String,
    rpc: Value,
}

impl Id {
    /// The input line that answers the call with `data`.
    pub fn answer(&self, data: &Value, refused: bool) -> String {
        self.line(json!({ "content": [{ "type": "text", "text": data.to_string() }], "isError": refused }))
    }

    fn line(&self, result: Value) -> String {
        json!({ "type": "control_response", "response": {
            "subtype": "success",
            "request_id": self.request,
            "response": { "mcp_response": { "jsonrpc": "2.0", "id": self.rpc, "result": result } },
        } })
        .to_string()
    }
}

/// `None` = not something we take: the reply must end.
pub(super) fn request(msg: &Value) -> Option<Request> {
    let request = &msg["request"];
    if request["subtype"] != "mcp_message" || request["server_name"] != SERVER {
        return None;
    }
    let message = &request["message"];
    let id = Id { request: msg["request_id"].as_str()?.to_string(), rpc: message.get("id").cloned().unwrap_or(json!(0)) };
    let result = match message["method"].as_str()? {
        "initialize" => json!({
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER, "version": "1" },
        }),
        "notifications/initialized" | "notifications/cancelled" | "ping" => json!({}),
        "tools/list" => json!({ "tools": list() }),
        "tools/call" => {
            let call = call(message["params"]["name"].as_str()?, &message["params"]["arguments"])?;
            return Some(Request::Call { call, id });
        }
        _ => return None,
    };
    Some(Request::Protocol(id.line(result)))
}

fn list() -> Value {
    look_tools::list()
}
