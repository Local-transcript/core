//! A stand-in for Claude Code, for the daemon tests (`tests/agent.rs`) and for
//! trying `agent.*` by hand. It never goes online and needs no login.
//!
//! Build it and point a **test** core at it through `CLAUDE_BIN`:
//!
//! ```sh
//! cargo build -p ltcd -p ltc --bins --example fake_agent
//! export LTC_SOCKET=/tmp/fake/x.sock LTC_DATA_DIR=/tmp/fake/data LTC_MIRROR_DIR=/tmp/fake/folders
//! export CLAUDE_BIN="$PWD/target/debug/examples/fake_agent"     # .exe on Windows
//! export HOME=/tmp/fake/home; mkdir -p "$HOME"                   # USERPROFILE on Windows
//! touch "$HOME/fake-agent.log"                                   # optional run log
//! ./target/debug/ltcd &      # these variables are read by the core, so set them first
//! ./target/debug/ltc agent connect
//! ```
//!
//! Words in the message choose what happens (any letter case):
//! - none: a short reply in several pieces, over about two seconds
//! - `slow`: streams for about 60 s; also starts a child process that sleeps
//!   (to check that stopping ends the whole process tree)
//! - `crash`: exits with code 3 in the middle of the reply
//! - `tools`: says at the start that it has a tool (the core must refuse it)
//! - `garbage`: prints something that is not JSON and exits
//! - `search`: uses a web search in the middle of the reply (the core must end it)
//! - `pause`: says nothing for a long time after starting (to stop it there)
//!
//! `act:<mode>` calls this app's look actions (the app must send `can: ["look"]`,
//! and the user must have allowed look changes, else every call answers "off"):
//! - `act:good`: reads the look, then rounder corners and a blue accent
//! - `act:dark`: the ready-made look Night
//! - `act:two`: two changes (Undo moves to the newest)
//! - `act:save`: saves the look as "Company" (refused as taken the next time)
//! - `act:bad-value`, `act:unreadable`, `act:taken`: one refusal each
//! - `act:three-refusals`: the third one ends the reply
//! - `act:limit-changes` (6th change), `act:limit-saves` (2nd save),
//!   `act:limit-actions` (11th action): one over, which ends the reply
//! - `act:unknown-tool`, `act:unknown-field`, `act:wrong-type`: ends the reply
//! - `act:after-end`: asks for a change after it reported the end (nothing runs)
//! - `act:fail-after`: a change, then the reply fails (the line and Undo stay)
//! - `act:company`: a company rule keeps the actions from it
//!
//! The message itself is never repeated in the reply or written anywhere.
//!
//! The core passes only a short list of variables on, so the switches are files
//! in the home folder:
//! - `fake-agent.old` exists: act as an old version without `--restricted`
//! - `fake-agent.log` exists: one JSON line is added per run:
//!   `{args, cwd, pid, child, env}` (`env`: the variable names, no values)
//!
//! Run directly (not through the core), `FAKE_AGENT_OLD=1` and
//! `FAKE_AGENT_LOG=<file>` work too.

use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const OPTIONS: &[&str] = &[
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
    "--input-format",
    "--mcp-config",
    "--allowedTools",
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first().map(String::as_str).unwrap_or_default();
    let old = std::env::var_os("FAKE_AGENT_OLD").is_some_and(|v| !v.is_empty() && v != "0") || home_file("fake-agent.old").is_some();

    // The child of a `slow` reply.
    if first == "--fake-sleep" {
        sleep(Duration::from_secs(90));
        return;
    }
    if args.iter().any(|a| a == "-p" || a == "--print") {
        std::process::exit(reply(&args, old));
    }
    log(&args, None);
    match first {
        "--version" | "-v" => println!("{} (Claude Code)", if old { "2.0.0" } else { "2.1.337" }),
        "--help" | "-h" => help(old),
        "purge" if args.len() == 3 && args[1] == "--yes" && std::path::Path::new(&args[2]).is_absolute() => {
            println!("Purged.")
        }
        _ => {
            eprintln!("fake agent: unsupported arguments");
            std::process::exit(2);
        }
    }
}

fn help(old: bool) {
    println!("Usage: claude [options]\n\nOptions:\n  -p, --print");
    for o in OPTIONS.iter().filter(|o| !(old && **o == "--restricted")) {
        println!("  {o}");
    }
    println!("\nCommands:\n  purge [options] [path]");
}

/// A file of that name in the home folder, if there is one.
fn home_file(name: &str) -> Option<PathBuf> {
    ["HOME", "USERPROFILE"].iter().filter_map(std::env::var_os).map(|h| PathBuf::from(h).join(name)).find(|p| p.is_file())
}

fn log(args: &[String], child: Option<u32>) {
    let named = std::env::var_os("FAKE_AGENT_LOG").filter(|p| !p.is_empty()).map(PathBuf::from);
    let Some(path) = named.or_else(|| home_file("fake-agent.log")) else { return };
    let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
    let line = format!("{}\n", json!({ "args": args, "cwd": cwd, "pid": std::process::id(), "child": child, "env": std::env::vars_os().map(|(name, _)| name.to_string_lossy().into_owned()).collect::<Vec<_>>() }));
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
    if let Err(e) = file.and_then(|mut f| f.write_all(line.as_bytes())) {
        eprintln!("fake agent: cannot write the run log: {e}");
    }
}

/// One stream-json line. A closed pipe ends the process and deliberately leaves
/// a `slow` child behind: only a real tree kill ends that one early.
fn emit(value: &Value) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{value}").and_then(|()| out.flush()).is_err() {
        std::process::exit(1);
    }
}

fn delta(session: &str, index: u32, delta: Value) {
    emit(&json!({ "type": "stream_event", "event": { "type": "content_block_delta", "index": index, "delta": delta }, "session_id": session }));
}

fn text(session: &str, piece: &str) {
    delta(session, 1, json!({ "type": "text_delta", "text": piece }));
}

fn new_session_id() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:08x}-{:04x}-4000-8000-{:012x}", std::process::id(), (n >> 48) as u16, (n as u64) & 0xffff_ffff_ffff)
}

fn reply(args: &[String], old: bool) -> i32 {
    if old && args.iter().any(|a| a == "--restricted") {
        log(args, None);
        eprintln!("error: unknown option '--restricted'");
        return 1;
    }
    // With the look actions offered the message is one JSON line, and stdin
    // stays open for the answers to the calls.
    let actions = value_of(args, "--input-format").is_some();
    let mut message = String::new();
    if actions {
        let _ = std::io::stdin().lock().read_line(&mut message);
        let line: Value = serde_json::from_str(&message).unwrap_or_default();
        message = line["message"]["content"].as_str().unwrap_or_default().to_string();
    } else {
        let _ = std::io::stdin().read_to_string(&mut message);
    }
    let message = message.to_lowercase();
    let says = |word: &str| message.contains(word);

    let resumed = value_of(args, "--resume");
    let session = resumed.cloned().unwrap_or_else(new_session_id);
    let mut child: Option<Child> = says("slow").then(spawn_sleeper).flatten();
    log(args, child.as_ref().map(Child::id));

    if says("garbage") {
        println!("this is not JSON {{{{");
        return 0;
    }
    let mut tools: Vec<&str> = value_of(args, "--allowedTools").map(|t| t.split(',').collect()).unwrap_or_default();
    if says("tools") {
        tools.push("Bash");
    }
    if says("act:company") {
        tools.clear();
    }
    let servers = if actions { json!([{ "name": "lt", "status": "connected" }]) } else { json!([]) };
    emit(&json!({ "type": "system", "subtype": "init", "tools": tools, "mcp_servers": servers, "session_id": session }));
    if says("pause") {
        sleep(Duration::from_secs(60));
    }
    if says("tools") {
        // Long enough to be ended by the core before it says anything.
        sleep(Duration::from_secs(5));
    }
    delta(&session, 0, json!({ "type": "thinking_delta", "thinking": "FAKE-THINKING" }));
    if let Some(mode) = message.split_whitespace().find_map(|word| word.strip_prefix("act:")) {
        return act(&session, mode, !tools.is_empty());
    }

    let mut full = String::new();
    let mut say = |piece: &str| {
        text(&session, piece);
        full.push_str(piece);
    };
    if resumed.is_some() {
        say("Continuing the same chat. ");
    }
    say("This is ");
    if says("search") {
        emit(&json!({ "type": "stream_event", "event": { "type": "content_block_start", "index": 2, "content_block": { "type": "server_tool_use", "name": "web_search" } }, "session_id": session }));
        sleep(Duration::from_secs(30));
    }
    if says("crash") {
        sleep(Duration::from_millis(300));
        eprintln!("fake agent: crashing as asked");
        return 3;
    }
    if says("slow") {
        let end = Instant::now() + Duration::from_secs(60);
        say("a slow reply");
        while Instant::now() < end {
            sleep(Duration::from_millis(500));
            say(", still going");
        }
        say(".");
    } else {
        for piece in ["a reply ", "from the ", "fake agent. ", "It arrives ", "in pieces."] {
            sleep(Duration::from_millis(350));
            say(piece);
        }
    }
    if let Some(c) = child.as_mut() {
        let _ = c.kill();
        let _ = c.wait();
    }
    emit(&json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "text", "text": full }] }, "session_id": session }));
    emit(&json!({ "type": "result", "subtype": "success", "is_error": false, "result": full, "session_id": session }));
    0
}

/// An `act:` reply: the calls of `mode`, one after the other.
fn act(session: &str, mode: &str, offered: bool) -> i32 {
    let mut full = String::new();
    let mut say = |piece: &str| {
        text(session, piece);
        full.push_str(piece);
    };
    let done = |full: &str| {
        emit(&json!({ "type": "result", "subtype": "success", "is_error": false, "result": full, "session_id": session }));
    };
    if !offered {
        say("I can only answer in text here.");
        done(&full);
        return 0;
    }
    let set = |changes: Value| ("look_set", json!({ "changes": changes }));
    let corners = |n: u32| set(json!({ "corners": n }));
    let save = |name: &str| ("look_save", json!({ "name": name }));
    let get = || ("look_get", json!({}));
    let fresh = new_session_id();
    let calls = match mode {
        "good" => vec![get(), set(json!({ "corners": 14, "colors": { "accent": "#9fd3ff" } }))],
        "dark" => vec![("look_list", json!({})), ("look_use", json!({ "id": "night" }))],
        "two" => vec![corners(6), set(json!({ "frame": 3 }))],
        "save" => vec![save("Company")],
        "bad-value" => vec![corners(99)],
        "unreadable" => vec![set(json!({ "colors": { "surface": "#ffff00", "text": "#ffffff" } }))],
        "taken" => vec![save("Night")],
        "three-refusals" => vec![corners(97), corners(98), corners(99), corners(5)],
        "limit-changes" => (1..=6).map(corners).collect(),
        "limit-saves" => vec![save(&format!("Fake {}", &fresh[24..])), save(&format!("Fake {} b", &fresh[24..]))],
        "limit-actions" => (0..11).map(|_| get()).collect(),
        "unknown-tool" => vec![("run_command", json!({ "command": "true" })), corners(5)],
        "unknown-field" => vec![set(json!({ "cursor": 1 })), corners(5)],
        "wrong-type" => vec![set(json!({ "corners": "8" })), corners(5)],
        "after-end" => vec![corners(11)],
        "fail-after" => vec![corners(8)],
        _ => Vec::new(),
    };
    if mode == "after-end" {
        say("Done.");
        done("Done.");
    }
    for (n, (name, arguments)) in calls.into_iter().enumerate() {
        emit(&json!({ "type": "control_request", "request_id": format!("r{n}"), "request": {
            "subtype": "mcp_message", "server_name": "lt",
            "message": { "jsonrpc": "2.0", "id": n, "method": "tools/call", "params": { "name": name, "arguments": arguments } },
        } }));
        // No answer: the core ended the reply, or is about to.
        let mut answer = String::new();
        if std::io::stdin().lock().read_line(&mut answer).unwrap_or(0) == 0 {
            sleep(Duration::from_secs(5));
            return 1;
        }
        let answer: Value = serde_json::from_str(&answer).unwrap_or_default();
        let refused = answer["response"]["response"]["mcp_response"]["result"]["isError"] == true;
        say(if refused { "That did not work. " } else { "Done. " });
    }
    if mode == "fail-after" {
        emit(&json!({ "type": "result", "subtype": "error_during_execution", "is_error": true, "session_id": session }));
    } else if mode != "after-end" {
        done(&full);
    }
    0
}

fn value_of<'a>(args: &'a [String], option: &str) -> Option<&'a String> {
    args.iter().position(|a| a == option).and_then(|i| args.get(i + 1))
}

/// A copy of this program that only sleeps. It shares stdout, as a tool's
/// helper process would.
fn spawn_sleeper() -> Option<Child> {
    let exe = std::env::current_exe().ok()?;
    Command::new(exe).arg("--fake-sleep").stdin(Stdio::null()).spawn().ok()
}
