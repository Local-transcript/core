//! The generated surface: one `ltc api <method>` per catalogue entry, flags
//! from its params. Nothing here is written per method, so the CLI can never
//! fall behind the API.
use serde_json::{json, Map, Value};

use crate::CliError;

pub fn schema() -> Value {
    json!({
        "name": "local-transcript-core",
        "version": ltc_core::core::VERSION,
        "protocol": ltc_protocol::PROTOCOL_VERSION,
        "transport": "JSON lines over a local socket (see ltc --skill)",
        "socket": ltc_protocol::socket_path(),
        "methods": ltc_protocol::METHODS,
        "events": ltc_protocol::EVENTS.iter().map(|(t, f)| json!({ "type": t, "fields": f })).collect::<Vec<_>>(),
    })
}

pub fn print_methods() {
    let mut ns = "";
    for m in ltc_protocol::METHODS {
        let this = m.name.split('.').next().unwrap_or_default();
        if this != ns {
            println!("\n{this}");
            ns = this;
        }
        let params: Vec<String> = m
            .params
            .iter()
            .map(|p| if p.required { format!("--{} <{}>", p.name, p.ty) } else { format!("[--{} <{}>]", p.name, p.ty) })
            .collect();
        println!("  {:<24} {}", m.name, m.summary);
        if !params.is_empty() {
            println!("  {:<24}   {}", "", params.join(" "));
        }
    }
    println!("\nCall one: ltc api <method> --param value   (values are JSON when they parse)");
}

/// A value typed on the command line: JSON when it parses, text otherwise.
pub fn loose_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

/// `--name value` pairs → params, checked against the method's catalogue entry.
pub fn params_from_args(method: &str, args: &[String]) -> Result<Value, CliError> {
    let spec = ltc_protocol::method(method)
        .ok_or_else(|| CliError::Usage(format!("Unknown method {method}. `ltc api` lists them.")))?;
    let mut params = Map::new();
    let mut it = args.iter().peekable();
    while let Some(flag) = it.next() {
        let name = flag
            .strip_prefix("--")
            .ok_or_else(|| CliError::Usage(format!("Expected --name value, got {flag}")))?;
        let (name, inline) = match name.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (name, None),
        };
        let param = spec
            .params
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| CliError::Usage(format!("{method} has no parameter --{name}")))?;
        let raw = match inline {
            Some(v) => v,
            // `--on`, `--on true`, `--on false` (and `--on=false`).
            None if param.ty == "boolean" => match it.peek().map(|v| v.as_str()) {
                Some(v @ ("true" | "false")) => {
                    let v = v.to_string();
                    it.next();
                    v
                }
                _ => "true".to_string(),
            },
            None => it.next().cloned().ok_or_else(|| CliError::Usage(format!("--{name} needs a value")))?,
        };
        // Strings stay strings even when they look like JSON (ids like "123").
        let value = if param.ty == "string" { Value::String(raw) } else { loose_json(&raw) };
        params.insert(param.name.to_string(), value);
    }
    for p in spec.params.iter().filter(|p| p.required) {
        if !params.contains_key(p.name) {
            return Err(CliError::Usage(format!("{method} needs --{}", p.name)));
        }
    }
    Ok(Value::Object(params))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every API method is reachable from the CLI with its required params.
    #[test]
    fn every_method_has_a_cli_form() {
        for m in ltc_protocol::METHODS {
            let mut args = Vec::new();
            for p in m.params.iter().filter(|p| p.required) {
                args.push(format!("--{}", p.name));
                args.push(match p.ty {
                    "object" => "{}".into(),
                    "array" => "[]".into(),
                    "integer" | "number" => "1".into(),
                    "boolean" => "true".into(),
                    _ => "x".into(),
                });
            }
            let params = params_from_args(m.name, &args).unwrap_or_else(|e| panic!("{}: {e}", m.name));
            for p in m.params.iter().filter(|p| p.required) {
                assert!(params.get(p.name).is_some(), "{} lost --{}", m.name, p.name);
            }
        }
    }

    #[test]
    fn booleans_take_an_optional_value() {
        assert_eq!(params_from_args("power.keepAwake", &["--on".into(), "false".into()]).unwrap()["on"], false);
        assert_eq!(params_from_args("power.keepAwake", &["--on".into()]).unwrap()["on"], true);
    }

    #[test]
    fn values_are_typed() {
        let p = params_from_args("meetings.list", &["--limit".into(), "5".into(), "--query=standup".into()]).unwrap();
        assert_eq!(p, json!({ "limit": 5, "query": "standup" }));
        let p = params_from_args("meetings.get", &["--id".into(), "123".into()]).unwrap();
        assert_eq!(p, json!({ "id": "123" }));
        assert!(params_from_args("meetings.get", &[]).is_err());
        assert!(params_from_args("meetings.get", &["--nope".into(), "1".into()]).is_err());
    }
}
