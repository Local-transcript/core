//! Antigravity (`agy`) adapter for Agent Chat.
//!
//! Offers `look_*` tools via the zero-TCP-port Unix-socket MCP bridge
//! (`mcp::LookServer`) when `turn.look` is `Some`.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{look_tools, mcp, Account, Agent, Call, Detection, End, Reaction, Step, Turn};

const REQUIRED_OPTIONS: [&str; 5] = [
    "--input-format",
    "--output-format",
    "--disable-slash-commands",
    "--conversation",
    "--settings",
];

const CHECK_LIMIT: Duration = Duration::from_secs(10);
const DRAIN_GRACE: Duration = Duration::from_millis(500);
const EXIT_GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);
const MAX_LINE: u64 = 16 * 1024 * 1024;
const MAX_CHECK_OUTPUT: usize = 256 * 1024;

const HELP_URL: &str = "https://antigravity.google/docs/getting-started";
const NOT_FOUND: &str =
    "Antigravity was not found on this computer. Install it, sign in, then try again.";
const TOO_OLD: &str =
    "This version of Antigravity does not support the options required for chat. Update Antigravity, then try again.";
const CHECK_FAILED: &str =
    "Antigravity was found but did not answer a version check. Reinstall or update it.";

pub(crate) struct AntigravityAgent;

impl Agent for AntigravityAgent {
    fn id(&self) -> &'static str {
        "antigravity"
    }
    fn name(&self) -> &'static str {
        "Antigravity"
    }
    fn help_url(&self, _problem: Option<&str>) -> &'static str {
        HELP_URL
    }
    fn account(&self) -> Result<Account, String> {
        Ok(Account::default())
    }
    fn earlier_account(&self) -> Account {
        Account::default()
    }
    fn destination(&self) -> &'static str {
        "antigravity.google (via Antigravity)"
    }
    fn notice(&self) -> &'static str {
        "Messages go to Google through your own Antigravity account. Your meetings are not shared."
    }
    fn detect(&self) -> Detection {
        detect_at(find())
    }
    fn run(
        &self,
        turn: Turn,
        stop: Arc<AtomicBool>,
        on_step: &mut dyn FnMut(Step),
        act: &mut dyn FnMut(Call) -> Reaction,
    ) -> End {
        match find() {
            Some(bin) => run_at(&bin, turn, &stop, on_step, act),
            None => End::Failed(NOT_FOUND.into()),
        }
    }
    fn forget(&self, _chat_dir: &Path, _account: &Account) -> Result<(), String> {
        Ok(())
    }
}

fn find() -> Option<PathBuf> {
    match std::env::var_os("AGY_BIN") {
        Some(raw) => Some(PathBuf::from(raw)).filter(|p| p.is_file()),
        None => crate::summary::CliAgent::Antigravity.discover(),
    }
}

fn detect_at(bin: Option<PathBuf>) -> Detection {
    let problem = |found, version, problem, help: &str| Detection {
        found,
        version,
        usable: false,
        problem: Some(problem),
        help: Some(help.to_string()),
    };
    let Some(bin) = bin else {
        return problem(false, None, "not-found", NOT_FOUND);
    };
    let Some(version) = run_quick(&bin, &["--version"], CHECK_LIMIT)
        .filter(|(ok, _)| *ok)
        .and_then(|(_, out)| out.split_whitespace().next().map(|v| v.chars().take(40).collect::<String>()))
    else {
        return problem(true, None, "error", CHECK_FAILED);
    };
    match run_quick(&bin, &["--help"], CHECK_LIMIT) {
        Some((true, help)) => {
            if missing_options(&help).is_empty() {
                Detection { found: true, version: Some(version), usable: true, problem: None, help: None }
            } else {
                problem(true, Some(version), "too-old", TOO_OLD)
            }
        }
        _ => problem(true, Some(version), "error", CHECK_FAILED),
    }
}

fn missing_options(help: &str) -> Vec<&'static str> {
    let listed: Vec<&str> = help
        .lines()
        .filter(|l| l.len() - l.trim_start().len() <= 4 && l.trim_start().starts_with('-'))
        .map(|l| l.trim_start().split("  ").next().unwrap_or(""))
        .flat_map(|spec| spec.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')))
        .collect();
    REQUIRED_OPTIONS.into_iter().filter(|o| !listed.contains(o)).collect()
}

fn run_quick(bin: &Path, args: &[&str], limit: Duration) -> Option<(bool, String)> {
    let mut cmd = crate::proc::command(bin);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let read_out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_CHECK_OUTPUT as u64).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let read_err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(MAX_CHECK_OUTPUT as u64).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = read_out.join().unwrap_or_default();
    let err = read_err.join().unwrap_or_default();
    let combined = match (out.trim().is_empty(), err.trim().is_empty()) {
        (false, false) => format!("{out}\n{err}"),
        (false, true) => out,
        (true, false) => err,
        (true, true) => String::new(),
    };
    Some((status.success(), combined))
}

fn valid_session(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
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

fn mcp_settings_json(socket: &Path) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let cfg = json!({
        "mcpServers": {
            look_tools::SERVER: {
                "command": exe.to_string_lossy(),
                "args": ["--mcp-look", socket.to_string_lossy()],
            }
        }
    });
    Some(cfg.to_string())
}

#[derive(Default)]
struct StreamState {
    session_sent: bool,
    sent_text: bool,
    result: Option<Result<(), String>>,
}

impl StreamState {
    fn maybe_session(&mut self, v: &Value, on_step: &mut dyn FnMut(Step)) {
        if self.session_sent {
            return;
        }
        let cid = v
            .get("conversation_id")
            .or_else(|| v.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| valid_session(s));
        if let Some(id) = cid {
            self.session_sent = true;
            on_step(Step::Session(id.to_string()));
        }
    }

    fn handle_line(&mut self, line: &str, on_step: &mut dyn FnMut(Step)) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if !v.is_object() {
            return;
        }
        self.maybe_session(&v, on_step);
        if self.result.is_some() {
            return;
        }
        match v.get("event").and_then(Value::as_str) {
            Some("step_update") => {
                if let Some(delta) = v
                    .get("step_update")
                    .and_then(|s| s.get("text_delta"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.sent_text = true;
                    on_step(Step::Delta(delta.to_string()));
                }
            }
            Some("result") => {
                let res = v.get("result").filter(|r| r.is_object()).unwrap_or(&v);
                self.maybe_session(res, on_step);
                let status_err = res
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("error"));
                let err_msg = extract_error(res);
                if status_err || err_msg.is_some() {
                    let detail = err_msg.unwrap_or_else(|| "Antigravity could not finish the reply.".into());
                    self.result = Some(Err(format!("Antigravity failed: {detail}")));
                } else {
                    if !self.sent_text {
                        if let Some(resp) = res.get("response").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            self.sent_text = true;
                            on_step(Step::Delta(resp.to_string()));
                        }
                    }
                    self.result = Some(Ok(()));
                }
            }
            None if v.get("status").is_some() || v.get("response").is_some() => {
                let status_err = v
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("error"));
                let err_msg = extract_error(&v);
                if status_err || err_msg.is_some() {
                    let detail = err_msg.unwrap_or_else(|| "Antigravity could not finish the reply.".into());
                    self.result = Some(Err(format!("Antigravity failed: {detail}")));
                } else {
                    if !self.sent_text {
                        if let Some(resp) = v.get("response").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            self.sent_text = true;
                            on_step(Step::Delta(resp.to_string()));
                        }
                    }
                    self.result = Some(Ok(()));
                }
            }
            _ => {}
        }
    }
}

fn run_at(
    bin: &Path,
    turn: Turn,
    stop: &AtomicBool,
    on_step: &mut dyn FnMut(Step),
    act: &mut dyn FnMut(Call) -> Reaction,
) -> End {
    let stopped = || stop.load(Ordering::SeqCst);
    if stopped() {
        return End::Stopped;
    }
    if !turn.chat_dir.is_absolute() || !turn.chat_dir.is_dir() {
        return End::Failed("The folder of this chat is missing.".into());
    }
    if turn.session.as_deref().is_some_and(|s| !valid_session(s)) {
        return End::Failed("Antigravity no longer has this conversation. Start a new chat.".into());
    }

    let look_server = if turn.look.is_some() {
        mcp::LookServer::start(&turn.chat_dir)
    } else {
        None
    };

    let mut args = vec![
        "--disable-slash-commands".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
    ];
    if let Some(session) = &turn.session {
        args.push("--conversation".to_string());
        args.push(session.clone());
    }
    if let Some(server) = &look_server {
        if let Some(settings) = mcp_settings_json(server.socket_path()) {
            args.push("--settings".to_string());
            args.push(settings);
        }
    }

    let mut cmd = crate::proc::command(bin);
    cmd.args(&args)
        .current_dir(&turn.chat_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return End::Failed("Antigravity could not be started.".into());
    };

    let content = if turn.session.is_none() {
        let sys = turn.look.as_deref().unwrap_or(&turn.system_prompt);
        format!("{sys}\n\n{}", turn.text)
    } else {
        turn.text
    };
    let payload = format!(
        "{}\n",
        json!({ "event": "user", "message": { "content": content } })
    );
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(payload.as_bytes()).and_then(|()| stdin.flush());
        });
    }

    let (tx, lines) = mpsc::sync_channel::<String>(256);
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match (&mut reader).take(MAX_LINE).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    let mut state = StreamState::default();
    let mut ended: Option<End> = None;
    let mut exited_at: Option<Instant> = None;
    let mut result_at: Option<Instant> = None;
    let mut open = true;

    loop {
        if stopped() {
            if state.result.is_some() {
                break;
            }
            kill_and_wait(&mut child);
            return End::Stopped;
        }

        if let Some(server) = &look_server {
            while let Some((call, reply)) = server.try_recv() {
                let reaction = act(call);
                let abort = match &reaction {
                    Reaction::NotOurs => Some("Antigravity tried something other than this app's actions, so the reply was stopped.".to_string()),
                    Reaction::Stop(msg) => Some(msg.clone()),
                    Reaction::Answer { .. } => None,
                };
                let _ = reply.send(reaction);
                if let Some(msg) = abort {
                    ended = Some(End::Failed(msg));
                    break;
                }
            }
            if ended.is_some() {
                break;
            }
        }

        let mut idle = true;
        if open {
            match lines.recv_timeout(POLL) {
                Ok(line) => {
                    idle = false;
                    state.handle_line(&line, on_step);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => open = false,
            }
        } else {
            std::thread::sleep(POLL);
        }

        if state.result.is_some() {
            result_at.get_or_insert_with(Instant::now);
        }
        if exited_at.is_none() && !matches!(child.try_wait(), Ok(None)) {
            exited_at = Some(Instant::now());
        }
        if let Some(at) = exited_at {
            if !open || (idle && at.elapsed() >= DRAIN_GRACE) || at.elapsed() >= EXIT_GRACE {
                break;
            }
        }
        if result_at.is_some_and(|at| at.elapsed() >= EXIT_GRACE) {
            break;
        }
        if !open && state.result.is_none() && exited_at.is_none() {
            break;
        }
    }

    kill_and_wait(&mut child);
    drop(look_server);

    if let Some(end) = ended {
        return end;
    }
    match state.result {
        Some(Ok(())) => End::Done,
        Some(Err(msg)) => End::Failed(msg),
        None => End::Failed("Antigravity could not finish the reply.".into()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    use super::*;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn detect_checks_version_and_required_options() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ok = write_script(
            dir.path(),
            "agy-ok",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"1.2.3\"; exit 0; fi\ncat <<'EOF'\n  --input-format   format\n  --output-format  format\n  --disable-slash-commands  disable\n  --conversation   id\n  --settings       json\nEOF\n",
        );
        std::env::set_var("AGY_BIN", &ok);
        let d = AntigravityAgent.detect();
        assert!(d.found && d.usable);
        assert_eq!(d.version.as_deref(), Some("1.2.3"));

        let old = write_script(
            dir.path(),
            "agy-old",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"0.1.0\"; exit 0; fi\necho \"  --input-format  format\"\n",
        );
        std::env::set_var("AGY_BIN", &old);
        let d = AntigravityAgent.detect();
        assert!(d.found && !d.usable);
        assert_eq!(d.problem, Some("too-old"));

        std::env::set_var("AGY_BIN", dir.path().join("missing"));
        let d = AntigravityAgent.detect();
        assert!(!d.found && !d.usable);
        assert_eq!(d.problem, Some("not-found"));
        std::env::remove_var("AGY_BIN");
    }

    #[test]
    fn run_streams_deltas_and_session() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            "agy-stream",
            "#!/bin/sh\ncat >/dev/null\necho '{\"event\":\"init\",\"conversation_id\":\"conv-abc\"}'\necho '{\"event\":\"step_update\",\"step_update\":{\"text_delta\":\"Hello \"}}'\necho '{\"event\":\"step_update\",\"step_update\":{\"text_delta\":\"world!\"}}'\necho '{\"event\":\"result\",\"result\":{\"conversation_id\":\"conv-abc\",\"status\":\"SUCCESS\",\"response\":\"Hello world!\"}}'\n",
        );
        std::env::set_var("AGY_BIN", &script);
        let turn = Turn {
            chat_dir: dir.path().to_path_buf(),
            text: "hi".into(),
            system_prompt: "sys".into(),
            session: None,
            account: Account::default(),
            look: None,
        };
        let mut steps = Vec::new();
        let end = AntigravityAgent.run(
            turn,
            Arc::new(AtomicBool::new(false)),
            &mut |s| steps.push(s),
            &mut |_| Reaction::NotOurs,
        );
        std::env::remove_var("AGY_BIN");
        assert_eq!(end, End::Done);
        assert_eq!(
            steps,
            vec![
                Step::Session("conv-abc".into()),
                Step::Delta("Hello ".into()),
                Step::Delta("world!".into()),
            ]
        );
    }

    #[test]
    fn run_falls_back_to_final_response_and_handles_stop() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let fallback = write_script(
            dir.path(),
            "agy-fallback",
            "#!/bin/sh\ncat >/dev/null\necho '{\"event\":\"result\",\"result\":{\"conversation_id\":\"c1\",\"status\":\"SUCCESS\",\"response\":\"Full reply\"}}'\n",
        );
        std::env::set_var("AGY_BIN", &fallback);
        let turn = Turn {
            chat_dir: dir.path().to_path_buf(),
            text: "hi".into(),
            system_prompt: "sys".into(),
            session: None,
            account: Account::default(),
            look: None,
        };
        let mut steps = Vec::new();
        let end = AntigravityAgent.run(
            turn,
            Arc::new(AtomicBool::new(false)),
            &mut |s| steps.push(s),
            &mut |_| Reaction::NotOurs,
        );
        assert_eq!(end, End::Done);
        assert_eq!(steps, vec![Step::Session("c1".into()), Step::Delta("Full reply".into())]);

        let sleeper = write_script(dir.path(), "agy-sleep", "#!/bin/sh\nsleep 10\n");
        std::env::set_var("AGY_BIN", &sleeper);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            stop_clone.store(true, Ordering::SeqCst);
        });
        let turn = Turn {
            chat_dir: dir.path().to_path_buf(),
            text: "hi".into(),
            system_prompt: "sys".into(),
            session: None,
            account: Account::default(),
            look: None,
        };
        let started = Instant::now();
        let end = AntigravityAgent.run(turn, stop, &mut |_| {}, &mut |_| Reaction::NotOurs);
        std::env::remove_var("AGY_BIN");
        assert_eq!(end, End::Stopped);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
