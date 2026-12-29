use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::cli::{self, RunError, RunSpec};
use super::{AgentStatus, CliReply, CliRequest};

pub(super) fn discover() -> Option<PathBuf> {
    cli::discover_binary(
        "CODEX_BIN",
        "codex",
        &[&[".local", "bin", "codex"], &[".codex", "bin", "codex"]],
    )
}

fn models_cache_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("models_cache.json"));
    }
    crate::models::home_dir().map(|h| h.join(".codex").join("models_cache.json"))
}

fn read_models_cache() -> Option<Vec<String>> {
    let path = models_cache_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    parse_models_json(&raw).ok().filter(|m| !m.is_empty())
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

    let mut probe_err: Option<String> = None;
    let probed = match cli::probe_output(&bin, &["debug", "models"]) {
        Ok(out) if out.success => parse_models_json(&out.stdout).ok().filter(|m| !m.is_empty()),
        Ok(out) => {
            let snippet = cli::error_snippet(&out.stderr);
            if !snippet.is_empty() {
                probe_err = Some(snippet);
            }
            None
        }
        Err(RunError::Timeout) => {
            probe_err = Some("Timed out listing Codex models.".into());
            None
        }
        Err(RunError::Spawn(e)) | Err(RunError::Wait(e)) => {
            probe_err = Some(format!("Failed to list Codex models: {e}"));
            None
        }
    };

    let (models, error) = match probed.or_else(read_models_cache) {
        Some(models) => (models, None),
        None => (Vec::new(), probe_err),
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

fn parse_models_json(raw: &str) -> Result<Vec<String>, String> {
    let root: Value =
        serde_json::from_str(raw.trim()).map_err(|e| format!("Invalid Codex models JSON: {e}"))?;
    let list = root
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "Codex models JSON missing `models` array".to_string())?;

    let mut entries: Vec<(i64, String)> = Vec::new();
    for item in list {
        let visible = match item.get("visibility") {
            None | Some(Value::Null) => true,
            Some(Value::String(v)) => v == "list",
            _ => false,
        };
        if !visible {
            continue;
        }
        let Some(slug) = item
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let priority = item
            .get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        entries.push((priority, slug.to_string()));
    }

    entries.sort_by_key(|(priority, _)| *priority);

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for (_, slug) in entries {
        if seen.insert(slug.clone()) {
            out.push(slug);
        }
    }
    Ok(out)
}

fn parse_jsonl(stdout: &str) -> Result<CliReply, String> {
    let mut session_id: Option<String> = None;
    let mut messages: Vec<String> = Vec::new();
    let mut turn_failed: Option<String> = None;
    let mut error_msg: Option<String> = None;
    let mut saw_event = false;

    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(kind) = v.get("type").and_then(Value::as_str) else {
            continue;
        };
        saw_event = true;
        match kind {
            "thread.started" => {
                if let Some(tid) = v
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    session_id = Some(tid.to_string());
                }
            }
            "item.completed" => {
                let item = &v["item"];
                if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                    if let Some(text) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        messages.push(text.to_string());
                    }
                }
            }
            "turn.failed" => {
                let msg = v
                    .get("error")
                    .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
                    .or_else(|| v.get("message").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("turn failed");
                turn_failed = Some(msg.to_string());
            }
            "error" => {
                let msg = v
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("error").and_then(|e| e.get("message")).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown error");
                error_msg = Some(msg.to_string());
            }
            _ => {}
        }
    }

    if let Some(err) = turn_failed {
        let snippet = cli::error_snippet(&err);
        return Err(format!(
            "Codex failed{}",
            if snippet.is_empty() {
                ".".to_string()
            } else {
                format!(": {snippet}")
            }
        ));
    }

    if !messages.is_empty() {
        return Ok(CliReply {
            text: messages.join("\n\n"),
            session_id,
        });
    }

    if let Some(err) = error_msg {
        let snippet = cli::error_snippet(&err);
        return Err(format!(
            "Codex failed{}",
            if snippet.is_empty() {
                ".".to_string()
            } else {
                format!(": {snippet}")
            }
        ));
    }

    if !saw_event {
        return Err("Codex returned an unexpected reply".into());
    }
    Err("Codex returned an empty reply".into())
}

pub(super) fn run(bin: &Path, req: &CliRequest<'_>) -> Result<CliReply, String> {
    let model = req.model.trim();
    let stdin = format!(
        "{}\n\n{}\n\n{}\n\nAnswer directly using only the provided text. Do not run commands or read files.",
        req.system, req.instruction, req.transcript
    );

    let out = cli::run_process(RunSpec {
        bin,
        args: &[
            "exec",
            "--model",
            model,
            "--sandbox",
            "read-only",
            "--skip-git-repo-check",
            "--color",
            "never",
            "--json",
            "-",
        ],
        stdin: Some(&stdin),
        current_dir: crate::models::home_dir(),
        env_remove: &[],
        timeout: cli::RUN_TIMEOUT,
    })
    .map_err(|e| match e {
        RunError::Spawn(e) => format!("Failed to start Codex: {e}"),
        RunError::Wait(e) => format!("Codex wait failed: {e}"),
        RunError::Timeout => "Codex summarization timed out".to_string(),
    })?;

    let parsed = parse_jsonl(&out.stdout);
    let reported = matches!(&parsed, Err(e) if e.starts_with("Codex failed"));
    if out.success || parsed.is_ok() || reported {
        return parsed;
    }
    let snippet = cli::error_snippet(&out.stderr);
    Err(format!(
        "Codex run failed{}",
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
    fn parses_models_json_filtered_sorted_and_deduped() {
        let raw = r#"{
            "models": [
                {"slug": "gpt-5-mini", "visibility": "list", "priority": 20},
                {"slug": "internal-only", "visibility": "hidden", "priority": 1},
                {"slug": "gpt-5.4", "priority": 10},
                {"slug": "gpt-5.4", "visibility": "list", "priority": 30},
                {"slug": "o3", "visibility": "list"}
            ]
        }"#;
        let models = parse_models_json(raw).unwrap();
        assert_eq!(models, vec!["gpt-5.4", "gpt-5-mini", "o3"]);
    }

    #[test]
    fn parses_jsonl_messages_and_thread_id() {
        let jsonl = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"th-42\"}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"1\",\"type\":\"reasoning\",\"text\":\"thinking\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"2\",\"type\":\"agent_message\",\"text\":\"First part.\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"3\",\"type\":\"agent_message\",\"text\":\"Second part.\"}}\n",
            "{\"type\":\"turn.completed\"}\n"
        );
        let reply = parse_jsonl(jsonl).unwrap();
        assert_eq!(reply.text, "First part.\n\nSecond part.");
        assert_eq!(reply.session_id.as_deref(), Some("th-42"));
    }

    #[test]
    fn reports_jsonl_turn_failed_and_error_events() {
        let failed = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"th-1\"}\n",
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"Quota exceeded\"}}\n"
        );
        let err = parse_jsonl(failed).unwrap_err();
        assert!(err.starts_with("Codex failed:"), "{err}");
        assert!(err.contains("Quota exceeded"), "{err}");

        let top_err = "{\"type\":\"error\",\"message\":\"Not logged in\"}\n";
        let err = parse_jsonl(top_err).unwrap_err();
        assert!(err.contains("Not logged in"), "{err}");

        let empty = "{\"type\":\"thread.started\",\"thread_id\":\"th-2\"}\n{\"type\":\"turn.completed\"}\n";
        assert!(parse_jsonl(empty).unwrap_err().contains("empty"));

        assert!(parse_jsonl("garbage").is_err());
    }
}
