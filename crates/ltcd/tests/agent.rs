//! `agent.*` against a real `ltcd`, with `examples/fake_agent.rs` as the agent.
//! No test can reach a real agent: `CLAUDE_BIN` is the fake (or missing), `HOME`
//! is empty and `PATH` holds nothing of the user's.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ltc_protocol::client::Client;
use ltc_protocol::codes;
use serde_json::{json, Value};

/// Part of every message: it must never reach arguments, logs or events about the network.
const SECRET: &str = "zebra-quartz-7731";

fn fake_agent() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_ltcd"))
        .parent()
        .unwrap()
        .join("examples")
        .join(format!("fake_agent{}", std::env::consts::EXE_SUFFIX));
    assert!(path.is_file(), "{} is missing: run `cargo test --workspace` or `cargo build -p ltcd --example fake_agent`", path.display());
    path
}

/// The fake's file name for the running test, on Windows. Every test starts its
/// own copy: Windows soon gives an ended process's id to a new process, and with
/// one shared name a test took another test's fake for its own and ended it.
#[cfg(windows)]
fn image() -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().name().hash(&mut hash);
    format!("fa-{:016x}.exe", hash.finish()) // short: `tasklist` cuts long names
}

/// One core's folders; the core itself can be stopped and started again.
struct Core {
    child: Option<Child>,
    socket: PathBuf,
    dir: tempfile::TempDir,
    claude_bin: PathBuf,
    env: Vec<(String, String)>,
}

impl Core {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["home", "path", "run"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        // The fake writes its run log only when this file is there.
        std::fs::write(dir.path().join("home").join("fake-agent.log"), "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path().join("run"), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = if cfg!(windows) {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            PathBuf::from(format!(r"\\.\pipe\ltc-agent-test-{}-{n}", std::process::id()))
        } else {
            dir.path().join("core.sock")
        };
        #[cfg(not(windows))]
        let claude_bin = fake_agent();
        #[cfg(windows)]
        let claude_bin = {
            let own = dir.path().join(image());
            std::fs::copy(fake_agent(), &own).unwrap();
            own
        };
        Self { child: None, socket, dir, claude_bin, env: Vec::new() }
    }

    fn path(&self, sub: &str) -> PathBuf {
        self.dir.path().join(sub)
    }

    #[allow(clippy::zombie_processes)] // Core::drop kills and waits
    async fn start(&mut self) -> Client {
        let stderr = std::fs::OpenOptions::new().create(true).append(true).open(self.path("ltcd.err")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_ltcd"))
            .env("LTC_SOCKET", &self.socket)
            .env("LTC_DATA_DIR", self.path("data"))
            .env("LTC_MIRROR_DIR", self.path("folders"))
            .env("LTC_MODELS_DIR", self.path("models"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("LT_LEGACY_DATA_DIR", self.path("legacy-data"))
            .env("LT_LEGACY_CONFIG_DIR", self.path("legacy-config"))
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env("PATH", self.path("path"))
            .env("CLAUDE_BIN", &self.claude_bin)
            .env_remove("APPDIR")
            .env_remove("CLAUDECODE")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap();
        self.child = Some(child);
        for _ in 0..100 {
            if let Ok(c) = Client::connect(&self.socket).await {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("ltcd did not start: {}", self.stderr());
    }

    /// kill -9: nothing gets the chance to clean up.
    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    async fn shutdown(&mut self, client: &Client) {
        client.call("core.shutdown", json!({ "whenIdle": true })).await.expect("a reply must not make the core busy");
        let mut child = self.child.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "ltcd exit: {status}; {}", self.stderr());
                return;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ltcd did not stop");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.path("ltcd.err")).unwrap_or_default()
    }

    /// Every run of the fake agent so far.
    fn runs(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.path("home").join("fake-agent.log")).unwrap_or_default();
        text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// The conversation processes (`-p`).
    fn prompts(&self) -> Vec<Value> {
        self.runs().into_iter().filter(|r| args(r).iter().any(|a| a == "-p" || a == "--print")).collect()
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.kill();
        // A failed test must not leave a sleeping fake behind.
        for run in self.runs() {
            for key in ["pid", "child"] {
                if let Some(pid) = run[key].as_u64() {
                    if is_our_fake(pid) {
                        kill_pid(pid);
                    }
                }
            }
        }
    }
}

fn args(run: &Value) -> Vec<String> {
    run["args"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn value_of(run: &Value, option: &str) -> Option<String> {
    let args = args(run);
    args.iter().position(|a| a == option).and_then(|i| args.get(i + 1).cloned())
}

#[cfg(unix)]
fn alive(pid: u64) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // A zombie has ended; only its exit code is left.
        Ok(stat) => stat.rsplit_once(')').is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z')),
        Err(_) => false,
    }
}

#[cfg(windows)]
fn alive(pid: u64) -> bool {
    let out = Command::new("tasklist").args(["/NH", "/FI", &format!("PID eq {pid}")]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).contains(&image())
}

#[cfg(unix)]
fn is_our_fake(pid: u64) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe == fake_agent())
}

#[cfg(windows)]
fn is_our_fake(pid: u64) -> bool {
    alive(pid)
}

/// A failed or finished test must never end another test's fake.
#[cfg(windows)]
#[test]
fn only_this_tests_fake_counts_as_its_own() {
    let core = Core::new();
    let other = core.path("fa-another-test.exe");
    std::fs::copy(fake_agent(), &other).unwrap();
    for (bin, own) in [(&core.claude_bin, true), (&other, false)] {
        let mut sleeper = Command::new(bin).arg("--fake-sleep").spawn().unwrap();
        let seen = is_our_fake(sleeper.id().into());
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        assert_eq!(seen, own, "{bin:?}");
    }
}

fn kill_pid(pid: u64) {
    let (program, flags): (&str, &[&str]) = if cfg!(windows) { ("taskkill", &["/F", "/PID"]) } else { ("/bin/kill", &["-9"]) };
    let _ = Command::new(program).args(flags).arg(pid.to_string()).output();
}

async fn call(client: &Client, method: &str, params: Value) -> Value {
    client.call(method, params).await.unwrap_or_else(|e| panic!("{method}: {e:?}"))
}

async fn refused(client: &Client, method: &str, params: Value) -> String {
    match client.call(method, params).await {
        Ok(v) => panic!("{method} must be refused, got {v}"),
        Err(e) => {
            assert!(!e.message.starts_with("Unknown method"), "{}", e.message);
            assert!(e.message.len() > 10, "not a sentence: {:?}", e.message);
            e.message
        }
    }
}

fn claude(status: &Value) -> &Value {
    status["agents"].as_array().and_then(|a| a.iter().find(|a| a["id"] == "claude-code")).unwrap_or_else(|| panic!("no claude-code in {status}"))
}

/// `agent.send`; `message` gets the secret marker added.
async fn send(client: &Client, chat: Option<&str>, message: &str) -> (String, String) {
    let mut params = json!({ "text": format!("{message} {SECRET}") });
    if let Some(id) = chat {
        params["chatId"] = json!(id);
    }
    let sent = call(client, "agent.send", params).await;
    assert!(sent["messageId"].is_string() && sent["replyId"].is_string(), "{sent}");
    assert_ne!(sent["messageId"], sent["replyId"]);
    (sent["chatId"].as_str().unwrap().into(), sent["replyId"].as_str().unwrap().into())
}

async fn message(client: &Client, chat: &str, id: &str) -> Value {
    let got = call(client, "agent.chat", json!({ "chatId": chat })).await;
    got["messages"].as_array().unwrap().iter().find(|m| m["id"] == id).unwrap_or_else(|| panic!("no message {id} in {got}")).clone()
}

/// The reply once it is no longer streaming.
async fn finished(client: &Client, chat: &str, reply: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let m = message(client, chat, reply).await;
        if m["state"] != "streaming" {
            return m;
        }
        assert!(Instant::now() < deadline, "the reply never ended: {m}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Start a `slow` reply and wait until text has arrived; returns the process ids.
async fn slow(core: &Core, client: &Client, chat: Option<&str>) -> (String, String, u64, u64) {
    let before = core.prompts().len();
    let (chat, reply) = send(client, chat, "slow").await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let m = message(client, &chat, &reply).await;
        let runs = core.prompts();
        if runs.len() > before && m["text"].as_str().is_some_and(|t| t.contains("slow reply")) {
            assert_eq!(m["state"], "streaming", "{m}");
            let run = runs.last().unwrap();
            let (pid, child) = (run["pid"].as_u64().unwrap(), run["child"].as_u64().expect("the fake started no child"));
            assert!(alive(pid) && alive(child), "pid {pid} alive: {}, child {child} alive: {}: {m}", alive(pid), alive(child));
            return (chat, reply, pid, child);
        }
        assert!(Instant::now() < deadline, "no text from the slow reply: {m}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn gone(pids: &[u64], within: Duration) {
    let deadline = Instant::now() + within;
    while pids.iter().any(|&p| alive(p)) {
        assert!(Instant::now() < deadline, "still running after {within:?}: {:?}", pids.iter().filter(|&&p| alive(p)).collect::<Vec<_>>());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn connected() -> (Core, Client) {
    let mut core = Core::new();
    let client = core.start().await;
    let status = call(&client, "agent.connect", json!({})).await;
    assert_eq!(status["connected"], "claude-code", "{status}");
    (core, client)
}

async fn network_log(client: &Client) -> Vec<Value> {
    match call(client, "settings.get", json!({ "key": "network-log" })).await {
        Value::String(s) => serde_json::from_str(&s).unwrap(),
        Value::Null => Vec::new(),
        other => panic!("network-log: {other}"),
    }
}

#[tokio::test]
async fn a_missing_agent_is_not_found() {
    let mut core = Core::new();
    // A `claude` on PATH must not stand in for the file CLAUDE_BIN names.
    let decoy = core.path("path").join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(fake_agent(), decoy).unwrap();
    core.claude_bin = core.path("no-such-agent");
    let client = core.start().await;

    let status = call(&client, "agent.status", json!({})).await;
    assert_eq!(status["connected"], Value::Null, "{status}");
    let agent = claude(&status);
    assert_eq!(agent["found"], false, "{agent}");
    assert_eq!(agent["usable"], false, "{agent}");
    assert_eq!(agent["problem"], "not-found", "{agent}");
    assert_eq!(agent["version"], Value::Null, "{agent}");
    assert!(agent["help"].as_str().is_some_and(|h| !h.is_empty()), "{agent}");
    assert!(agent["helpUrl"].as_str().is_some_and(|h| h.starts_with("https://")), "{agent}");

    refused(&client, "agent.connect", json!({})).await;
    refused(&client, "agent.send", json!({ "text": "hello" })).await;
    assert!(core.runs().is_empty(), "{:?}", core.runs());
}

#[tokio::test]
async fn status_looks_for_the_agent_afresh_on_every_call() {
    let mut core = Core::new();
    core.claude_bin = core.path(&format!("later-agent{}", std::env::consts::EXE_SUFFIX));
    let client = core.start().await;
    assert_eq!(claude(&call(&client, "agent.status", json!({})).await)["found"], false);

    // Installed while the core runs ("Check again"). A link on unix: running a
    // just-written copy can fail while other tests start processes.
    #[cfg(unix)]
    std::os::unix::fs::symlink(fake_agent(), &core.claude_bin).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(fake_agent(), &core.claude_bin).unwrap();
    let status = call(&client, "agent.status", json!({})).await;
    assert_eq!(claude(&status)["found"], true, "{status}");
    assert_eq!(claude(&status)["usable"], true, "{status}");

    std::fs::remove_file(&core.claude_bin).unwrap();
    assert_eq!(claude(&call(&client, "agent.status", json!({})).await)["found"], false);
}

#[tokio::test]
async fn only_the_listed_variables_reach_the_agent() {
    const DROPPED: [&str; 10] = [
        "CLAUDECODE",
        "CLAUDE_CODE_EXTRA_BODY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "NODE_OPTIONS",
        "SOMETHING_INVENTED_7731",
        "LTC_DATA_DIR",
    ];
    const KEPT: [&str; 4] = ["HOME", "PATH", "HTTPS_PROXY", "CLAUDE_CONFIG_DIR"];
    let mut core = Core::new();
    for name in DROPPED.iter().filter(|n| **n != "LTC_DATA_DIR").chain(&KEPT[2..3]) {
        core.env.push((name.to_string(), "1".into()));
    }
    // A folder of Claude Code's own: it must be a full path.
    let config = core.path("config").display().to_string();
    core.env.push(("CLAUDE_CONFIG_DIR".into(), config));
    let client = core.start().await;
    call(&client, "agent.connect", json!({})).await;
    let (chat, reply) = send(&client, None, "hello").await;
    let m = finished(&client, &chat, &reply).await;
    assert_eq!(m["state"], "done", "{m}");
    assert_eq!(call(&client, "agent.delete", json!({ "chatId": chat })).await["agentCopyDeleted"], true);

    let runs = core.runs();
    for kind in ["--version", "--help", "-p", "purge"] {
        assert!(runs.iter().any(|r| args(r)[0] == kind), "no {kind} run: {runs:?}");
    }
    for run in &runs {
        let names: Vec<String> = run["env"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_ascii_uppercase()).collect();
        for name in DROPPED {
            assert!(!names.iter().any(|n| n == name), "{name} reached {:?}", args(run));
        }
        for name in KEPT {
            assert!(names.iter().any(|n| n == name), "{name} missing for {:?}", args(run));
        }
    }
}

#[tokio::test]
async fn a_first_message_stopped_before_any_reply_starts_a_new_session() {
    let (core, client) = connected().await;
    let stopped_early = |prompts: usize| {
        let (core, client) = (&core, &client);
        async move {
            let (chat, reply) = send(client, None, "pause").await;
            let deadline = Instant::now() + Duration::from_secs(10);
            while core.prompts().len() < prompts {
                assert!(Instant::now() < deadline, "the agent did not start");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Long enough for the start message to have been read.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(call(client, "agent.stop", json!({ "chatId": chat })).await["stopped"], true);
            let m = finished(client, &chat, &reply).await;
            assert_eq!((&m["state"], &m["text"]), (&json!("stopped"), &json!("")), "{m}");
            chat
        }
    };

    let chat = stopped_early(1).await;
    let (_, next) = send(&client, Some(&chat), "hello").await;
    let m = finished(&client, &chat, &next).await;
    assert_eq!(m["state"], "done", "{m}");
    let runs = core.prompts();
    assert_eq!(value_of(&runs[1], "--resume"), None, "there is no session to continue yet");
    // From here on the chat has one.
    let (_, third) = send(&client, Some(&chat), "hello").await;
    let m = finished(&client, &chat, &third).await;
    assert_eq!(m["state"], "done", "{m}");
    assert!(value_of(core.prompts().last().unwrap(), "--resume").is_some());

    // Deleting such a chat still asks the agent to remove what it saved.
    let chat = stopped_early(4).await;
    let folder = core.prompts().last().unwrap()["cwd"].as_str().unwrap().to_string();
    assert_eq!(call(&client, "agent.delete", json!({ "chatId": chat })).await["agentCopyDeleted"], true);
    let purge = core.runs().into_iter().rfind(|r| args(r)[0] == "purge").expect("no purge run");
    assert_eq!(Path::new(&args(&purge)[2]).file_name(), Path::new(&folder).file_name());
    assert!(args(&purge)[2].contains(&chat), "{purge}");
}

#[tokio::test]
async fn found_but_not_connected_refuses_to_send() {
    let mut core = Core::new();
    let client = core.start().await;

    let status = call(&client, "agent.status", json!({})).await;
    assert_eq!(status["connected"], Value::Null, "{status}");
    let agent = claude(&status);
    assert_eq!(agent["name"], "Claude Code");
    assert_eq!(agent["found"], true, "{agent}");
    assert_eq!(agent["usable"], true, "{agent}");
    assert_eq!(agent["problem"], Value::Null, "{agent}");
    assert!(agent["version"].as_str().is_some_and(|v| v.contains("2.1.337")), "{agent}");
    assert!(agent["destination"].as_str().is_some_and(|d| d.contains("anthropic")), "{agent}");
    assert!(agent["notice"].as_str().is_some_and(|n| n.contains("Anthropic")), "{agent}");

    let why = refused(&client, "agent.send", json!({ "text": "hello" })).await;
    assert!(why.to_lowercase().contains("connect"), "{why}");
    assert_eq!(call(&client, "agent.chats", json!({})).await, json!([]));
    assert!(core.prompts().is_empty(), "no conversation process before connecting");
    assert!(network_log(&client).await.is_empty(), "status sends nothing");
}

#[tokio::test]
async fn an_old_version_is_refused() {
    let mut core = Core::new();
    std::fs::write(core.path("home").join("fake-agent.old"), "").unwrap();
    let client = core.start().await;

    let status = call(&client, "agent.status", json!({})).await;
    let agent = claude(&status);
    assert_eq!(agent["found"], true, "{agent}");
    assert_eq!(agent["usable"], false, "{agent}");
    assert_eq!(agent["problem"], "too-old", "{agent}");
    assert!(agent["help"].as_str().is_some_and(|h| !h.is_empty()), "{agent}");

    refused(&client, "agent.connect", json!({})).await;
    assert_eq!(call(&client, "agent.status", json!({})).await["connected"], Value::Null);
    refused(&client, "agent.send", json!({ "text": "hello" })).await;
    assert!(core.prompts().is_empty(), "never run unrestricted");
}

#[tokio::test]
async fn a_reply_arrives_in_pieces_and_the_next_message_resumes() {
    let mut core = Core::new();
    let client = core.start().await;
    let watcher = Client::connect(&core.socket).await.unwrap();
    let mut events = watcher.subscribe(&["agent.", "network.request"]).await.unwrap();
    call(&client, "agent.connect", json!({})).await;

    let (chat, reply) = send(&client, None, "hello").await;
    let mut partial = Vec::new();
    let done = loop {
        let got = call(&client, "agent.chat", json!({ "chatId": chat })).await;
        let m = got["messages"].as_array().unwrap().iter().find(|m| m["id"] == reply.as_str()).unwrap().clone();
        if m["state"] != "streaming" {
            break m;
        }
        assert_eq!(got["running"], true, "{got}");
        let text = m["text"].as_str().unwrap().to_string();
        if !text.is_empty() && partial.last() != Some(&text) {
            partial.push(text);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["role"], "agent");
    assert_eq!(done["error"], Value::Null);
    let full = done["text"].as_str().unwrap().to_string();
    assert_eq!(full, "This is a reply from the fake agent. It arrives in pieces.", "thinking must be left out");
    assert!(partial.len() >= 2, "agent.chat showed no partial text: {partial:?}");
    assert!(partial.iter().all(|p| full.starts_with(p.as_str())), "{partial:?}");

    let got = call(&client, "agent.chat", json!({ "chatId": chat })).await;
    assert_eq!(got["running"], false, "{got}");
    assert_eq!(got["messages"][0]["role"], "user");
    assert_eq!(got["messages"][0]["text"], format!("hello {SECRET}"));
    assert_eq!(got["messages"][0]["state"], "done");
    assert!(got["createdAt"].as_i64().unwrap() > 0 && got["updatedAt"].as_i64().unwrap() >= got["createdAt"].as_i64().unwrap());

    // The events: the chat appeared, the reply came in pieces.
    let (mut streamed, mut pieces, mut created, mut state_seen) = (String::new(), 0, false, false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while streamed.len() < full.len() || !created {
        let left = deadline.saturating_duration_since(Instant::now());
        let e = tokio::time::timeout(left, events.recv()).await.unwrap_or_else(|_| panic!("events missing; got {streamed:?}, created {created}")).unwrap();
        match e["type"].as_str().unwrap() {
            "agent.delta" => {
                assert_eq!(e["chatId"], chat.as_str());
                assert_eq!(e["messageId"], reply.as_str());
                assert_eq!(e["offset"].as_u64(), Some(streamed.len() as u64), "{e}");
                streamed.push_str(e["text"].as_str().unwrap());
                pieces += 1;
            }
            "agent.changed" => created |= e["chatId"] == chat.as_str() && e["change"] == "created",
            "agent.state" => state_seen |= e["connected"] == "claude-code",
            "network.request" => assert!(!e.to_string().contains(SECRET), "{e}"),
            _ => {}
        }
    }
    assert_eq!(streamed, full);
    assert!(pieces >= 2, "one piece only");
    assert!(state_seen, "no agent.state after connect");

    let (same, second) = send(&client, Some(&chat), "and again").await;
    assert_eq!(same, chat);
    let second = finished(&client, &chat, &second).await;
    assert_eq!(second["state"], "done", "{second}");
    assert!(second["text"].as_str().unwrap().starts_with("Continuing the same chat."), "{second}");

    let chats = call(&client, "agent.chats", json!({})).await;
    assert_eq!(chats.as_array().unwrap().len(), 1, "{chats}");
    assert_eq!(chats[0]["id"], chat.as_str());
    assert_eq!(chats[0]["running"], false);
    assert!(chats[0]["title"].as_str().is_some_and(|t| !t.is_empty()), "{chats}");
    let got = call(&client, "agent.chat", json!({ "chatId": chat })).await;
    assert_eq!(got["messages"].as_array().unwrap().len(), 4);

    let runs = core.prompts();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(value_of(&runs[0], "--resume"), None);
    assert!(value_of(&runs[1], "--resume").is_some_and(|s| !s.is_empty()), "{runs:?}");
    assert_eq!(runs[0]["cwd"], runs[1]["cwd"], "one folder per chat");
    let cwd = PathBuf::from(runs[0]["cwd"].as_str().unwrap());
    let data = core.path("data").canonicalize().unwrap();
    assert!(cwd.canonicalize().unwrap().starts_with(&data), "{cwd:?} is not inside the data folder");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&cwd).unwrap().permissions().mode() & 0o077, 0, "the chat folder is private");
    }
    for run in &runs {
        let a = args(run);
        for option in ["--restricted", "--strict-mcp-config", "--disable-slash-commands", "--no-chrome", "--include-partial-messages", "--verbose"] {
            assert!(a.iter().any(|x| x == option), "{option} missing: {a:?}");
        }
        assert_eq!(value_of(run, "--tools").as_deref(), Some(""), "{a:?}");
        assert_eq!(value_of(run, "--setting-sources").as_deref(), Some(""), "{a:?}");
        assert_eq!(value_of(run, "--permission-mode").as_deref(), Some("dontAsk"), "{a:?}");
        assert_eq!(value_of(run, "--permission-prompts").as_deref(), Some("none"), "{a:?}");
        assert_eq!(value_of(run, "--output-format").as_deref(), Some("stream-json"), "{a:?}");
        assert!(value_of(run, "--system-prompt").is_some_and(|p| p.len() > 50), "{a:?}");
        assert!(!a.iter().any(|x| x == "--add-dir" || x.contains("dangerously") || x.contains(SECRET)), "{a:?}");
    }
}

#[tokio::test]
async fn one_reply_at_a_time_and_stop_ends_the_whole_tree() {
    let (core, client) = connected().await;
    let (chat, reply, pid, child) = slow(&core, &client, None).await;

    for params in [json!({ "text": "hello" }), json!({ "text": "hello", "chatId": chat })] {
        let err = client.call("agent.send", params).await.unwrap_err();
        assert_eq!(err.code, codes::BUSY, "{}", err.message);
        assert!(err.message.contains("busy"), "{}", err.message);
    }
    assert_eq!(core.prompts().len(), 1);
    assert_eq!(call(&client, "agent.chats", json!({})).await.as_array().unwrap().len(), 1, "a refused send makes no chat");
    assert_eq!(call(&client, "agent.chats", json!({})).await[0]["running"], true);

    let asked = Instant::now();
    assert_eq!(call(&client, "agent.stop", json!({ "chatId": chat })).await["stopped"], true);
    gone(&[pid, child], Duration::from_secs(2).saturating_sub(asked.elapsed())).await;
    let stopped = finished(&client, &chat, &reply).await;
    assert!(asked.elapsed() < Duration::from_secs(2), "stop took {:?}", asked.elapsed());
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    assert!(stopped["text"].as_str().unwrap().contains("slow reply"), "received text is kept: {stopped}");
    assert_eq!(call(&client, "agent.chat", json!({ "chatId": chat })).await["running"], false);
    assert_eq!(call(&client, "agent.stop", json!({ "chatId": chat })).await["stopped"], false);

    let (_, next) = send(&client, Some(&chat), "hello").await;
    let next = finished(&client, &chat, &next).await;
    assert_eq!(next["state"], "done", "{next}");
    assert!(value_of(core.prompts().last().unwrap(), "--resume").is_some(), "the stopped chat continues its session");
}

#[tokio::test]
async fn chats_survive_a_restart_and_a_running_reply_is_stopped() {
    let (mut core, client) = connected().await;
    let (first, first_reply) = send(&client, None, "hello").await;
    let first_done = finished(&client, &first, &first_reply).await;
    let (chat, reply, pid, child) = slow(&core, &client, None).await;

    core.shutdown(&client).await;
    gone(&[pid, child], Duration::from_millis(500)).await;

    let client = core.start().await;
    assert_eq!(call(&client, "agent.status", json!({})).await["connected"], "claude-code");
    let chats = call(&client, "agent.chats", json!({})).await;
    let ids: Vec<&str> = chats.as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [chat.as_str(), first.as_str()], "newest first");
    assert!(chats.as_array().unwrap().iter().all(|c| c["running"] == false), "{chats}");
    assert_eq!(message(&client, &first, &first_reply).await, first_done);
    let m = message(&client, &chat, &reply).await;
    assert_eq!(m["state"], "stopped", "{m}");
    assert!(m["text"].as_str().unwrap().contains("slow reply"), "{m}");
    assert_eq!(core.prompts().len(), 2, "nothing is restarted by itself");
}

#[tokio::test]
async fn a_reply_left_streaming_by_a_crash_becomes_stopped() {
    let (mut core, client) = connected().await;
    let (chat, reply, pid, child) = slow(&core, &client, None).await;
    // Text is saved about once a second.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    core.kill();
    // What the killed core could not end is this test's to clean up.
    for p in [pid, child] {
        if is_our_fake(p) {
            kill_pid(p);
        }
    }

    let client = core.start().await;
    let m = message(&client, &chat, &reply).await;
    assert_eq!(m["state"], "stopped", "{m}");
    assert!(m["text"].as_str().unwrap().contains("slow reply"), "received text is kept: {m}");
    assert_eq!(call(&client, "agent.chat", json!({ "chatId": chat })).await["running"], false);
    let (_, next) = send(&client, Some(&chat), "hello").await;
    let m = finished(&client, &chat, &next).await;
    assert_eq!(m["state"], "done", "{m}");
}

#[tokio::test]
async fn delete_removes_the_chat_and_the_agents_copy() {
    let (core, client) = connected().await;
    let (keep, keep_reply) = send(&client, None, "hello").await;
    finished(&client, &keep, &keep_reply).await;
    let (chat, reply) = send(&client, None, "hello").await;
    finished(&client, &chat, &reply).await;
    let folder = PathBuf::from(core.prompts()[1]["cwd"].as_str().unwrap());
    assert_ne!(core.prompts()[0]["cwd"], core.prompts()[1]["cwd"], "each chat has its own folder");
    assert!(folder.is_dir());

    let deleted = call(&client, "agent.delete", json!({ "chatId": chat })).await;
    assert_eq!(deleted["deleted"], true, "{deleted}");
    assert_eq!(deleted["agentCopyDeleted"], true, "{deleted}");
    let purges: Vec<Vec<String>> = core.runs().iter().map(args).filter(|a| a.first().is_some_and(|f| f == "purge")).collect();
    assert_eq!(purges.len(), 1, "{purges:?}");
    assert_eq!(purges[0].len(), 3, "{purges:?}");
    assert_eq!(purges[0][1], "--yes");
    assert_eq!(Path::new(&purges[0][2]), folder, "exactly that chat's folder");
    assert!(!folder.exists(), "the chat folder is gone");
    refused(&client, "agent.chat", json!({ "chatId": chat })).await;
    let chats = call(&client, "agent.chats", json!({})).await;
    assert_eq!(chats.as_array().unwrap().len(), 1, "{chats}");
    assert_eq!(chats[0]["id"], keep.as_str());

    // Deleting a running chat stops it first.
    let (running, _, pid, child) = slow(&core, &client, None).await;
    assert_eq!(call(&client, "agent.delete", json!({ "chatId": running })).await["deleted"], true);
    gone(&[pid, child], Duration::from_secs(2)).await;
    refused(&client, "agent.chat", json!({ "chatId": running })).await;
    assert_eq!(call(&client, "agent.chats", json!({})).await.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn disconnect_stops_and_refuses_but_keeps_the_chats() {
    let (core, client) = connected().await;
    let (chat, reply, pid, child) = slow(&core, &client, None).await;

    let status = call(&client, "agent.disconnect", json!({})).await;
    assert_eq!(status["connected"], Value::Null, "{status}");
    gone(&[pid, child], Duration::from_secs(2)).await;
    let m = finished(&client, &chat, &reply).await;
    assert_eq!(m["state"], "stopped", "{m}");
    refused(&client, "agent.send", json!({ "text": "hello" })).await;
    refused(&client, "agent.send", json!({ "text": "hello", "chatId": chat })).await;
    assert_eq!(core.prompts().len(), 1);
    assert_eq!(call(&client, "agent.chats", json!({})).await.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn bad_requests_start_no_process() {
    let (core, client) = connected().await;
    refused(&client, "agent.send", json!({ "text": "" })).await;
    refused(&client, "agent.send", json!({ "text": "  \n " })).await;
    refused(&client, "agent.send", json!({ "text": "hello", "chatId": "no-such-chat" })).await;
    refused(&client, "agent.send", json!({ "text": "hello", "chatId": "../../outside" })).await;
    refused(&client, "agent.chat", json!({ "chatId": "no-such-chat" })).await;
    refused(&client, "agent.delete", json!({ "chatId": "../../outside" })).await;
    refused(&client, "agent.connect", json!({ "agent": "no-such-agent" })).await;
    assert!(core.prompts().is_empty());
    assert!(!core.runs().iter().any(|r| args(r).first().is_some_and(|a| a == "purge")));
    assert_eq!(call(&client, "agent.chats", json!({})).await, json!([]));
}

#[tokio::test]
async fn the_network_log_has_one_entry_per_message_and_no_text() {
    let (mut core, client) = connected().await;
    assert!(network_log(&client).await.is_empty(), "connecting sends nothing");
    let (chat, reply) = send(&client, None, "hello").await;
    finished(&client, &chat, &reply).await;
    let (_, reply) = send(&client, Some(&chat), "crash").await;
    finished(&client, &chat, &reply).await;
    call(&client, "agent.status", json!({})).await;

    // The log is written beside the reply: give it a moment.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = network_log(&client).await;
    assert_eq!(log.len(), 2, "{log:?}");
    for entry in &log {
        assert!(entry["host"].as_str().is_some_and(|h| h.contains("api.anthropic.com")), "{entry}");
        assert!(entry["at"].as_i64().is_some_and(|at| at > 0), "{entry}");
        assert!(entry["why"].as_str().is_some_and(|w| !w.is_empty()), "{entry}");
        assert!(!entry.to_string().contains(SECRET), "{entry}");
    }
    core.shutdown(&client).await;
    assert!(!core.stderr().contains(SECRET), "message text in ltcd's output");
}

#[tokio::test]
async fn crash_garbage_and_tools_fail_the_reply_and_keep_the_chat() {
    let (mut core, client) = connected().await;
    let mut chat: Option<String> = None;
    for word in ["crash", "garbage", "tools"] {
        let (id, reply) = send(&client, chat.as_deref(), word).await;
        let started = Instant::now();
        let m = finished(&client, &id, &reply).await;
        assert_eq!(m["state"], "failed", "{word}: {m}");
        let error = m["error"].as_str().unwrap_or_default();
        assert!(error.len() > 10 && !error.contains(SECRET), "{word}: {m}");
        let got = call(&client, "agent.chat", json!({ "chatId": id })).await;
        assert_eq!(got["running"], false, "{word}: {got}");
        if word == "crash" {
            assert_eq!(m["text"], "This is ", "text received before the crash is kept");
        }
        if word == "tools" {
            // The fake waits 5 s after announcing its tool: it must not get that long.
            assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
            assert_eq!(m["text"], "", "{m}");
            gone(&[core.prompts().last().unwrap()["pid"].as_u64().unwrap()], Duration::from_secs(1)).await;
        }
        chat = Some(id);
    }
    let chat = chat.unwrap();
    let (_, reply) = send(&client, Some(&chat), "hello").await;
    let m = finished(&client, &chat, &reply).await;
    assert_eq!(m["state"], "done", "the chat still works: {m}");
    assert_eq!(call(&client, "agent.chats", json!({})).await.as_array().unwrap().len(), 1);
    core.shutdown(&client).await;
    assert!(!core.stderr().contains(SECRET), "{}", core.stderr());
}

// ------------------------------------------------- an `env` block in Claude Code's files

/// Stands for names and values inside a block: nothing may ever repeat it.
const INSIDE: &str = "heron-basalt-5150";

/// A core whose `CLAUDE_CONFIG_DIR` is its own `config` folder, or unset.
fn core_with(config_dir: bool) -> Core {
    let mut core = Core::new();
    if config_dir {
        let dir = core.path("config").display().to_string();
        core.env.push(("CLAUDE_CONFIG_DIR".into(), dir));
    } else {
        // Not the one of whoever runs the tests.
        core.env.push(("CLAUDE_CONFIG_DIR".into(), String::new()));
    }
    core
}

fn write(core: &Core, relative: &str, text: &str) {
    let path = core.path(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn block() -> String {
    format!(r#"{{"other":true,"env":{{"{INSIDE}":"{INSIDE}"}}}}"#)
}

fn assert_nothing_inside_below(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_nothing_inside_below(&path);
        } else if let Ok(bytes) = std::fs::read(&path) {
            assert!(!String::from_utf8_lossy(&bytes).contains(INSIDE), "{path:?}");
        }
    }
}

/// Where a refusal about Claude Code's files sends people.
const REFUSAL_URL: &str = "https://github.com/Local-transcript/landing/wiki/Agent-Chat#when-chat-is-refused";

/// The refusal as `agent.status` words it, checked. `names` is the key the
/// sentence names.
async fn blocked_help(client: &Client, core: &Core, file: &str, names: &str, problem: &str, connected: Value) -> String {
    let status = call(client, "agent.status", json!({})).await;
    assert!(!status.to_string().contains(INSIDE), "{status}");
    assert_eq!(status["connected"], connected, "{status}");
    let agent = claude(&status);
    assert_eq!((&agent["found"], &agent["usable"], &agent["problem"]), (&json!(true), &json!(false), &json!(problem)), "{agent}");
    assert!(agent["version"].as_str().is_some_and(|v| v.contains("2.1.337")), "{agent}");
    let help = agent["help"].as_str().unwrap().to_string();
    let name = Path::new(file).file_name().unwrap().to_str().unwrap();
    assert!(help.contains(name), "{help}");
    assert!(help.contains(names), "{help}");
    assert_eq!(agent["helpUrl"], REFUSAL_URL, "{agent}");
    assert!(help.contains(&core.dir.path().display().to_string()), "{help}");
    help
}

/// Refused at connect; then, added after connecting, refused at send with
/// nothing started, noted or changed. Everything else keeps working.
async fn a_block_in(file: &str, config_dir: bool, problem: &str) {
    a_refusal(file, config_dir, problem, &block(), "`env`").await;
}

async fn a_refusal(file: &str, config_dir: bool, problem: &str, content: &str, names: &str) {
    let mut core = core_with(config_dir);
    write(&core, file, content);
    let client = core.start().await;
    let watcher = Client::connect(&core.socket).await.unwrap();
    let mut events = watcher.subscribe(&["agent.", "network.request"]).await.unwrap();

    let help = blocked_help(&client, &core, file, names, problem, Value::Null).await;
    assert_eq!(refused(&client, "agent.connect", json!({})).await, help);
    refused(&client, "agent.send", json!({ "text": "hello" })).await;
    assert_eq!(call(&client, "agent.status", json!({})).await["connected"], Value::Null);
    assert!(core.prompts().is_empty());
    assert!(network_log(&client).await.is_empty());
    assert_eq!(call(&client, "agent.chats", json!({})).await, json!([]));

    std::fs::remove_file(core.path(file)).unwrap();
    call(&client, "agent.connect", json!({})).await;
    let (chat, reply) = send(&client, None, "hello").await;
    let m = finished(&client, &chat, &reply).await;
    assert_eq!(m["state"], "done", "{m}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = network_log(&client).await;
    let chats = call(&client, "agent.chats", json!({})).await;
    let shown = call(&client, "agent.chat", json!({ "chatId": chat })).await;

    write(&core, file, content);
    // Without asking for the status first: `send` looks by itself.
    let why = refused(&client, "agent.send", json!({ "text": "hello", "chatId": chat })).await;
    assert_eq!(why, blocked_help(&client, &core, file, names, problem, json!("claude-code")).await);
    assert_eq!(refused(&client, "agent.send", json!({ "text": "hello" })).await, why);
    assert_eq!(refused(&client, "agent.connect", json!({})).await, why);
    assert_eq!(core.prompts().len(), 1, "no reply process");
    assert_eq!(network_log(&client).await, log, "no network entry");
    assert_eq!(call(&client, "agent.chats", json!({})).await, chats, "no new or changed chat");
    assert_eq!(call(&client, "agent.chat", json!({ "chatId": chat })).await, shown);

    assert_eq!(call(&client, "agent.delete", json!({ "chatId": chat })).await["agentCopyDeleted"], true);
    assert_eq!(call(&client, "agent.disconnect", json!({})).await["connected"], Value::Null);
    assert_eq!(call(&client, "agent.chats", json!({})).await, json!([]));

    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
        assert!(!event.to_string().contains(INSIDE), "{event}");
    }
    core.shutdown(&client).await;
    assert!(!core.stderr().contains(INSIDE), "{}", core.stderr());
    assert_nothing_inside_below(&core.path("data"));
}

#[tokio::test]
async fn an_env_block_in_the_home_state_file_is_refused() {
    a_block_in("home/.claude.json", false, "blocked-settings").await;
}

#[tokio::test]
async fn an_env_block_in_the_config_dir_state_file_is_refused() {
    a_block_in("config/.claude.json", true, "blocked-settings").await;
}

#[tokio::test]
async fn an_env_block_in_the_older_state_file_is_refused() {
    a_block_in("home/.claude/.config.json", false, "blocked-settings").await;
}

#[tokio::test]
async fn an_env_block_in_the_older_state_file_in_the_config_dir_is_refused() {
    a_block_in("config/.config.json", true, "blocked-settings").await;
}

#[tokio::test]
async fn an_env_block_in_the_stored_company_rules_is_refused() {
    a_block_in("home/.claude/remote-settings.json", false, "blocked-company").await;
}

#[tokio::test]
async fn an_env_block_in_the_stored_company_rules_in_the_config_dir_is_refused() {
    a_block_in("config/remote-settings.json", true, "blocked-company").await;
}

#[tokio::test]
async fn an_env_block_in_the_stored_sign_in_rules_is_refused() {
    a_block_in("home/.claude/state/hybrid-settings.json", false, "blocked-company").await;
}

// The system's own company folder cannot be written by a test: the stored copy
// stands for every company file (`files.rs` covers each).
#[tokio::test]
async fn a_company_helper_is_refused() {
    let content = format!(r#"{{"policyHelper":{{"path":"{INSIDE}"}}}}"#);
    a_refusal("home/.claude/remote-settings.json", false, "blocked-company", &content, "`policyHelper`").await;
}

#[tokio::test]
async fn a_block_written_inside_company_helpers_is_refused() {
    let content = format!(r#"{{"policyHelpers":{{"a":{}}}}}"#, block());
    a_refusal("config/remote-settings.json", true, "blocked-company", &content, "`policyHelpers`").await;
}

// -------------------------------------------------------- Omarchy's accounts

#[cfg(unix)]
fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A core whose `claude` is a stand-in for Omarchy's launcher, with a switcher
/// that answers with the file `answer` and a made-up account list.
#[cfg(unix)]
fn omarchy() -> Core {
    let mut core = core_with(false);
    core.claude_bin = core.path("claude");
    core.env.push(("XDG_STATE_HOME".into(), core.path("state").display().to_string()));
    script(&core.claude_bin, &format!("# stands for: exec omarchy-agent-account-exec claude\nexec '{}' \"$@\"", fake_agent().display()));
    let answer = core.path("answer");
    script(&core.path("path").join("omarchy-agent-account-home"), &format!("exec /bin/cat '{}'", answer.display()));
    use_account(&core, "main", "");
    core
}

#[cfg(unix)]
fn use_account(core: &Core, id: &str, folder: &str) {
    write(core, "state/omarchy/agents/accounts/claude.json", &format!(r#"{{"active":"{id}","accounts":[]}}"#));
    write(core, "answer", &format!("{folder}\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_chat_stays_with_its_account() {
    const OTHER: &str = "This chat was started with another Claude account";
    let mut core = omarchy();
    let client = core.start().await;
    call(&client, "agent.connect", json!({})).await;
    let (chat, reply) = send(&client, None, "hello").await;
    assert_eq!(finished(&client, &chat, &reply).await["state"], "done");
    for run in core.runs() {
        let env = run["env"].to_string();
        assert!(env.contains("OMARCHY_AGENT_CLAUDE_HOME") && !env.contains("CLAUDE_CONFIG_DIR"), "{run}");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Another account, whose sign-in the switch moved into the main folder.
    use_account(&core, "second", "");
    let (log, shown) = (network_log(&client).await, call(&client, "agent.chat", json!({ "chatId": chat })).await);
    let chats = call(&client, "agent.chats", json!({})).await;
    let why = refused(&client, "agent.send", json!({ "text": "hello", "chatId": chat })).await;
    assert!(why.starts_with(OTHER), "{why}");
    assert_eq!(core.prompts().len(), 1, "no reply process");
    assert_eq!(network_log(&client).await, log, "no network entry");
    assert_eq!(call(&client, "agent.chats", json!({})).await, chats);
    assert_eq!(call(&client, "agent.chat", json!({ "chatId": chat })).await, shown);

    // A new chat is the second account's own; the first one works again later.
    let (other, reply) = send(&client, None, "hello").await;
    assert_eq!(finished(&client, &other, &reply).await["state"], "done");
    use_account(&core, "main", "");
    assert!(refused(&client, "agent.send", json!({ "text": "hello", "chatId": other })).await.starts_with(OTHER));
    let (_, reply) = send(&client, Some(&chat), "hello").await;
    assert_eq!(finished(&client, &chat, &reply).await["state"], "done");
    assert_eq!(call(&client, "agent.delete", json!({ "chatId": other })).await["agentCopyDeleted"], true);
}

#[cfg(unix)]
#[tokio::test]
async fn the_active_account_is_checked_and_no_answer_refuses() {
    let mut core = omarchy();
    let second = core.path("second").display().to_string();
    write(&core, "second/keep", "");
    use_account(&core, "second", &second);
    let client = core.start().await;
    call(&client, "agent.connect", json!({})).await;
    let (chat, reply) = send(&client, None, "hello").await;
    assert_eq!(finished(&client, &chat, &reply).await["state"], "done");
    assert!(core.prompts()[0]["env"].to_string().contains("CLAUDE_CONFIG_DIR"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = network_log(&client).await;
    let shown = call(&client, "agent.chat", json!({ "chatId": chat })).await;

    // A block in that account's folder.
    write(&core, "second/.claude.json", &block());
    let why = blocked_help(&client, &core, "second/.claude.json", "`env`", "blocked-settings", json!("claude-code")).await;
    assert_eq!(refused(&client, "agent.send", json!({ "text": "hello", "chatId": chat })).await, why);
    std::fs::remove_file(core.path("second/.claude.json")).unwrap();

    // A switcher that cannot answer: not even the version is asked.
    std::fs::remove_file(core.path("answer")).unwrap();
    let runs = core.runs().len();
    let status = call(&client, "agent.status", json!({})).await;
    let agent = claude(&status);
    assert_eq!((&agent["usable"], &agent["problem"], &agent["version"]), (&json!(false), &json!("blocked-settings"), &Value::Null), "{agent}");
    assert_eq!(agent["helpUrl"], REFUSAL_URL, "{agent}");
    let why = agent["help"].as_str().unwrap();
    assert!(why.contains("which Claude account is in use"), "{why}");
    assert_eq!(refused(&client, "agent.connect", json!({})).await, why);
    assert_eq!(refused(&client, "agent.send", json!({ "text": "hello" })).await, why);
    assert_eq!(refused(&client, "agent.send", json!({ "text": "hello", "chatId": chat })).await, why);
    assert_eq!(core.runs().len(), runs, "nothing started");
    assert_eq!(network_log(&client).await, log, "no network entry");
    assert_eq!(call(&client, "agent.chat", json!({ "chatId": chat })).await, shown);

    // Delete still cleans the chat's own account.
    assert_eq!(call(&client, "agent.delete", json!({ "chatId": chat })).await["agentCopyDeleted"], true);
    assert_eq!(core.runs().last().map(|r| args(r)[0].clone()).as_deref(), Some("purge"));
    assert!(core.runs().last().unwrap()["env"].to_string().contains("CLAUDE_CONFIG_DIR"));
}

#[cfg(unix)]
#[tokio::test]
async fn an_own_script_in_front_of_the_launcher_hides_no_account() {
    let mut core = omarchy();
    // Nothing in it names the launcher.
    script(&core.claude_bin, &format!("exec '{}' \"$@\"", fake_agent().display()));
    let second = core.path("second").display().to_string();
    write(&core, "second/keep", "");
    let client = core.start().await;
    call(&client, "agent.connect", json!({})).await;
    let (older, reply) = send(&client, None, "hello").await;
    assert_eq!(finished(&client, &older, &reply).await["state"], "done");
    tokio::time::sleep(Duration::from_millis(300)).await;

    // A second account becomes active, with a risky setting.
    use_account(&core, "second", &second);
    write(&core, "second/.claude.json", &block());
    let log = network_log(&client).await;
    let why = blocked_help(&client, &core, "second/.claude.json", "`env`", "blocked-settings", json!("claude-code")).await;
    assert_eq!(refused(&client, "agent.send", json!({ "text": "hello" })).await, why);
    assert_eq!(refused(&client, "agent.send", json!({ "text": "hello", "chatId": older })).await, why);
    assert_eq!(core.prompts().len(), 1, "nothing sent");
    assert_eq!(network_log(&client).await, log, "no network entry");

    // Without the setting: the older chat is another account's, a new one is pinned.
    std::fs::remove_file(core.path("second/.claude.json")).unwrap();
    let refusal = refused(&client, "agent.send", json!({ "text": "hello", "chatId": older })).await;
    assert!(refusal.starts_with("This chat was started with another Claude account"), "{refusal}");
    assert_eq!(core.prompts().len(), 1, "nothing sent");
    let (chat, reply) = send(&client, None, "hello").await;
    assert_eq!(finished(&client, &chat, &reply).await["state"], "done");
    let env = core.prompts()[1]["env"].to_string();
    assert!(env.contains("CLAUDE_CONFIG_DIR") && env.contains("OMARCHY_AGENT_CLAUDE_HOME"), "{env}");
}

#[tokio::test]
async fn an_empty_env_block_changes_nothing() {
    let mut core = core_with(true);
    for file in ["home/.claude.json", "home/.claude/.config.json", "config/.claude.json", "config/remote-settings.json"] {
        write(&core, file, r#"{"env":{},"other":{"env":{"A":"1"}}}"#);
    }
    let client = core.start().await;
    let status = call(&client, "agent.connect", json!({})).await;
    assert_eq!(claude(&status)["problem"], Value::Null, "{status}");
    let (chat, reply) = send(&client, None, "hello").await;
    let m = finished(&client, &chat, &reply).await;
    assert_eq!(m["state"], "done", "{m}");
}

#[tokio::test]
async fn a_file_that_cannot_be_understood_is_refused() {
    let mut core = core_with(false);
    let client = core.start().await;
    call(&client, "agent.connect", json!({})).await;
    for (file, problem) in [("home/.claude.json", "blocked-settings"), ("home/.claude/remote-settings.json", "blocked-company")] {
        write(&core, file, &format!("{{ {INSIDE}"));
        let why = refused(&client, "agent.send", json!({ "text": "hello" })).await;
        assert!(why.contains("could not be read or understood") && !why.contains(INSIDE), "{why}");
        let status = call(&client, "agent.status", json!({})).await;
        assert_eq!(claude(&status)["problem"], problem, "{status}");
        assert_eq!(claude(&status)["help"], why.as_str());
        std::fs::remove_file(core.path(file)).unwrap();
    }
    assert!(core.prompts().is_empty());
    assert!(network_log(&client).await.is_empty());
    assert_eq!(call(&client, "agent.chats", json!({})).await, json!([]));
}

#[tokio::test]
async fn a_reply_that_uses_a_search_fails_at_once() {
    let (core, client) = connected().await;
    let (chat, reply) = send(&client, None, "search").await;
    let started = Instant::now();
    let m = finished(&client, &chat, &reply).await;
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(m["state"], "failed", "{m}");
    assert!(m["error"].as_str().is_some_and(|e| e.contains("other than text")), "{m}");
    assert_eq!(m["text"], "This is ", "{m}");
    gone(&[core.prompts()[0]["pid"].as_u64().unwrap()], Duration::from_secs(1)).await;
}

/// `agent.send` from an app that can show what the look actions do.
async fn ask(client: &Client, message: &str) -> (String, Value) {
    let sent = call(client, "agent.send", json!({ "text": format!("{message} {SECRET}"), "can": ["look"] })).await;
    let chat = sent["chatId"].as_str().unwrap().to_string();
    let reply = finished(client, &chat, sent["replyId"].as_str().unwrap()).await;
    (chat, reply)
}

/// (name, status) of the reply's lines.
fn lines(reply: &Value) -> Vec<(String, String)> {
    let actions = reply["actions"].as_array().cloned().unwrap_or_default();
    actions.iter().map(|a| (a["name"].as_str().unwrap().into(), a["status"].as_str().unwrap().into())).collect()
}

async fn allow(client: &Client) {
    let status = call(client, "agent.setSwitch", json!({ "group": "look", "on": true })).await;
    assert_eq!(status["switches"]["look"], true, "{status}");
}

/// What every `act:` mode of the fake agent leaves behind.
#[tokio::test]
#[allow(clippy::type_complexity)] // one table of cases
async fn each_look_action_mode_of_the_fake_agent() {
    let (core, client) = connected().await;
    let status = call(&client, "agent.status", json!({})).await;
    assert_eq!((&status["actions"], &status["switches"]["look"]), (&json!(["look"]), &Value::Null), "{status}");
    allow(&client).await;
    // (mode, the reply's end, its lines, a part of its error)
    let done = |name: &'static str| (name, "done");
    let refused = |name: &'static str| (name, "refused");
    let limit = "at most 10 actions";
    let not_ours = "tried something other than this app's actions";
    let five = [done("set"); 5];
    let cases: &[(&str, &str, &[(&str, &str)], &str)] = &[
        ("good", "done", &[done("set")], ""),
        ("dark", "done", &[done("use")], ""),
        ("two", "done", &[done("set"), done("set")], ""),
        ("save", "done", &[done("save")], ""),
        ("save", "done", &[refused("save")], ""),
        ("bad-value", "done", &[refused("set")], ""),
        ("unreadable", "done", &[refused("set")], ""),
        ("taken", "done", &[refused("save")], ""),
        ("three-refusals", "failed", &[refused("set"); 3], "after 3 actions"),
        ("limit-changes", "failed", &five, limit),
        ("limit-saves", "failed", &[done("save")], limit),
        ("limit-actions", "failed", &[], limit),
        ("unknown-tool", "failed", &[], not_ours),
        ("unknown-field", "failed", &[], not_ours),
        ("wrong-type", "failed", &[], not_ours),
        ("after-end", "done", &[], ""),
        ("fail-after", "failed", &[done("set")], "could not finish"),
        ("company", "done", &[("unavailable", "failed")], ""),
    ];
    for (mode, state, expected, error) in cases {
        // Each case from the standard look.
        call(&client, "look.set", json!({ "changes": {}, "partial": false })).await;
        let before = call(&client, "look.get", json!({})).await["look"].clone();
        let (_, reply) = ask(&client, &format!("act:{mode}")).await;
        assert_eq!(reply["state"], *state, "{mode}: {reply}");
        assert_eq!(lines(&reply), expected.iter().map(|(n, s)| (n.to_string(), s.to_string())).collect::<Vec<_>>(), "{mode}: {reply}");
        assert!(reply["error"].as_str().unwrap_or("").contains(error), "{mode}: {reply}");
        // Only a done change moves the look.
        let changed = expected.iter().any(|(n, s)| matches!(*n, "set" | "use") && *s == "done");
        assert_eq!(call(&client, "look.get", json!({})).await["look"] != before, changed, "{mode}");
    }
    assert!(core.prompts().iter().all(|run| value_of(run, "--mcp-config").is_some()));
}

#[tokio::test]
async fn without_can_and_with_the_switch_off_nothing_changes() {
    let (core, client) = connected().await;
    let before = call(&client, "look.get", json!({})).await;

    // An app from before the actions: the same request and the same answer as ever.
    let (chat, reply) = send(&client, None, "act:good").await;
    let reply = finished(&client, &chat, &reply).await;
    assert_eq!(reply["state"], "done", "{reply}");
    assert_eq!(reply["text"], "I can only answer in text here.");
    assert!(reply.get("actions").is_none(), "{reply}");
    let run = core.prompts().pop().unwrap();
    for option in ["--input-format", "--mcp-config", "--allowedTools"] {
        assert!(value_of(&run, option).is_none(), "{option}");
    }
    assert!(value_of(&run, "--system-prompt").unwrap().contains("You cannot change how the app looks"));
    // Also when the user allowed look changes earlier in a newer app.
    allow(&client).await;
    let (chat, reply) = send(&client, Some(&chat), "act:good").await;
    assert!(finished(&client, &chat, &reply).await.get("actions").is_none());
    assert_eq!(call(&client, "look.get", json!({})).await, before);

    // Switched off: the call is answered "off" and nothing is read or changed.
    call(&client, "agent.setSwitch", json!({ "group": "look", "on": false })).await;
    let (_, reply) = ask(&client, "act:two").await;
    assert_eq!(lines(&reply), [("set".to_string(), "off".to_string()), ("set".to_string(), "off".to_string())], "{reply}");
    assert_eq!(call(&client, "look.get", json!({})).await, before);
}

#[tokio::test]
async fn done_actions_and_their_undo_survive_a_failed_reply_and_a_restart() {
    let (mut core, client) = connected().await;
    allow(&client).await;
    let (chat, reply) = ask(&client, "act:fail-after").await;
    assert_eq!(reply["state"], "failed");
    let line = &reply["actions"][0];
    assert_eq!((&line["undoable"], &line["text"]), (&json!(true), &json!("Look changed: corners")), "{reply}");
    core.shutdown(&client).await;
    let client = core.start().await;
    let stored = message(&client, &chat, reply["id"].as_str().unwrap()).await;
    assert_eq!(stored["actions"][0], *line);
    assert_eq!(call(&client, "agent.status", json!({})).await["switches"]["look"], true);
    call(&client, "look.undo", json!({ "change": line["change"] })).await;
    let after = message(&client, &chat, reply["id"].as_str().unwrap()).await;
    assert_eq!((&after["actions"][0]["status"], &after["actions"][0]["undoable"]), (&json!("undone"), &json!(false)), "{after}");
    assert_eq!(call(&client, "look.get", json!({})).await["look"]["corners"], 0);
}
