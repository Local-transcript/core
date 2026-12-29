//! Codex (`codex`) adapter for Agent Chat.
//!
//! Offers `look_*` tools via the zero-TCP-port Unix-socket MCP bridge
//! (`mcp::LookServer`) when `turn.look` is `Some`.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{look_tools, mcp, Account, Agent, Call, Detection, End, Reaction, Step, Turn};

const REQUIRED_OPTIONS: [&str; 3] = ["--sandbox", "--skip-git-repo-check", "--json"];

const CHECK_LIMIT: Duration = Duration::from_secs(10);
const DRAIN_GRACE: Duration = Duration::from_millis(500);
const EXIT_GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);
const MAX_LINE: u64 = 16 * 1024 * 1024;
const MAX_CHECK_OUTPUT: usize = 256 * 1024;

const HELP_URL: &str = "https://github.com/openai/codex";
const NOT_FOUND: &str =
    "Codex was not found on this computer. Install it, sign in, then try again.";
const TOO_OLD: &str =
    "This version of Codex does not support the options required for chat. Update Codex, then try again.";
const CHECK_FAILED: &str =
    "Codex was found but did not answer a version check. Reinstall or update it.";

pub(crate) struct CodexAgent;

impl Agent for CodexAgent {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn name(&self) -> &'static str {
        "Codex"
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
        "api.openai.com (via Codex)"
    }
    fn notice(&self) -> &'static str {
        "Messages go to OpenAI through your own Codex account. Your meetings are not shared."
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
    match std::env::var_os("CODEX_BIN") {
        Some(raw) => Some(PathBuf::from(raw)).filter(|p| p.is_file()),
        None => crate::summary::CliAgent::Codex.discover(),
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
        .and_then(|(_, out)| out.split_whitespace().last().map(|v| v.chars().take(40).collect::<String>()))
    else {
        return problem(true, None, "error", CHECK_FAILED);
    };
    match run_quick(&bin, &["exec", "--help"], CHECK_LIMIT) {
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
        .filter(|l| l.len() - l.trim_start().len() <= 8 && l.trim_start().starts_with('-'))
        .map(|l| l.trim_start().split("  ").next().unwrap_or(""))
        .flat_map(|spec| spec.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')))
        .collect();
    REQUIRED_OPTIONS.into_iter().filter(|o| !listed.contains(o)).collect()
}

fn run_quick(bin: &Path, args: &[&str], limit: Duration) -> Option<(bool, String)> {
    let mut cmd = crate::proc::command(bin);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_CHECK_OUTPUT as u64).read_to_end(&mut buf);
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
    let out = reader.join().unwrap_or_default();
    Some((status.success(), out))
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

fn toml_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

#[derive(Default)]
struct StreamState {
    session_sent: bool,
    sent_text: bool,
    failed: Option<String>,
    error_msg: Option<String>,
    completed: bool,
}

impl StreamState {
    fn handle_line(&mut self, line: &str, on_step: &mut dyn FnMut(Step)) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let Some(kind) = v.get("type").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "thread.started" => {
                if !self.session_sent {
                    if let Some(tid) = v
                        .get("thread_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| valid_session(s))
                    {
                        self.session_sent = true;
                        on_step(Step::Session(tid.to_string()));
                    }
                }
            }
            "item.completed" => {
                let item = &v["item"];
                if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                    if let Some(text) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if self.sent_text {
                            on_step(Step::Delta("\n\n".to_string()));
                        }
                        self.sent_text = true;
                        on_step(Step::Delta(text.to_string()));
                    }
                }
            }
            "turn.completed" => {
                self.completed = true;
            }
            "turn.failed" => {
                let msg = v
                    .get("error")
                    .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
                    .or_else(|| v.get("message").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("turn failed");
                self.failed = Some(format!("Codex failed: {msg}"));
            }
            "error" => {
                let msg = v
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("error").and_then(|e| e.get("message")).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown error");
                self.error_msg = Some(format!("Codex failed: {msg}"));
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
        return End::Failed("Codex no longer has this conversation. Start a new chat.".into());
    }

    let look_server = if turn.look.is_some() {
        mcp::LookServer::start(&turn.chat_dir)
    } else {
        None
    };

    let mut args = vec!["exec".to_string()];
    if let Some(session) = &turn.session {
        args.push("resume".to_string());
        args.push(session.clone());
    }
    if let Some(server) = &look_server {
        if let Ok(exe) = std::env::current_exe() {
            let prefix = format!("mcp_servers.{}", look_tools::SERVER);
            args.push("-c".to_string());
            args.push(format!("{prefix}.command={}", toml_string(&exe.to_string_lossy())));
            args.push("-c".to_string());
            args.push(format!(
                "{prefix}.args=[\"--mcp-look\",{}]",
                toml_string(&server.socket_path().to_string_lossy())
            ));
        }
    }
    args.extend([
        "--sandbox".to_string(),
        "read-only".to_string(),
        "--skip-git-repo-check".to_string(),
        "--color".to_string(),
        "never".to_string(),
        "--json".to_string(),
        "-".to_string(),
    ]);

    let mut cmd = crate::proc::command(bin);
    cmd.args(&args)
        .current_dir(&turn.chat_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return End::Failed("Codex could not be started.".into());
    };

    let prompt = if turn.session.is_none() {
        let sys = turn.look.as_deref().unwrap_or(&turn.system_prompt);
        format!("{sys}\n\n{}", turn.text)
    } else {
        turn.text
    };
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes()).and_then(|()| stdin.flush());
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
    let mut open = true;

    loop {
        if stopped() {
            if state.completed || state.failed.is_some() {
                break;
            }
            kill_and_wait(&mut child);
            return End::Stopped;
        }

        if let Some(server) = &look_server {
            while let Some((call, reply)) = server.try_recv() {
                let reaction = act(call);
                let abort = match &reaction {
                    Reaction::NotOurs => Some("Codex tried something other than this app's actions, so the reply was stopped.".to_string()),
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

        if exited_at.is_none() && !matches!(child.try_wait(), Ok(None)) {
            exited_at = Some(Instant::now());
        }
        if let Some(at) = exited_at {
            if !open || (idle && at.elapsed() >= DRAIN_GRACE) || at.elapsed() >= EXIT_GRACE {
                break;
            }
        }
        if !open && exited_at.is_none() && state.completed {
            break;
        }
    }

    kill_and_wait(&mut child);
    drop(look_server);

    if let Some(end) = ended {
        return end;
    }
    if let Some(msg) = state.failed {
        return End::Failed(msg);
    }
    if state.sent_text {
        return End::Done;
    }
    if let Some(msg) = state.error_msg {
        return End::Failed(msg);
    }
    if state.completed {
        return End::Done;
    }
    End::Failed("Codex could not finish the reply.".into())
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
    fn detect_checks_version_and_exec_help() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ok = write_script(
            dir.path(),
            "codex-ok",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"codex-cli 0.42.0\"; exit 0; fi\ncat <<'EOF'\n      --sandbox              sandbox mode\n      --skip-git-repo-check  skip git\n      --json                 output jsonl\nEOF\n",
        );
        std::env::set_var("CODEX_BIN", &ok);
        let d = CodexAgent.detect();
        assert!(d.found && d.usable);
        assert_eq!(d.version.as_deref(), Some("0.42.0"));

        let old = write_script(
            dir.path(),
            "codex-old",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"codex-cli 0.1.0\"; exit 0; fi\necho \"  --sandbox  sandbox\"\n",
        );
        std::env::set_var("CODEX_BIN", &old);
        let d = CodexAgent.detect();
        assert!(d.found && !d.usable);
        assert_eq!(d.problem, Some("too-old"));

        std::env::set_var("CODEX_BIN", dir.path().join("missing"));
        let d = CodexAgent.detect();
        assert!(!d.found && !d.usable);
        assert_eq!(d.problem, Some("not-found"));
        std::env::remove_var("CODEX_BIN");
    }

    #[test]
    fn run_streams_thread_and_messages_and_handles_failure() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            "codex-ok-run",
            "#!/bin/sh\ncat >/dev/null\necho '{\"type\":\"thread.started\",\"thread_id\":\"th-9\"}'\necho '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Part one.\"}}'\necho '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Part two.\"}}'\necho '{\"type\":\"turn.completed\"}'\n",
        );
        std::env::set_var("CODEX_BIN", &script);
        let turn = Turn {
            chat_dir: dir.path().to_path_buf(),
            text: "hi".into(),
            system_prompt: "sys".into(),
            session: None,
            account: Account::default(),
            look: None,
        };
        let mut steps = Vec::new();
        let end = CodexAgent.run(
            turn,
            Arc::new(AtomicBool::new(false)),
            &mut |s| steps.push(s),
            &mut |_| Reaction::NotOurs,
        );
        assert_eq!(end, End::Done);
        assert_eq!(
            steps,
            vec![
                Step::Session("th-9".into()),
                Step::Delta("Part one.".into()),
                Step::Delta("\n\n".into()),
                Step::Delta("Part two.".into()),
            ]
        );

        let fail_script = write_script(
            dir.path(),
            "codex-fail-run",
            "#!/bin/sh\ncat >/dev/null\necho '{\"type\":\"turn.failed\",\"error\":{\"message\":\"Quota exceeded\"}}'\n",
        );
        std::env::set_var("CODEX_BIN", &fail_script);
        let turn = Turn {
            chat_dir: dir.path().to_path_buf(),
            text: "hi".into(),
            system_prompt: "sys".into(),
            session: None,
            account: Account::default(),
            look: None,
        };
        let end = CodexAgent.run(turn, Arc::new(AtomicBool::new(false)), &mut |_| {}, &mut |_| Reaction::NotOurs);
        std::env::remove_var("CODEX_BIN");
        assert_eq!(end, End::Failed("Codex failed: Quota exceeded".into()));
    }

    #[test]
    fn run_honors_stop_signal() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let sleeper = write_script(dir.path(), "codex-sleep", "#!/bin/sh\nsleep 10\n");
        std::env::set_var("CODEX_BIN", &sleeper);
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
        let end = CodexAgent.run(turn, stop, &mut |_| {}, &mut |_| Reaction::NotOurs);
        std::env::remove_var("CODEX_BIN");
        assert_eq!(end, End::Stopped);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
