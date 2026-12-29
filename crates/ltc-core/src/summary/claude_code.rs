use std::path::{Path, PathBuf};

use super::cli::{self, RunError, RunSpec};
use super::{AgentStatus, CliReply, CliRequest};

/// `--model` aliases the CLI resolves to the latest model of each family.
const MODEL_ALIASES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

pub(super) fn discover() -> Option<PathBuf> {
    cli::discover_binary(
        "CLAUDE_BIN",
        "claude",
        &[
            &[".claude", "local", "claude"],
            &[".local", "share", "mise", "shims", "claude"],
        ],
    )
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
        .and_then(|o| cli::first_line(&o.stdout));
    AgentStatus {
        available: true,
        binary_path: Some(bin.to_string_lossy().to_string()),
        version,
        server_url: None,
        models: MODEL_ALIASES.iter().map(|m| (*m).to_string()).collect(),
        error: None,
    }
}

/// Parse `--output-format json`: `{ result, session_id, is_error }`.
fn parse_result(stdout: &str) -> Result<CliReply, String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|_| "Claude Code returned an unexpected reply".to_string())?;
    let text = value
        .get("result")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if value.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false) {
        let snippet: String = text.chars().take(300).collect();
        return Err(format!(
            "Claude Code failed{}",
            if snippet.is_empty() {
                ".".to_string()
            } else {
                format!(": {snippet}")
            }
        ));
    }
    if text.is_empty() {
        return Err("Claude Code returned an empty reply".into());
    }
    let session_id = value
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(String::from);
    Ok(CliReply { text, session_id })
}

pub(super) fn run(bin: &Path, req: &CliRequest<'_>) -> Result<CliReply, String> {
    let model = req.model.trim();
    let out = cli::run_process(RunSpec {
        bin,
        args: &[
            "-p",
            req.instruction,
            "--model",
            model,
            "--output-format",
            "json",
            "--tools",
            "",
            "--strict-mcp-config",
            "--system-prompt",
            req.system,
            "-n",
            req.title,
        ],
        stdin: Some(req.transcript),
        current_dir: crate::models::home_dir(),
        // Launched from a Claude Code terminal, the CLI refuses to nest unless unset.
        env_remove: &["CLAUDECODE"],
        timeout: cli::RUN_TIMEOUT,
    })
    .map_err(|e| match e {
        RunError::Spawn(e) => format!("Failed to start Claude Code: {e}"),
        RunError::Wait(e) => format!("Claude Code wait failed: {e}"),
        RunError::Timeout => "Claude Code summarization timed out".to_string(),
    })?;

    // A failed run still prints its JSON result (with is_error) on stdout.
    let parsed = parse_result(&out.stdout);
    let reported = matches!(&parsed, Err(e) if e.starts_with("Claude Code failed"));
    if out.success || parsed.is_ok() || reported {
        return parsed;
    }
    let snippet = cli::error_snippet(&out.stderr);
    Err(format!(
        "Claude Code run failed{}",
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
    fn parses_success_with_session() {
        let out = r#"{"type":"result","subtype":"success","is_error":false,"result":" # Summary\nok ","session_id":"abc"}"#;
        let r = parse_result(out).expect("ok");
        assert_eq!(r.text, "# Summary\nok");
        assert_eq!(r.session_id.as_deref(), Some("abc"));
    }

    #[test]
    fn reports_errors_and_empty_replies() {
        let err = parse_result(r#"{"is_error":true,"result":"Not logged in"}"#).unwrap_err();
        assert!(err.contains("Not logged in"), "{err}");
        assert!(parse_result(r#"{"is_error":false,"result":""}"#).unwrap_err().contains("empty"));
        assert!(parse_result("garbage").is_err());
    }

    #[test]
    #[ignore]
    fn real_cli_smoke() {
        let bin = discover().expect("claude on PATH");
        let r = run(
            &bin,
            &CliRequest {
                model: "haiku",
                system: "Reply in Markdown with '# Summary' and '# Key points' sections.",
                instruction: "Summarize the meeting. Its transcript is attached below.",
                transcript: "Alice: the launch moves to Friday. Bob: I'll update the docs.",
                title: "Meeting summary: smoke test",
            },
        )
        .expect("summary");
        assert!(r.text.contains("Friday"), "{}", r.text);
        assert!(r.session_id.is_some());
    }
}
