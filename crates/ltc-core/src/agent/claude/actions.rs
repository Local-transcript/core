//! This app's look actions, offered to Claude Code as a tool server that lives
//! in the reply process's own stdin and stdout. No helper program, socket or
//! port.
//!
//! Claude Code is not the gate: it passes bad values through and carries on
//! after refusing a tool of its own. The core ends the reply on any tool use
//! but ours and checks every call itself.
use serde_json::{json, Map, Value};

use crate::agent::Call;
use crate::look::{fields, Kind};

pub(super) const SERVER: &str = "lt";
const NAMES: [&str; 5] = ["look_get", "look_list", "look_set", "look_use", "look_save"];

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
    let empty = Map::new();
    let mut args = match arguments {
        Value::Null => empty,
        Value::Object(map) => map.clone(),
        _ => return None,
    };
    let text = |v: Option<Value>| match v {
        Some(Value::String(text)) => Some(text),
        _ => None,
    };
    let call = match name {
        "look_get" => Call::LookGet,
        "look_list" => Call::LookList,
        "look_set" => {
            let partial = match args.remove("partial") {
                None => true,
                Some(v) => v.as_bool()?,
            };
            let changes = args.remove("changes").filter(Value::is_object)?;
            Call::LookSet { changes, partial }
        }
        "look_use" => Call::LookUse { id: text(args.remove("id"))? },
        "look_save" => Call::LookSave { name: text(args.remove("name"))? },
        _ => return None,
    };
    args.is_empty().then_some(call)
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

fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
}

/// The shape of `changes`, from the one table of the look's fields.
fn changes() -> Value {
    let mut top = Map::new();
    for (path, kind, _) in fields() {
        let schema = match kind {
            Kind::Bool => json!({ "type": "boolean" }),
            Kind::Choice(words) => json!({ "type": "string", "enum": words }),
            Kind::Colour => json!({ "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" }),
            Kind::Number { min, max, .. } => json!({ "type": "number", "minimum": min, "maximum": max }),
        };
        match path.split_once('.') {
            None => {
                top.insert(path, schema);
            }
            Some((group, name)) => {
                let group = top.entry(group.to_string()).or_insert_with(|| object(json!({}), &[]));
                group["properties"][name] = schema;
            }
        }
    }
    object(Value::Object(top), &[])
}

fn list() -> Value {
    let tool = |name: &str, description: &str, schema: Value| json!({ "name": name, "description": description, "inputSchema": schema });
    json!([
        tool("look_get", "The look of the app that is on screen now.", object(json!({}), &[])),
        tool("look_list", "The ready-made looks and the user's saved looks, with their ids.", object(json!({}), &[])),
        tool(
            "look_set",
            "Change the look of the app. All or nothing. Text must stay readable (at least 4.5:1 against its background). \
             partial (default true) keeps the fields you do not name; false makes them the standard ones.",
            object(json!({ "changes": changes(), "partial": { "type": "boolean" } }), &["changes"]),
        ),
        tool("look_use", "Use a ready-made or saved look, by its id from look_list.", object(json!({ "id": { "type": "string" } }), &["id"])),
        tool(
            "look_save",
            "Save the look on screen under a new name. It cannot replace a saved look.",
            object(json!({ "name": { "type": "string" } }), &["name"]),
        ),
    ])
}
