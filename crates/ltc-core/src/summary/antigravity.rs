use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::cli::{self, RunError, RunSpec};
use super::{AgentStatus, CliReply, CliRequest};

pub(super) fn discover() -> Option<PathBuf> {
    cli::discover_binary("AGY_BIN", "agy", &[&[".gemini", "antigravity-cli", "bin", "agy"]])
}

pub(super) fn status() -> AgentStatus {
    let Some(bin) = discover() else {
        return AgentStatus {
            available: false,
            binary_path: None,
            version: None,
            server_url: None,
            models: Vec::new(),
            error: None,
        };
    };
    let version = cli::probe_output(&bin, &["--version"])
        .ok()
        .filter(|o| o.success)
        .and_then(|o| cli::first_line(&cli::strip_ansi(&o.stdout)));
    let (models, error) = match cli::probe_output(&bin, &["models"]) {
        Ok(out) => parse_models(&out.stdout, &out.stderr, out.success),
        Err(RunError::Timeout) => (Vec::new(), Some("Timed out listing Antigravity models.".into())),
        Err(RunError::Spawn(e)) | Err(RunError::Wait(e)) => {
            (Vec::new(), Some(format!("Failed to list Antigravity models: {e}")))
        }
    };
    AgentStatus {
        available: true,
        binary_path: Some(bin.to_string_lossy().to_string()),
        version,
        server_url: None,
        models,
        error,
    }
}

fn is_model_slug(tok: &str) -> bool {
    let mut chars = tok.chars();
    let Some(first) = chars.next() else { return false };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '/' | '-'))
}

fn clean_cr_line(raw: &str) -> &str {
    raw.trim_end_matches('\r')
        .rsplit('\r')
        .next()
        .unwrap_or("")
        .trim()
}

fn parse_models(stdout: &str, stderr: &str, ok: bool) -> (Vec<String>, Option<String>) {
    let clean_out = cli::strip_ansi(stdout);
    let clean_err = cli::strip_ansi(stderr);

    let mut models = Vec::new();
    let mut seen = HashSet::new();
    let mut error: Option<String> = None;

    for raw in clean_out.split('\n') {
        let line = clean_cr_line(raw);
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Error:") {
            let msg = rest.trim();
            if error.is_none() {
                error = Some(if msg.is_empty() { line.to_string() } else { msg.to_string() });
            }
            continue;
        }
        if let Some(tok) = line.split_whitespace().next() {
            if is_model_slug(tok) && seen.insert(tok.to_string()) {
                models.push(tok.to_string());
            }
        }
    }

    if error.is_none() {
        for raw in clean_err.split('\n') {
            let line = clean_cr_line(raw);
            if let Some(rest) = line.strip_prefix("Error:") {
                let msg = rest.trim();
                error = Some(if msg.is_empty() { line.to_string() } else { msg.to_string() });
                break;
            }
        }
    }

    if !ok && models.is_empty() && error.is_none() {
        let snippet = cli::error_snippet(stderr);
        let fallback = if !snippet.is_empty() {
            snippet
        } else {
            cli::error_snippet(stdout)
        };
        error = Some(if fallback.is_empty() {
            "Antigravity failed to list models.".into()
        } else {
            fallback
        });
    }

    (models, error)
}

fn extract_error(v: &Value) -> Option<String> {
    match v.get("error") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Object(map)) => map
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| Some(v["error"].to_string())),
        _ => None,
    }
}

fn parse_stream_json(stdout: &str) -> Result<CliReply, String> {
    let mut final_result: Option<Value> = None;
    let mut fallback_result: Option<Value> = None;
    let mut last_conv_id: Option<String> = None;

    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !v.is_object() {
            continue;
        }
        if let Some(cid) = v
            .get("conversation_id")
            .or_else(|| v.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            last_conv_id = Some(cid.to_string());
        }
        match v.get("event").and_then(Value::as_str) {
            Some("result") => {
                let payload = v.get("result").filter(|r| r.is_object()).unwrap_or(&v);
                final_result = Some(payload.clone());
            }
            None if v.get("status").is_some() || v.get("response").is_some() => {
                fallback_result = Some(v);
            }
            _ => {}
        }
    }

    let res = final_result
        .or(fallback_result)
        .ok_or_else(|| "Antigravity returned an unexpected reply".to_string())?;

    let status_is_error = res
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("error"));
    let explicit_error = extract_error(&res);

    if status_is_error || explicit_error.is_some() {
        let detail = explicit_error
            .or_else(|| {
                res.get("response")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            })
            .or_else(|| {
                res.get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            })
            .unwrap_or_default();
        let snippet = cli::error_snippet(&detail);
        return Err(format!(
            "Antigravity failed{}",
            if snippet.is_empty() {
                ".".to_string()
            } else {
                format!(": {snippet}")
            }
        ));
    }

    let text = res
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err("Antigravity returned an empty reply".into());
    }
    let session_id = res
        .get("conversation_id")
        .or_else(|| res.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or(last_conv_id);
    Ok(CliReply { text, session_id })
}

pub(super) fn run(bin: &Path, req: &CliRequest<'_>) -> Result<CliReply, String> {
    let model = req.model.trim();
    let prompt = format!(
        "{}\n\n{}\n\n{}\n\nAnswer directly using only the provided text. Do not call tools or read external files.",
        req.system, req.instruction, req.transcript
    );
    let stdin = format!(
        "{}\n",
        json!({
            "event": "user",
            "message": { "content": prompt },
        })
    );

    let out = cli::run_process(RunSpec {
        bin,
        args: &[
            "--model",
            model,
            "--disable-slash-commands",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
        stdin: Some(&stdin),
        current_dir: crate::models::home_dir(),
        env_remove: &[],
        timeout: cli::RUN_TIMEOUT,
    })
    .map_err(|e| match e {
        RunError::Spawn(e) => format!("Failed to start Antigravity: {e}"),
        RunError::Wait(e) => format!("Antigravity wait failed: {e}"),
        RunError::Timeout => "Antigravity summarization timed out".to_string(),
    })?;

    let parsed = parse_stream_json(&out.stdout);
    let reported = matches!(&parsed, Err(e) if e.starts_with("Antigravity failed"));
    if out.success || parsed.is_ok() || reported {
        return parsed;
    }
    let stderr_snippet = cli::error_snippet(&out.stderr);
    let snippet = if !stderr_snippet.is_empty() {
        stderr_snippet
    } else {
        cli::error_snippet(&out.stdout)
    };
    Err(format!(
        "Antigravity run failed{}",
        if snippet.is_empty() {
            ".".to_string()
        } else {
            format!(": {snippet}")
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_models_with_spinner_ansi_and_dedup() {
        let stdout = "\u{1b}[?25l⠋ Fetching available models...\r⠙ Fetching available models...\r\u{1b}[2KAvailable models:\r\ngemini-2.5-pro    Gemini 2.5 Pro\r\n  gemini-2.5-flash   Gemini 2.5 Flash\ngemini-2.5-pro    duplicate\n--- separator ---\nclaude-sonnet-4.5/v1  Claude\n";
        let (models, err) = parse_models(stdout, "", true);
        assert_eq!(models, vec!["gemini-2.5-pro", "gemini-2.5-flash", "claude-sonnet-4.5/v1"]);
        assert_eq!(err, None);
    }

    #[test]
    fn captures_error_lines_from_models_output() {
        let (models, err) = parse_models(
            "⠋ Fetching...\rError: Please sign in first with `agy`.\n",
            "",
            false,
        );
        assert!(models.is_empty());
        assert_eq!(err.as_deref(), Some("Please sign in first with `agy`."));

        let (models, err) = parse_models("", "\u{1b}[31mError: token expired\u{1b}[0m\n", false);
        assert!(models.is_empty());
        assert_eq!(err.as_deref(), Some("token expired"));
    }

    #[test]
    fn parses_stream_json_result_and_fallback() {
        let nested = concat!(
            "{\"event\":\"init\",\"conversation_id\":\"conv-1\"}\n",
            "{\"event\":\"step_update\",\"step_update\":{\"state\":\"DONE\",\"text_delta\":\"hi\"}}\n",
            "{\"event\":\"result\",\"result\":{\"conversation_id\":\"conv-1\",\"status\":\"SUCCESS\",\"response\":\" # TL;DR\\nShipped. \"}}\n"
        );
        let reply = parse_stream_json(nested).unwrap();
        assert_eq!(reply.text, "# TL;DR\nShipped.");
        assert_eq!(reply.session_id.as_deref(), Some("conv-1"));

        let flat = r#"{"event":"result","status":"OK","response":"Flat reply.","conversation_id":"conv-flat"}"#;
        let reply = parse_stream_json(flat).unwrap();
        assert_eq!(reply.text, "Flat reply.");
        assert_eq!(reply.session_id.as_deref(), Some("conv-flat"));

        let fallback = r#"{"status":"OK","response":"Done.","conversation_id":"conv-2"}"#;
        let reply = parse_stream_json(fallback).unwrap();
        assert_eq!(reply.text, "Done.");
        assert_eq!(reply.session_id.as_deref(), Some("conv-2"));
    }

    #[test]
    fn reports_stream_json_errors_and_empty_replies() {
        let err = parse_stream_json(
            r#"{"event":"result","result":{"conversation_id":"conv-e","status":"ERROR","error":"Not signed in","response":""}}"#,
        )
        .unwrap_err();
        assert!(err.starts_with("Antigravity failed:"), "{err}");
        assert!(err.contains("Not signed in"), "{err}");

        let err = parse_stream_json(
            r#"{"event":"result","status":"ERROR","error":"Flat error","response":""}"#,
        )
        .unwrap_err();
        assert!(err.starts_with("Antigravity failed:"), "{err}");
        assert!(err.contains("Flat error"), "{err}");

        let err = parse_stream_json(r#"{"event":"result","result":{"status":"SUCCESS","response":"   "}}"#)
            .unwrap_err();
        assert!(err.contains("empty"), "{err}");

        assert!(parse_stream_json("not json").is_err());
    }
}
