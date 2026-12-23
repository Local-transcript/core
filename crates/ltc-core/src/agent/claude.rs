//! Claude Code, run headless with every tool off. (Part A.)
//!
//! Two locks: the command line turns everything off ([`run_args`]), and the
//! stream's start message must confirm that no tool and no MCP server is there.
//! The program is never run with fewer restrictions: an install that lacks one
//! of them is refused.
//!
//! Claude Code's own files can still add an `env` block past all of this: while
//! one is there, no reply is started ([`files`]).

mod files;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Agent, Detection, End, Step, Turn};

/// Every option the restricted session needs; `--help` must list them all.
const REQUIRED_OPTIONS: [&str; 13] = [
    "--restricted",
    "--tools",
    "--strict-mcp-config",
    "--disable-slash-commands",
    "--setting-sources",
    "--permission-mode",
    "--permission-prompts",
    "--no-chrome",
    "--system-prompt",
    "--output-format",
    "--include-partial-messages",
    "--verbose",
    "--resume",
];

const CHECK_LIMIT: Duration = Duration::from_secs(10);
const PURGE_LIMIT: Duration = Duration::from_secs(30);
/// After the result, how long the program gets to save its session and exit.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// After the program exited, how long to read what is still in the pipe.
const DRAIN_GRACE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(20);
const MAX_LINE: u64 = 16 * 1024 * 1024;
const MAX_CHECK_OUTPUT: usize = 256 * 1024;
const MAX_STDERR: usize = 8 * 1024;

const NOT_FOUND: &str =
    "Claude Code was not found on this computer. Install it, sign in, then try again.";
const TOO_OLD: &str =
    "This version of Claude Code cannot be restricted to chat only. Update Claude Code, then try again.";
const CHECK_FAILED: &str =
    "Claude Code was found but did not answer a version check. Reinstall or update it.";

pub(crate) struct ClaudeCode;

impl Agent for ClaudeCode {
    fn id(&self) -> &'static str {
        "claude-code"
    }
    fn name(&self) -> &'static str {
        "Claude Code"
    }
    fn help_url(&self) -> &'static str {
        "https://code.claude.com/docs/en/setup"
    }
    fn destination(&self) -> &'static str {
        "api.anthropic.com (via Claude Code)"
    }
    fn notice(&self) -> &'static str {
        "Messages go to Anthropic through your own Claude account. Claude Code adds basic details such as the folder path, system version, date, a device id and a note identifying your account. If a company manages Claude Code, its rules still apply and it can see messages. Your meetings are not shared."
    }
    fn detect(&self) -> Detection {
        detect_at(find(), &Setup::real())
    }
    fn run(&self, turn: Turn, stop: Arc<AtomicBool>, on_step: &mut dyn FnMut(Step)) -> End {
        match find() {
            Some(bin) => run_at(&bin, &Setup::real(), turn, &stop, on_step),
            None => End::Failed(NOT_FOUND.into()),
        }
    }
    fn forget(&self, chat_dir: &Path) -> Result<(), String> {
        forget_at(find(), chat_dir)
    }
}

/// What a reply process will see: its variables, and the company rules folder.
struct Setup {
    env: BTreeMap<OsString, OsString>,
    company: PathBuf,
}

impl Setup {
    /// Only tests build another one.
    fn real() -> Self {
        Self { env: child_env(), company: files::COMPANY_DIR.into() }
    }

    fn blocked(&self) -> Option<files::Blocked> {
        files::check(&self.env, &self.company)
    }
}

// ---------------------------------------------------------------- find, check

fn find() -> Option<PathBuf> {
    choose(std::env::var_os("CLAUDE_BIN"), || {
        crate::summary::claude_code::find_claude().map(runnable)
    })
}

/// `CLAUDE_BIN`, when set, is the only answer: no fallback.
fn choose(env: Option<OsString>, search: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    match env {
        Some(raw) => Some(PathBuf::from(raw)).filter(|p| p.is_file()),
        None => search(),
    }
}

/// npm on Windows puts a shell script without extension next to `claude.cmd`;
/// only the latter can be started.
fn runnable(path: PathBuf) -> PathBuf {
    if cfg!(windows) && path.extension().is_none() {
        for ext in ["exe", "cmd"] {
            let other = path.with_extension(ext);
            if other.is_file() {
                return other;
            }
        }
    }
    path
}

/// Version and help checks, then a fresh look at [`files`].
fn detect_at(bin: Option<PathBuf>, setup: &Setup) -> Detection {
    let mut detection = detect_program(bin);
    if detection.usable {
        if let Some(blocked) = setup.blocked() {
            detection.usable = false;
            detection.problem = Some(blocked.problem);
            detection.help = Some(blocked.help);
        }
    }
    detection
}

fn detect_program(bin: Option<PathBuf>) -> Detection {
    let problem = |found, version, problem, help: &str| Detection {
        found,
        version,
        usable: false,
        problem: Some(problem),
        help: Some(help.to_string()),
    };
    let Some(bin) = bin else { return problem(false, None, "not-found", NOT_FOUND) };
    let Some(version) = version_of(&bin) else {
        return problem(true, None, "error", CHECK_FAILED);
    };
    match quick(&bin, &["--help"], CHECK_LIMIT) {
        Some(help) if help.success => {
            if missing_options(&help.stdout).is_empty() {
                Detection { found: true, version: Some(version), usable: true, problem: None, help: None }
            } else {
                problem(true, Some(version), "too-old", TOO_OLD)
            }
        }
        _ => problem(true, Some(version), "error", CHECK_FAILED),
    }
}

/// `2.1.337 (Claude Code)` -> `2.1.337`.
fn version_of(bin: &Path) -> Option<String> {
    let out = quick(bin, &["--version"], CHECK_LIMIT).filter(|o| o.success)?;
    out.stdout.split_whitespace().next().map(|v| v.chars().take(40).collect())
}

/// Required options that `--help` does not list. Only the option column counts:
/// an option merely mentioned in another one's description is not there.
fn missing_options(help: &str) -> Vec<&'static str> {
    let listed: Vec<&str> = help
        .lines()
        .filter(|l| l.len() - l.trim_start().len() <= 4 && l.trim_start().starts_with('-'))
        .map(|l| l.trim_start().split("  ").next().unwrap_or(""))
        .flat_map(|spec| spec.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')))
        .collect();
    REQUIRED_OPTIONS.into_iter().filter(|o| !listed.contains(o)).collect()
}

// ------------------------------------------------------------------ one reply

/// The proven restriction set (proof.md). Never fewer, never a bypass option.
fn run_args(system_prompt: &str, session: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--restricted",
        "--tools",
        "",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--setting-sources",
        "",
        "--permission-mode",
        "dontAsk",
        "--permission-prompts",
        "none",
        "--no-chrome",
        "--system-prompt",
        system_prompt,
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--verbose",
    ]
    .map(String::from)
    .into();
    if let Some(id) = session {
        args.extend(["--resume".to_string(), id.to_string()]);
    }
    args
}

/// A session id is passed as an argument: it must not look like anything else.
fn valid_session(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Failure {
    /// The start message did not confirm "no tools, no MCP servers".
    Unrestricted,
    OutOfOrder,
    NotSignedIn,
    Limit,
    SessionGone,
    /// The reply had a part that is not text or thinking, such as a tool use.
    NotText,
    Other,
}

impl Failure {
    fn sentence(self, version: &str) -> String {
        match self {
            Failure::Unrestricted => format!(
                "Claude Code (version {version}) did not confirm that all its tools are off, so it was stopped."
            ),
            Failure::OutOfOrder => {
                format!("Claude Code (version {version}) sent a reply that could not be understood.")
            }
            Failure::NotSignedIn => {
                "Claude Code is not signed in. Run `claude` in a terminal, sign in, then try again.".into()
            }
            Failure::Limit => "Your Claude usage limit is reached. Try again later.".into(),
            Failure::SessionGone => {
                "Claude Code no longer has this conversation. Start a new chat.".into()
            }
            Failure::NotText => format!(
                "Claude Code (version {version}) used something other than text, such as a web search, so the reply was stopped."
            ),
            Failure::Other => format!("Claude Code (version {version}) could not finish the reply."),
        }
    }
}

/// Sort the program's own error text. The text itself is never shown: it could
/// repeat what the user wrote.
fn classify(text: &str) -> Failure {
    let text = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has(&["not logged in", "/login", "authentication_error", "invalid api key", "oauth token"]) {
        Failure::NotSignedIn
    } else if has(&["usage limit", "rate limit", "rate_limit", "hit your limit"]) {
        Failure::Limit
    } else if has(&["no conversation found"]) {
        Failure::SessionGone
    } else {
        Failure::Other
    }
}

/// What the stream said so far.
#[derive(Default)]
struct Stream {
    accepted: bool,
    session_sent: bool,
    /// From the start message, kept back until there is something to continue.
    session_id: Option<String>,
    sent_text: bool,
    limited: bool,
    version: Option<String>,
    /// Set by the `result` message.
    result: Option<Result<(), Failure>>,
}

impl Stream {
    /// One line of `stream-json`. `Err` = stop the program now.
    fn line(&mut self, line: &str, on_step: &mut dyn FnMut(Step)) -> Result<(), Failure> {
        // Lines that are not understood are skipped; without a result the
        // reply fails anyway.
        let Ok(msg) = serde_json::from_str::<Value>(line) else { return Ok(()) };
        if !text_only(&msg) {
            return Err(Failure::NotText);
        }
        if self.result.is_some() {
            return Ok(());
        }
        match msg["type"].as_str() {
            Some("system") if msg["subtype"] == "init" => {
                self.version = msg["claude_code_version"]
                    .as_str()
                    .map(|v| v.chars().take(40).collect())
                    .or(self.version.take());
                let empty = |key: &str| msg[key].as_array().is_some_and(Vec::is_empty);
                if !(empty("tools") && empty("mcp_servers")) {
                    self.accepted = false;
                    return Err(Failure::Unrestricted);
                }
                self.accepted = true;
                // Not reported yet: a program stopped this early has saved
                // nothing, and resuming it would fail for good.
                self.session_id = msg["session_id"].as_str().map(str::to_string);
            }
            Some("stream_event") => {
                let event = &msg["event"];
                if event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta" {
                    if let Some(text) = event["delta"]["text"].as_str().filter(|t| !t.is_empty()) {
                        if !self.accepted {
                            return Err(Failure::OutOfOrder);
                        }
                        self.sent_text = true;
                        self.session(None, on_step);
                        on_step(Step::Delta(text.to_string()));
                    }
                }
            }
            Some("rate_limit_event") => {
                self.limited = msg["rate_limit_info"]["status"] == "rejected";
            }
            Some("result") => {
                let text = msg["result"].as_str().unwrap_or("");
                if msg["subtype"] == "success" && msg["is_error"] == false {
                    if !self.accepted {
                        return Err(Failure::OutOfOrder);
                    }
                    self.session(msg["session_id"].as_str(), on_step);
                    // No partial messages came: the result holds the reply.
                    if !self.sent_text && !text.is_empty() {
                        on_step(Step::Delta(text.to_string()));
                    }
                    self.result = Some(Ok(()));
                } else {
                    if self.accepted {
                        self.session(None, on_step);
                    }
                    let mut failure = classify(&format!("{text} {}", msg["errors"]));
                    if failure == Failure::Other && self.limited {
                        failure = Failure::Limit;
                    }
                    self.result = Some(Err(failure));
                }
            }
            // `assistant` repeats the text of the deltas.
            _ => {}
        }
        Ok(())
    }

    /// Report the session id once: the start message's, else `id`.
    fn session(&mut self, id: Option<&str>, on_step: &mut dyn FnMut(Step)) {
        if self.session_sent {
            return;
        }
        if let Some(id) = self.session_id.as_deref().or(id).filter(|id| valid_session(id)) {
            self.session_sent = true;
            on_step(Step::Session(id.to_string()));
        }
    }
}

/// Second net: every content block the program reports, started in the stream or
/// listed in a whole message, is text or thinking.
fn text_only(msg: &Value) -> bool {
    let allowed = |block: &Value| {
        matches!(block["type"].as_str(), Some("text" | "thinking" | "redacted_thinking"))
    };
    match msg["type"].as_str() {
        Some("stream_event") if msg["event"]["type"] == "content_block_start" => {
            allowed(&msg["event"]["content_block"])
        }
        Some("assistant" | "user") => {
            msg["message"]["content"].as_array().is_none_or(|blocks| blocks.iter().all(allowed))
        }
        _ => true,
    }
}

fn run_at(bin: &Path, setup: &Setup, turn: Turn, stop: &AtomicBool, on_step: &mut dyn FnMut(Step)) -> End {
    let stopped = || stop.load(Ordering::SeqCst);
    if stopped() {
        return End::Stopped;
    }
    if !turn.chat_dir.is_absolute() || !turn.chat_dir.is_dir() {
        return End::Failed("The folder of this chat is missing.".into());
    }
    if turn.session.as_deref().is_some_and(|s| !valid_session(s)) {
        return End::Failed(Failure::SessionGone.sentence(""));
    }

    let mut args = run_args(&turn.system_prompt, turn.session.as_deref());
    // Windows batch files (npm installs) cannot take line breaks in an argument.
    let batch = bin.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if cfg!(windows) && batch {
        args.iter_mut().for_each(|a| *a = a.replace(['\r', '\n'], " "));
    }
    let mut cmd = program_with(bin, setup.env.clone());
    cmd.args(args).current_dir(&turn.chat_dir).stdin(Stdio::piped());
    // Looked at again for every reply, right before the process starts, with
    // the very variables it gets.
    if let Some(blocked) = setup.blocked() {
        return End::Failed(blocked.help);
    }
    let Ok(mut tree) = ProcTree::spawn(cmd) else {
        return End::Failed("Claude Code could not be started.".into());
    };

    if let Some(mut pipe) = tree.child.stdin.take() {
        let text = turn.text;
        // Dropping the pipe closes stdin. A thread: the program may not read.
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let stderr = tree.child.stderr.take().map(tail);
    let (tx, lines) = mpsc::sync_channel::<String>(256);
    if let Some(stdout) = tree.child.stdout.take() {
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

    let mut stream = Stream::default();
    let mut result_at: Option<Instant> = None;
    let mut exited_at: Option<Instant> = None;
    let mut open = true;
    let broken = loop {
        if stopped() {
            if stream.result.is_some() {
                break None; // the reply was already complete
            }
            tree.kill();
            return End::Stopped;
        }
        let mut idle = true;
        if open {
            match lines.recv_timeout(POLL) {
                Ok(line) => {
                    idle = false;
                    if let Err(failure) = stream.line(&line, on_step) {
                        break Some(failure);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => open = false,
            }
        } else {
            std::thread::sleep(POLL);
        }
        if stream.result.is_some() {
            result_at.get_or_insert_with(Instant::now);
        }
        if exited_at.is_none() && !matches!(tree.child.try_wait(), Ok(None)) {
            exited_at = Some(Instant::now());
        }
        if let Some(at) = exited_at {
            // A helper process may still hold the pipe open: do not wait for it.
            if !open || (idle && at.elapsed() >= DRAIN_GRACE) || at.elapsed() >= EXIT_GRACE {
                break None;
            }
        }
        if result_at.is_some_and(|at| at.elapsed() >= EXIT_GRACE) {
            break None;
        }
        // Output closed without a result, and the program does not exit.
        if !open && stream.result.is_none() && exited_at.is_none() {
            break None;
        }
    };
    tree.kill();

    let failure = match (broken, stream.result) {
        (Some(failure), _) => failure,
        (None, Some(Ok(()))) => return End::Done,
        (None, Some(Err(failure))) => failure,
        (None, None) => Failure::Other,
    };
    // Some errors (no such session, not signed in) are only on stderr.
    let failure = match (failure, stderr) {
        (Failure::Other, Some(stderr)) => classify(&stderr.text()),
        _ => failure,
    };
    let version = stream.version.or_else(|| version_of(bin)).unwrap_or_else(|| "unknown".into());
    End::Failed(failure.sentence(&version))
}

// ------------------------------------------------------------------- clean up

fn forget_at(bin: Option<PathBuf>, chat_dir: &Path) -> Result<(), String> {
    // `purge` deletes a whole project's data: one exact folder, never more.
    let exact = chat_dir.is_absolute()
        && chat_dir.parent().is_some()
        && !chat_dir.components().any(|c| c == Component::ParentDir);
    if !exact {
        return Err("Claude Code's copy was not deleted: the chat folder is not a full path.".into());
    }
    let Some(bin) = bin else {
        return Err("Claude Code's copy was not deleted: Claude Code was not found.".into());
    };
    let args: [&std::ffi::OsStr; 3] = ["purge".as_ref(), "--yes".as_ref(), chat_dir.as_os_str()];
    match quick(&bin, &args, PURGE_LIMIT) {
        Some(out) if out.success => Ok(()),
        _ => Err("Claude Code could not delete its own copy of this chat.".into()),
    }
}

// ------------------------------------------------------------------ processes

/// The only environment variables the program gets. Everything else is dropped:
/// some add tools or send the messages elsewhere, past every option above.
const KEPT_ENV: &[&str] = &[
    // Who and where.
    "HOME", "USER", "LOGNAME", "PATH", "CLAUDE_CONFIG_DIR",
    // Temporary files.
    "TMPDIR", "TEMP", "TMP",
    // Language.
    "LANG", "LANGUAGE", "LC_ALL", "LC_CTYPE", "LC_MESSAGES",
    // Proxy.
    "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
    "http_proxy", "https_proxy", "all_proxy", "no_proxy",
    // Certificates.
    "SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS",
];

/// What Windows programs need on top.
const KEPT_ENV_WINDOWS: &[&str] = &[
    "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "USERNAME", "USERDOMAIN",
    "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "ALLUSERSPROFILE",
    "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432",
    "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "PATHEXT", "OS",
    "PROCESSOR_ARCHITECTURE", "NUMBER_OF_PROCESSORS",
];

/// Windows variable names have no letter case.
fn kept(name: &str, windows: bool) -> bool {
    if windows {
        KEPT_ENV.iter().chain(KEPT_ENV_WINDOWS).any(|k| k.eq_ignore_ascii_case(name))
    } else {
        KEPT_ENV.contains(&name)
    }
}

/// Every check, reply and purge starts here.
fn program(bin: &Path) -> Command {
    program_with(bin, child_env())
}

/// The variables the program gets.
fn child_env() -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os()
        .filter(|(name, value)| {
            name.to_str().is_some_and(|n| {
                // Set but empty would make Claude Code look in the chat folder.
                kept(n, cfg!(windows)) && !(value.is_empty() && n.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"))
            })
        })
        .collect();
    // Inside an AppImage the bundle's own paths are taken out again.
    for (name, value) in crate::proc::command("claude").get_envs() {
        if env.contains_key(name) {
            match value {
                Some(value) => env.insert(name.to_owned(), value.to_owned()),
                None => env.remove(name),
            };
        }
    }
    env
}

fn program_with(bin: &Path, env: BTreeMap<OsString, OsString>) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear().envs(env).stdout(Stdio::piped()).stderr(Stdio::piped());
    no_window(&mut cmd);
    cmd
}

/// The core has no console: without this Windows opens one for every child.
fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

struct Output {
    success: bool,
    stdout: String,
}

/// Run a short command with a time limit. `None` = not started or too slow.
fn quick<S: AsRef<std::ffi::OsStr>>(bin: &Path, args: &[S], limit: Duration) -> Option<Output> {
    let mut cmd = program(bin);
    cmd.args(args).stdin(Stdio::null());
    let mut tree = ProcTree::spawn(cmd).ok()?;
    let stdout = tree.child.stdout.take().map(|p| keep(p, MAX_CHECK_OUTPUT));
    let _stderr = tree.child.stderr.take().map(tail);
    let deadline = Instant::now() + limit;
    let success = loop {
        match tree.child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            _ => return None,
        }
    };
    // Give the reader a moment; then end stragglers so the pipe closes.
    if let Some(out) = &stdout {
        out.wait(DRAIN_GRACE);
    }
    tree.kill();
    Some(Output { success, stdout: stdout.map(|o| o.text()).unwrap_or_default() })
}

/// The last bytes of a pipe, read on its own thread so it never blocks.
struct Kept {
    bytes: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Kept {
    fn wait(&self, limit: Duration) {
        // An error is either the timeout or the reader having finished.
        let _ = self.done.recv_timeout(limit);
    }

    fn text(&self) -> String {
        self.wait(DRAIN_GRACE);
        let bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn keep(mut pipe: impl Read + Send + 'static, max: usize) -> Kept {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (tx, done) = mpsc::channel();
    let shared = bytes.clone();
    std::thread::spawn(move || {
        let _done = tx; // dropped when the pipe ends
        let mut chunk = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let mut all = shared.lock().unwrap_or_else(|e| e.into_inner());
            all.extend_from_slice(&chunk[..n]);
            let extra = all.len().saturating_sub(max);
            all.drain(..extra);
        }
    });
    Kept { bytes, done }
}

fn tail(pipe: impl Read + Send + 'static) -> Kept {
    keep(pipe, MAX_STDERR)
}

/// A child and everything it starts. Dropping it ends all of them.
struct ProcTree {
    child: Child,
    killed: bool,
    #[cfg(windows)]
    job: Option<job::Job>,
}

impl ProcTree {
    fn spawn(mut cmd: Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut tries = 0;
        let child = loop {
            match cmd.spawn() {
                // The program file is being replaced (an update): try again.
                Err(e) if e.kind() == ErrorKind::ExecutableFileBusy && tries < 20 => {
                    tries += 1;
                    std::thread::sleep(POLL);
                }
                other => break other?,
            }
        };
        Ok(Self {
            #[cfg(windows)]
            job: job::Job::holding(&child),
            child,
            killed: false,
        })
    }

    fn kill(&mut self) {
        if self.killed {
            return;
        }
        self.killed = true;
        #[cfg(unix)]
        {
            // std has no call for a process group, and there is no libc crate here.
            extern "C" {
                fn kill(pid: i32, signal: i32) -> i32;
            }
            const SIGKILL: i32 = 9;
            // SAFETY: plain system call; the child leads its own group.
            unsafe {
                kill(-(self.child.id() as i32), SIGKILL);
            }
        }
        #[cfg(windows)]
        match &self.job {
            Some(job) => job.terminate(),
            None => {
                let mut taskkill = crate::proc::command("taskkill");
                taskkill
                    .args(["/T", "/F", "/PID", &self.child.id().to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                no_window(&mut taskkill);
                let _ = taskkill.status();
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProcTree {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A Windows job object: unlike `taskkill /T`, it still reaches helper
/// processes after their parent has exited.
#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub(super) struct Job(*mut c_void);

    impl Job {
        pub(super) fn holding(child: &Child) -> Option<Self> {
            // SAFETY: no attributes, no name; the handle is owned by `Job`.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let job = Job(handle);
            // SAFETY: both handles are open.
            let ok = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) };
            (ok != 0).then_some(job)
        }

        pub(super) fn terminate(&self) {
            // SAFETY: the handle is open.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s-1","tools":[],"mcp_servers":[],"claude_code_version":"9.9.9"}"#;
    const DELTA: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}}}"#;
    const THINKING: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}}"#;
    const ASSISTANT: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hel"}]}}"#;
    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"Hel","session_id":"s-1"}"#;

    #[allow(clippy::type_complexity)]
    fn feed(lines: &[&str]) -> (Vec<Step>, Result<(), Failure>, Option<Result<(), Failure>>) {
        let mut stream = Stream::default();
        let mut steps = Vec::new();
        let mut broken = Ok(());
        for line in lines {
            broken = stream.line(line, &mut |s| steps.push(s));
            if broken.is_err() {
                break;
            }
        }
        (steps, broken, stream.result)
    }

    #[test]
    fn arguments_are_exactly_the_proven_restrictions() {
        let proven = [
            "-p", "--restricted", "--tools", "", "--strict-mcp-config", "--disable-slash-commands",
            "--setting-sources", "", "--permission-mode", "dontAsk", "--permission-prompts", "none",
            "--no-chrome", "--system-prompt", "about", "--output-format", "stream-json",
            "--include-partial-messages", "--verbose",
        ];
        assert_eq!(run_args("about", None), proven);
        let resumed = run_args("about", Some("abc"));
        assert_eq!(resumed[..proven.len()], proven);
        assert_eq!(resumed[proven.len()..], ["--resume", "abc"]);
        assert!(valid_session("0b7c-11_a"));
        assert!(!valid_session("--dangerously-skip-permissions"));
        assert!(!valid_session(""));
    }

    #[test]
    fn claude_bin_has_no_fallback() {
        let other = || Some(PathBuf::from("/usr/bin/other"));
        assert_eq!(choose(Some("/nonexistent/claude".into()), other), None);
        assert_eq!(choose(Some("".into()), other), None);
        assert_eq!(choose(None, other), other());
        let exe = std::env::current_exe().unwrap();
        assert_eq!(choose(Some(exe.clone().into()), other), Some(exe));
    }

    #[test]
    fn only_listed_variables_are_kept() {
        for windows in [false, true] {
            for name in [
                "CLAUDECODE", "CLAUDE_CODE_EXTRA_BODY", "ANTHROPIC_BASE_URL", "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX",
                "NODE_OPTIONS", "LD_PRELOAD", "SOMETHING_INVENTED", "LC_INVENTED",
            ] {
                assert!(!kept(name, windows), "{name}");
            }
            for name in ["HOME", "PATH", "TMPDIR", "LANG", "HTTPS_PROXY", "SSL_CERT_FILE", "CLAUDE_CONFIG_DIR"] {
                assert!(kept(name, windows), "{name}");
            }
        }
        assert!(kept("Path", true) && kept("SystemRoot", true) && kept("ComSpec", true));
        assert!(!kept("Path", false) && !kept("SystemRoot", false));
    }

    #[test]
    fn the_session_is_kept_only_once_there_is_a_reply() {
        let failed = r#"{"type":"result","subtype":"success","is_error":true,"result":"usage limit","session_id":"s-1"}"#;
        // Stopped or crashed before any text: nothing to continue.
        assert!(feed(&[INIT]).0.is_empty());
        assert!(feed(&[INIT, THINKING]).0.is_empty());
        assert_eq!(feed(&[INIT, DELTA]).0[0], Step::Session("s-1".into()));
        assert_eq!(feed(&[INIT, failed]).0, [Step::Session("s-1".into())]);
    }

    #[test]
    fn the_notice_names_what_is_added() {
        let notice = ClaudeCode.notice();
        for part in ["folder path", "system version", "date", "device id", "identifying your account", "company", "meetings are not shared"] {
            assert!(notice.contains(part), "{part}");
        }
    }

    #[test]
    fn any_part_that_is_not_text_or_thinking_ends_the_reply() {
        let start = |kind: &str| {
            format!(r#"{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"{kind}"}}}}}}"#)
        };
        let message = |role: &str, kind: &str| {
            format!(r#"{{"type":"{role}","message":{{"content":[{{"type":"text","text":"Hel"}},{{"type":"{kind}"}}]}}}}"#)
        };
        for kind in ["text", "thinking", "redacted_thinking"] {
            assert_eq!(feed(&[INIT, &start(kind), DELTA, &message("assistant", kind), RESULT]).1, Ok(()), "{kind}");
        }
        for kind in ["tool_use", "server_tool_use", "web_search_tool_result", "tool_result", "mcp_tool_use", "something_new"] {
            for line in [start(kind), message("assistant", kind), message("user", kind)] {
                let (_, broken, _) = feed(&[INIT, DELTA, &line, RESULT]);
                assert_eq!(broken, Err(Failure::NotText), "{line}");
                // Also when it only comes after the result.
                assert_eq!(feed(&[INIT, RESULT, &line]).1, Err(Failure::NotText), "{line}");
            }
        }
        assert!(Failure::NotText.sentence("9.9.9").contains("9.9.9"));
    }

    #[test]
    fn every_option_must_be_listed() {
        let help: String = REQUIRED_OPTIONS.iter().map(|o| format!("  {o} <x>   text\n")).collect();
        assert!(missing_options(&help).is_empty());
        let without = help.replace("  --restricted <x>   text\n", "")
            + "  --bare   like --restricted\n        --restricted, in a description\n  --restricted-x  no\n";
        assert_eq!(missing_options(&without), ["--restricted"]);
        assert!(missing_options("  -r, --resume [value]  x\n").iter().all(|o| *o != "--resume"));
    }

    #[test]
    fn streams_text_once_and_skips_thinking() {
        let (steps, broken, result) = feed(&["not json", INIT, THINKING, DELTA, ASSISTANT, RESULT]);
        assert_eq!(steps, [Step::Session("s-1".into()), Step::Delta("Hel".into())]);
        assert_eq!((broken, result), (Ok(()), Some(Ok(()))));
        // Without partial messages the result carries the reply.
        assert_eq!(feed(&[INIT, ASSISTANT, RESULT]).0, steps);
    }

    #[test]
    fn refuses_tools_mcp_and_text_before_init() {
        for init in [
            INIT.replace(r#""tools":[]"#, r#""tools":["Bash"]"#),
            INIT.replace(r#""mcp_servers":[]"#, r#""mcp_servers":[{"name":"x"}]"#),
            INIT.replace(r#""tools":[],"#, ""),
            INIT.replace(r#""mcp_servers":[],"#, ""),
            INIT.replace(r#""tools":[]"#, r#""tools":null"#),
        ] {
            let (steps, broken, _) = feed(&[&init, DELTA, RESULT]);
            assert_eq!(broken, Err(Failure::Unrestricted), "{init}");
            assert!(steps.is_empty());
        }
        for first in [DELTA, RESULT] {
            let (steps, broken, _) = feed(&[first, INIT]);
            assert_eq!((steps.len(), broken), (0, Err(Failure::OutOfOrder)));
        }
    }

    #[test]
    fn errors_become_short_sentences_without_the_text() {
        let result = |text: &str| {
            let line = format!(r#"{{"type":"result","subtype":"success","is_error":true,"result":"{text}"}}"#);
            feed(&[INIT, &line]).2.unwrap().unwrap_err()
        };
        assert_eq!(result("Not logged in · Please run /login"), Failure::NotSignedIn);
        assert_eq!(result("Claude AI usage limit reached"), Failure::Limit);
        assert_eq!(result("secret words"), Failure::Other);
        assert!(!Failure::Other.sentence("9.9.9").contains("secret"));
        assert!(Failure::Other.sentence("9.9.9").contains("9.9.9"));
    }

    #[test]
    fn forget_needs_a_full_path() {
        for bad in ["", "chats/a", "/", "/data/chats/../.."] {
            assert!(forget_at(Some("/nonexistent".into()), Path::new(bad)).is_err(), "{bad}");
        }
    }

    /// Runs `--version` and `--help` of the real CLI, nothing else:
    /// `cargo test -p ltc-core -- --ignored real_cli_detect`.
    #[test]
    #[ignore]
    fn real_cli_detect() {
        let d = ClaudeCode.detect();
        println!("{d:?}");
        assert!(d.usable, "{d:?}");
    }

    #[cfg(unix)]
    mod process {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        /// Home and company folder inside `dir`: no test looks at the real ones.
        fn setup(dir: &Path) -> Setup {
            let mut env = child_env();
            env.remove(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"));
            for home in ["HOME", "USERPROFILE"] {
                env.insert(home.into(), dir.join("home").into());
            }
            Setup { env, company: dir.join("company") }
        }

        /// A fake `claude`: a shell script in its own temp folder.
        struct Fake {
            dir: tempfile::TempDir,
            bin: PathBuf,
        }

        impl Fake {
            fn new(body: &str) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let bin = dir.path().join("claude");
                let script = format!("#!/bin/sh\nD='{}'\n{body}\n", dir.path().display());
                std::fs::write(&bin, script).unwrap();
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
                Fake { dir, bin }
            }

            fn read(&self, name: &str) -> String {
                std::fs::read_to_string(self.dir.path().join(name)).unwrap()
            }

            fn run(&self, stop: &Arc<AtomicBool>, on_step: &mut dyn FnMut(Step)) -> End {
                let turn = Turn {
                    chat_dir: self.dir.path().to_path_buf(),
                    text: "secret words".into(),
                    system_prompt: "line one\nline two".into(),
                    session: Some("s-0".into()),
                };
                run_at(&self.bin, &self.setup(), turn, stop, on_step)
            }

            fn setup(&self) -> Setup {
                setup(self.dir.path())
            }

            fn detect(&self) -> Detection {
                detect_at(Some(self.bin.clone()), &self.setup())
            }

            fn write(&self, relative: &str, text: &str) {
                let path = self.dir.path().join(relative);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }

            fn steps(&self) -> (Vec<Step>, End) {
                let mut steps = Vec::new();
                let end = self.run(&Arc::default(), &mut |s| steps.push(s));
                (steps, end)
            }

            /// Every process listed in the file `pids` is gone (or a zombie).
            fn assert_all_gone(&self) {
                let pids = self.read("pids");
                assert!(pids.split_whitespace().count() > 0);
                for pid in pids.split_whitespace() {
                    let gone = || {
                        std::fs::read_to_string(format!("/proc/{pid}/stat"))
                            .map_or(true, |s| s.contains(") Z"))
                    };
                    let until = Instant::now() + Duration::from_secs(2);
                    while !gone() && Instant::now() < until {
                        std::thread::sleep(POLL);
                    }
                    assert!(gone(), "process {pid} is still running");
                }
            }
        }

        fn echo(line: &str) -> String {
            format!("echo '{line}'")
        }

        #[test]
        fn streams_a_reply_from_stdin() {
            let fake = Fake::new(&format!(
                "cat > \"$D/stdin\"\nprintf '%s|' \"$@\" > \"$D/args\"\npwd > \"$D/cwd\"\n\
                 echo \"${{CLAUDECODE:-unset}}\" > \"$D/env\"\nhead -c 200000 /dev/zero >&2\n{}\n{}\n{}",
                echo(INIT),
                echo(DELTA),
                echo(RESULT)
            ));
            let (steps, end) = fake.steps();
            assert_eq!(end, End::Done);
            assert_eq!(steps, [Step::Session("s-1".into()), Step::Delta("Hel".into())]);
            assert_eq!(fake.read("stdin"), "secret words");
            let args = fake.read("args");
            assert_eq!(args, run_args("line one\nline two", Some("s-0")).join("|") + "|");
            assert!(!args.contains("secret"));
            assert_eq!(fake.read("env").trim(), "unset");
            assert_eq!(
                Path::new(fake.read("cwd").trim()).canonicalize().unwrap(),
                fake.dir.path().canonicalize().unwrap()
            );
        }

        #[test]
        fn stop_ends_the_whole_tree_quickly() {
            let fake = Fake::new(&format!(
                "{}\n{}\nsleep 60 &\necho $$ $! > \"$D/pids\"\nwait",
                echo(INIT),
                echo(DELTA)
            ));
            let stop = Arc::new(AtomicBool::new(false));
            let (flag, pids) = (stop.clone(), fake.dir.path().join("pids"));
            let setter = std::thread::spawn(move || {
                while std::fs::read_to_string(&pids).map_or(true, |s| !s.ends_with('\n')) {
                    std::thread::sleep(POLL);
                }
                flag.store(true, Ordering::SeqCst);
                Instant::now()
            });
            assert_eq!(fake.run(&stop, &mut |_| {}), End::Stopped);
            assert!(setter.join().unwrap().elapsed() < Duration::from_secs(2));
            fake.assert_all_gone();
        }

        #[test]
        fn tools_in_the_start_message_end_the_program() {
            let init = INIT.replace(r#""tools":[]"#, r#""tools":["Bash"]"#);
            let fake = Fake::new(&format!(
                "sleep 60 &\necho $$ $! > \"$D/pids\"\n{}\n{}\nwait",
                echo(&init),
                echo(DELTA)
            ));
            let (steps, end) = fake.steps();
            assert!(steps.is_empty());
            assert_eq!(end, End::Failed(Failure::Unrestricted.sentence("9.9.9")));
            fake.assert_all_gone();
        }

        #[test]
        fn a_crash_fails_with_the_version_and_a_helper_cannot_hang_it() {
            // The helper keeps stdout open after the program is gone.
            let fake = Fake::new(
                "[ \"$1\" = --version ] && { echo '1.2.3 (Claude Code)'; exit 0; }\n\
                 sleep 60 &\necho $! > \"$D/pids\"\necho 'secret words' >&2\nexit 1"
            );
            let started = Instant::now();
            let (_, end) = fake.steps();
            assert_eq!(end, End::Failed(Failure::Other.sentence("1.2.3")));
            assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
            fake.assert_all_gone();
        }

        #[test]
        fn a_missing_session_is_named() {
            let fake = Fake::new("echo 'No conversation found with session ID: s-0' >&2\nexit 1");
            assert_eq!(fake.steps().1, End::Failed(Failure::SessionGone.sentence("")));
        }

        #[test]
        fn detects_usable_old_and_broken_programs() {
            let help: String = REQUIRED_OPTIONS.iter().map(|o| format!("  {o}  text\n")).collect();
            let script = |help: &str| {
                format!(
                    "case \"$1\" in --version) echo '1.2.3 (Claude Code)';; \
                     --help) cat <<'END'\n{help}END\n;; *) exit 1;; esac"
                )
            };
            let good = Fake::new(&script(&help)).detect();
            assert!(good.usable && good.found && good.problem.is_none(), "{good:?}");
            assert_eq!(good.version.as_deref(), Some("1.2.3"));
            let fake = Fake::new(&script("  --tools  text\n"));
            let old = fake.detect();
            assert_eq!((old.usable, old.problem), (false, Some("too-old")));
            let fake = Fake::new("exit 3");
            assert_eq!(fake.detect().problem, Some("error"));
            let none = detect_at(None, &fake.setup());
            assert_eq!((none.found, none.problem), (false, Some("not-found")));
        }

        #[test]
        fn a_block_in_a_file_stops_detect_and_every_reply_before_it_starts() {
            let help: String = REQUIRED_OPTIONS.iter().map(|o| format!("  {o}  text\n")).collect();
            for (file, problem) in [
                ("home/.claude.json", files::SETTINGS),
                ("company/managed-settings.json", files::COMPANY),
                ("company/managed-settings.d/a.json", files::COMPANY),
            ] {
                let fake = Fake::new(&format!(
                    "case \"$1\" in --version) echo '1.2.3 (Claude Code)';; --help) cat <<'END'\n{help}END\n;; \
                     *) : > \"$D/started\"\n{}\n{}\n{};; esac",
                    echo(INIT),
                    echo(DELTA),
                    echo(RESULT)
                ));
                assert!(fake.detect().usable);
                fake.write(file, r#"{"env":{"NAME-5150":"value-5150"}}"#);
                let d = fake.detect();
                assert_eq!((d.found, d.usable, d.problem), (true, false, Some(problem)), "{file}");
                assert_eq!(d.version.as_deref(), Some("1.2.3"));
                let sentence = d.help.unwrap();
                assert!(sentence.contains("`env`") && !sentence.contains("5150"), "{sentence}");
                let (steps, end) = fake.steps();
                assert_eq!((steps.len(), end), (0, End::Failed(sentence)), "{file}");
                assert!(!fake.dir.path().join("started").exists(), "{file}");
                // An empty block is fine again.
                fake.write(file, r#"{"env":{}}"#);
                assert_eq!(fake.steps().1, End::Done, "{file}");
                assert!(fake.dir.path().join("started").exists());
            }
        }

        #[test]
        fn a_search_in_the_stream_ends_the_program() {
            let search = r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use"}}}"#;
            let fake = Fake::new(&format!(
                "sleep 60 &\necho $$ $! > \"$D/pids\"\n{}\n{}\nwait",
                echo(INIT),
                echo(search)
            ));
            assert_eq!(fake.steps().1, End::Failed(Failure::NotText.sentence("9.9.9")));
            fake.assert_all_gone();
        }

        #[test]
        fn a_slow_check_is_cut_off() {
            let fake = Fake::new("sleep 60 &\necho $$ $! > \"$D/pids\"\nwait");
            assert!(quick(&fake.bin, &["--version"], Duration::from_millis(500)).is_none());
            fake.assert_all_gone();
        }

        #[test]
        fn forget_purges_only_that_folder() {
            let fake = Fake::new("printf '%s|' \"$@\" > \"$D/args\"");
            let chat = fake.dir.path().join("chats").join("c 1");
            assert_eq!(forget_at(Some(fake.bin.clone()), &chat), Ok(()));
            assert_eq!(fake.read("args"), format!("purge|--yes|{}|", chat.display()));
            let failing = Fake::new("exit 1");
            assert!(forget_at(Some(failing.bin.clone()), &chat).is_err());
            assert!(forget_at(None, &chat).is_err());
        }
    }
}
