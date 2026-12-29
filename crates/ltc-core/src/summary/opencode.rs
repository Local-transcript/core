use std::path::{Path, PathBuf};

use super::cli::{self, RunError, RunSpec, TempTranscript};
use super::{AgentStatus, CliReply, CliRequest};

pub(super) fn discover() -> Option<PathBuf> {
    cli::discover_binary("OPENCODE_BIN", "opencode", &[&[".opencode", "bin", "opencode"]])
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
    let server_url = cli::probe_output(&bin, &["service", "status"])
        .ok()
        .filter(|o| o.success)
        .and_then(|o| cli::first_line(&o.stdout));
    let models = cli::probe_output(&bin, &["models"])
        .ok()
        .filter(|o| o.success)
        .map(|o| {
            o.stdout
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();
    AgentStatus {
        available: true,
        binary_path: Some(bin.to_string_lossy().to_string()),
        version,
        server_url,
        models,
        error: None,
    }
}

pub(super) fn run(bin: &Path, req: &CliRequest<'_>) -> Result<CliReply, String> {
    let model = req.model.trim();
    let tmp = TempTranscript::create("opencode", req.transcript)?;
    let file_arg = tmp.path().to_string_lossy().to_string();
    let message = format!(
        "{}\n\n{}\n\nAnswer directly. Do not call any tools; use only the attached transcript.",
        req.system, req.instruction
    );

    let result = cli::run_process(RunSpec {
        bin,
        args: &[
            "run",
            "--model",
            model,
            "--file",
            file_arg.as_str(),
            "--title",
            "Meeting summary",
            message.as_str(),
        ],
        stdin: None,
        current_dir: None,
        env_remove: &[],
        timeout: cli::RUN_TIMEOUT,
    });
    // Keep the temp transcript alive until the child has exited and been reaped.
    drop(tmp);

    let out = result.map_err(|e| match e {
        RunError::Spawn(e) => format!("Failed to start OpenCode: {e}"),
        RunError::Wait(e) => format!("OpenCode wait failed: {e}"),
        RunError::Timeout => "OpenCode summarization timed out".to_string(),
    })?;

    if !out.success {
        let snippet = cli::error_snippet(&out.stderr);
        return Err(format!(
            "OpenCode run failed{}",
            if snippet.is_empty() {
                ".".to_string()
            } else {
                format!(": {snippet}")
            }
        ));
    }
    let text = cli::strip_ansi(&out.stdout).trim().to_string();
    if text.is_empty() {
        return Err("OpenCode returned an empty reply".into());
    }
    Ok(CliReply {
        text,
        session_id: None,
    })
}
