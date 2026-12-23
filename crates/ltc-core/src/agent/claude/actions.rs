//! TRIAL, off unless the core runs with `LTC_AGENT_ACTIONS_TRIAL=1`: one action
//! of ours, `set_colour`, offered to Claude Code as a tool server that lives in
//! the reply process's own stdin and stdout. No helper program, socket or port.
//!
//! Claude Code is not the gate: it passes bad values through and carries on
//! after refusing a tool of its own. The core ends the reply on any tool use
//! but ours and checks every value itself.
use serde_json::{json, Value};

pub(super) const SERVER: &str = "lt";
pub(super) const TOOL: &str = "mcp__lt__set_colour";
pub(super) const SWITCH: &str = "LTC_AGENT_ACTIONS_TRIAL";
const COLOURS: [&str; 1] = ["accent"];

/// Added to the restriction set, which stays as it is.
pub(super) const ARGS: [&str; 6] = [
    "--input-format",
    "stream-json",
    "--mcp-config",
    r#"{"mcpServers":{"lt":{"type":"sdk","name":"lt"}}}"#,
    "--allowedTools",
    TOOL,
];

pub(super) const PROMPT: &str = "You have one action: set_colour, which sets the accent colour of the app. \
You cannot do anything else in the app or on this computer.";

/// The user's message as one input line.
pub(super) fn user_message(text: &str) -> String {
    json!({ "type": "user", "message": { "role": "user", "content": text }, "parent_tool_use_id": null, "session_id": "" })
        .to_string()
}

/// The new colour, if `input` is exactly a known name and `#rrggbb`.
pub(super) fn colour(input: &Value) -> Option<String> {
    let fields = input.as_object().filter(|o| o.len() == 2)?;
    let name = fields.get("name")?.as_str().filter(|n| COLOURS.contains(n))?;
    let value = fields.get("value")?.as_str()?;
    let hex = value.strip_prefix('#')?;
    (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("{name} {value}\n"))
}

/// What to do with a `control_request`.
pub(super) struct Answer {
    /// The input line that answers it.
    pub line: String,
    /// The checked colour to set before answering.
    pub colour: Option<String>,
}

/// `None` = not something we take: the reply must end.
pub(super) fn answer(msg: &Value) -> Option<Answer> {
    let id = msg["request_id"].as_str()?;
    let request = &msg["request"];
    if request["subtype"] != "mcp_message" || request["server_name"] != SERVER {
        return None;
    }
    let call = &request["message"];
    let mut colour_set = None;
    let result = match call["method"].as_str()? {
        "initialize" => json!({
            "protocolVersion": call["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER, "version": "1" },
        }),
        "notifications/initialized" | "notifications/cancelled" | "ping" => json!({}),
        "tools/list" => json!({ "tools": [{
            "name": "set_colour",
            "description": "Set one colour of the app.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "enum": COLOURS },
                    "value": { "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" },
                },
                "required": ["name", "value"],
                "additionalProperties": false,
            },
        }] }),
        "tools/call" if call["params"]["name"] == "set_colour" => {
            colour_set = Some(colour(&call["params"]["arguments"])?);
            json!({ "content": [{ "type": "text", "text": "Trial: the colour was noted. The app does not change yet." }] })
        }
        _ => return None,
    };
    let rpc_id = call.get("id").cloned().unwrap_or(json!(0));
    let line = json!({ "type": "control_response", "response": {
        "subtype": "success",
        "request_id": id,
        "response": { "mcp_response": { "jsonrpc": "2.0", "id": rpc_id, "result": result } },
    } });
    Some(Answer { line: line.to_string(), colour: colour_set })
}
