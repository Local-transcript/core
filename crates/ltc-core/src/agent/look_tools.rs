//! Shared schema and argument parser for this app's `look_*` MCP tools.
//!
//! Used by both Claude Code's in-stream SDK tool server (`claude/actions.rs`)
//! and the universal Unix-socket MCP bridge (`mcp.rs`).
use serde_json::{json, Map, Value};

use crate::agent::Call;
use crate::look::{fields, Kind};

pub(crate) const SERVER: &str = "lt";
pub(crate) const NAMES: [&str; 5] = ["look_get", "look_list", "look_set", "look_use", "look_save"];

/// `None` = an unknown action, an unknown or missing field, or a wrong type.
/// Values are the core's to judge.
pub(crate) fn parse_call(name: &str, arguments: &Value) -> Option<Call> {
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
        "look_get" => Call::Get,
        "look_list" => Call::List,
        "look_set" => {
            let partial = match args.remove("partial") {
                None => true,
                Some(v) => v.as_bool()?,
            };
            let changes = args.remove("changes").filter(Value::is_object)?;
            Call::Set { changes, partial }
        }
        "look_use" => Call::Use { id: text(args.remove("id"))? },
        "look_save" => Call::Save { name: text(args.remove("name"))? },
        _ => return None,
    };
    args.is_empty().then_some(call)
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

/// The MCP `tools/list` array describing all five `look_*` tools.
pub(crate) fn list() -> Value {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_contains_all_five_tools_with_schemas() {
        let tools = list();
        let arr = tools.as_array().expect("tools list must be an array");
        assert_eq!(arr.len(), NAMES.len());
        for name in NAMES {
            let entry = arr.iter().find(|t| t["name"] == name).expect("tool present");
            assert!(entry["description"].as_str().is_some_and(|s| !s.is_empty()));
            assert_eq!(entry["inputSchema"]["type"], "object");
        }
        let set = arr.iter().find(|t| t["name"] == "look_set").unwrap();
        assert!(set["inputSchema"]["properties"]["changes"]["properties"].is_object());
    }

    #[test]
    fn parse_call_handles_all_tools_and_defaults() {
        assert_eq!(parse_call("look_get", &Value::Null), Some(Call::Get));
        assert_eq!(parse_call("look_get", &json!({})), Some(Call::Get));
        assert_eq!(parse_call("look_list", &json!({})), Some(Call::List));
        assert_eq!(
            parse_call("look_set", &json!({ "changes": { "mode": "dark" } })),
            Some(Call::Set { changes: json!({ "mode": "dark" }), partial: true })
        );
        assert_eq!(
            parse_call("look_set", &json!({ "changes": {}, "partial": false })),
            Some(Call::Set { changes: json!({}), partial: false })
        );
        assert_eq!(parse_call("look_use", &json!({ "id": "ocean" })), Some(Call::Use { id: "ocean".into() }));
        assert_eq!(parse_call("look_save", &json!({ "name": "My Theme" })), Some(Call::Save { name: "My Theme".into() }));
    }

    #[test]
    fn parse_call_rejects_unknown_tools_and_bad_args() {
        assert_eq!(parse_call("bash", &json!({})), None);
        assert_eq!(parse_call("look_get", &json!({ "extra": 1 })), None);
        assert_eq!(parse_call("look_get", &json!("string")), None);
        assert_eq!(parse_call("look_list", &json!({ "x": true })), None);
        assert_eq!(parse_call("look_set", &json!({})), None);
        assert_eq!(parse_call("look_set", &json!({ "changes": "not-an-object" })), None);
        assert_eq!(parse_call("look_set", &json!({ "changes": {}, "partial": "yes" })), None);
        assert_eq!(parse_call("look_set", &json!({ "changes": {}, "extra": 1 })), None);
        assert_eq!(parse_call("look_use", &json!({})), None);
        assert_eq!(parse_call("look_use", &json!({ "id": 123 })), None);
        assert_eq!(parse_call("look_use", &json!({ "id": "a", "extra": 1 })), None);
        assert_eq!(parse_call("look_save", &json!({})), None);
        assert_eq!(parse_call("look_save", &json!({ "name": null })), None);
        assert_eq!(parse_call("look_save", &json!({ "name": "a", "extra": 1 })), None);
    }
}
