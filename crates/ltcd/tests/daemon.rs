//! Drives a real `ltcd` over its socket, like any client would.
use std::process::{Child, Command};
use std::time::Duration;

use ltc_protocol::client::Client;
use serde_json::{json, Value};

struct Daemon {
    child: Child,
    socket: std::path::PathBuf,
    dir: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(clippy::zombie_processes)] // Daemon::drop kills and waits
async fn start() -> (Daemon, Client) {
    start_with(&[]).await
}

#[allow(clippy::zombie_processes)] // Daemon::drop kills and waits
async fn start_with(env: &[(&str, &str)]) -> (Daemon, Client) {
    let dir = tempfile::tempdir().unwrap();
    let socket = if cfg!(windows) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::path::PathBuf::from(format!(r"\\.\pipe\ltc-test-{}-{n}", std::process::id()))
    } else {
        dir.path().join("core.sock")
    };
    let child = Command::new(env!("CARGO_BIN_EXE_ltcd"))
        .env("LTC_SOCKET", &socket)
        .env("LTC_DATA_DIR", dir.path().join("data"))
        .env("LTC_MIRROR_DIR", dir.path().join("folders"))
        .env("LTC_MODELS_DIR", dir.path().join("models"))
        .envs(env.iter().copied())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if let Ok(c) = Client::connect(&socket).await {
            return (Daemon { child, socket, dir }, c);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("ltcd did not start");
}

#[tokio::test]
async fn meetings_round_trip_with_events_and_full_delete() {
    let (daemon, client) = start().await;
    let hello = client.call("core.hello", json!({})).await.unwrap();
    assert_eq!(hello["protocol"], ltc_protocol::PROTOCOL_VERSION);
    // The app replaces a running core older than this.
    assert_eq!(hello["version"], ltc_protocol::VERSION);

    let watcher = Client::connect(&daemon.socket).await.unwrap();
    let mut events = watcher.subscribe(&["meeting."]).await.unwrap();
    assert_eq!(events.recv().await.unwrap()["type"], "core.started");

    client
        .call("db.put", json!({ "store": "meetings", "value": { "id": "m1", "title": "Planning", "createdAt": 1 } }))
        .await
        .unwrap();
    let chunk = base64_of(b"OggS-audio");
    client
        .call("recordings.writeChunk", json!({ "request": { "meetingId": "m1", "track": "", "name": "000000.ogg", "dataBase64": chunk } }))
        .await
        .unwrap();
    let (_, audio) = client.call_raw("recordings.read", json!({ "meetingId": "m1" }), None).await.unwrap();
    assert_eq!(audio.unwrap(), b"OggS-audio");

    client.call("meetings.rename", json!({ "id": "m1", "title": "Q1 planning" })).await.unwrap();
    let got = client.call("meetings.get", json!({ "id": "m1" })).await.unwrap();
    assert_eq!(got["meeting"]["title"], "Q1 planning");

    client.call("meetings.delete", json!({ "id": "m1" })).await.unwrap();
    assert_eq!(client.call("meetings.list", json!({})).await.unwrap(), json!([]));
    assert!(!daemon.dir.path().join("data/recordings/meetings/m1").exists(), "audio must go with the meeting");

    let mut changes = Vec::new();
    while changes.len() < 3 {
        let e = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
        changes.push(e["change"].as_str().unwrap().to_string());
    }
    assert_eq!(changes, ["updated", "updated", "deleted"]);
}

#[tokio::test]
async fn errors_are_typed_and_a_second_core_refuses_to_start() {
    let (daemon, client) = start().await;
    let err = client.call("nope.nothing", json!({})).await.unwrap_err();
    assert_eq!(err.code, ltc_protocol::codes::METHOD_NOT_FOUND);
    // Fixed text: the desktop shell passes on the text, not the code.
    for method in ["nope.nothing", "agent.nothing"] {
        let err = client.call(method, json!({})).await.unwrap_err();
        assert!(err.message.starts_with("Unknown method"), "{method}: {}", err.message);
    }
    let err = client.call("meetings.get", json!({})).await.unwrap_err();
    assert_eq!(err.code, ltc_protocol::codes::INVALID_PARAMS);
    let err = client.call("meetings.get", json!({ "id": "missing" })).await.unwrap_err();
    assert_eq!(err.code, ltc_protocol::codes::FAILED);

    let second = Command::new(env!("CARGO_BIN_EXE_ltcd"))
        .env("LTC_SOCKET", &daemon.socket)
        .env("LTC_DATA_DIR", daemon.dir.path().join("data2"))
        .env("LTC_MIRROR_DIR", daemon.dir.path().join("folders2"))
        .output()
        .unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));
    // The first one still answers.
    assert_eq!(client.call("core.hello", json!({})).await.unwrap()["name"], Value::from("local-transcript-core"));
}

#[tokio::test]
async fn shutdown_removes_the_socket() {
    let (mut daemon, client) = start().await;
    client.call("core.shutdown", json!({ "whenIdle": true })).await.unwrap();
    let status = daemon.child.wait().unwrap();
    assert!(status.success());
    if cfg!(unix) {
        assert!(!daemon.socket.exists());
    }
}

/// A `core.shutdown` that lands while the core is between two waits must not be
/// lost. It happened in about one start in seven, so try many times, and fail
/// instead of hanging.
#[tokio::test]
async fn an_immediate_shutdown_is_never_lost() {
    for attempt in 0..40 {
        let (mut daemon, client) = start().await;
        client.call("core.shutdown", json!({ "whenIdle": true })).await.unwrap();
        let mut exited = None;
        for _ in 0..500 {
            exited = daemon.child.try_wait().unwrap();
            if exited.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(exited.is_some_and(|s| s.success()), "attempt {attempt}: ltcd did not stop: {exited:?}");
    }
}

fn base64_of(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// The settings file of the daemon's only user.
#[cfg(unix)]
fn settings_file(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let path = e.path();
        if path.is_dir() {
            settings_file(&path)
        } else {
            (e.file_name() == "settings.enc").then_some(path)
        }
    })
}

#[cfg(unix)]
#[tokio::test]
async fn settings_get_with_state_says_when_a_save_would_be_refused() {
    use std::os::unix::fs::PermissionsExt;
    let (daemon, client) = start().await;
    for colour in ["#old", "#new"] {
        client.call("settings.set", json!({ "key": "appearance", "value": colour })).await.unwrap();
    }
    let with_state = || client.call("settings.get", json!({ "withState": true }));
    let state = with_state().await.unwrap();
    assert_eq!(state, json!({ "values": { "appearance": "#new" }, "readable": true, "message": null }));
    // Without it, and for one key, the answer is as before.
    assert_eq!(client.call("settings.get", json!({})).await.unwrap(), json!({ "appearance": "#new" }));
    assert_eq!(client.call("settings.get", json!({ "withState": false })).await.unwrap(), json!({ "appearance": "#new" }));
    assert_eq!(client.call("settings.get", json!({ "key": "appearance", "withState": true })).await.unwrap(), "#new");

    let file = settings_file(&daemon.dir.path().join("data")).unwrap();
    let backup = file.with_extension("enc.bak");
    let mode = |path: &std::path::Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(&file, 0);
    if std::fs::read(&file).is_ok() {
        return; // root reads anything: nothing to show
    }
    let state = with_state().await.unwrap();
    let refused = client.call("settings.set", json!({ "key": "x", "value": 1 })).await.unwrap_err();
    assert_eq!(state, json!({ "values": { "appearance": "#old" }, "readable": false, "message": refused.message }));
    mode(&backup, 0);
    assert_eq!(with_state().await.unwrap()["values"], json!({}));
    mode(&file, 0o600);
    // Only the backup: a save is still taken.
    assert_eq!(with_state().await.unwrap()["readable"], true);
    client.call("settings.set", json!({ "key": "x", "value": 1 })).await.unwrap();
}

/// Answers every request with an empty list; counts them.
#[cfg(target_os = "linux")]
fn server(address: &str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind((address, 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut request = [0; 65536];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]");
        }
    });
    (url, hits)
}

/// Every call that sends words or a login to a server the person set up.
#[cfg(target_os = "linux")]
fn outgoing(a: &str) -> Vec<(&'static str, Value)> {
    let calendar = json!({ "provider": "caldav", "serverUrl": format!("{a}/dav"), "username": "u", "password": "p", "calendarUrl": format!("{a}/dav/c") });
    let gitlab = json!({ "url": a, "token": "t", "project": "a/b" });
    let llm = json!({ "baseUrl": format!("{a}/v1"), "apiKey": "k", "model": "m" });
    let request = |path: &str| json!({ "provider": "caldav", "endpoint": format!("{a}/{path}"), "username": "u", "password": "p", "contentType": "text/calendar", "body": "x", "method": "PUT" });
    let draft = json!({ "title": "Follow-up", "startIso": "2026-10-05T09:00", "endIso": "2026-10-05T09:30", "description": "d", "location": "", "attendees": [] });
    vec![
        ("calendar.list", json!({ "start": 0, "end": 86_400_000, "config": calendar })),
        ("calendar.createEvent", json!({ "meetingId": "m1", "draft": draft, "config": calendar })),
        ("calendar.test", json!({ "request": request("test") })),
        ("calendar.probe", json!({ "request": { "endpoint": format!("{a}/probe"), "method": "PROPFIND", "username": "u", "password": "p" } })),
        ("calendar.send", json!({ "request": request("send") })),
        ("gitlab.test", json!({ "config": gitlab })),
        ("gitlab.projects", json!({ "config": gitlab })),
        ("gitlab.groups", json!({ "config": gitlab })),
        ("gitlab.people", json!({ "config": gitlab, "project": "a/b" })),
        ("gitlab.members", json!({ "config": gitlab })),
        ("gitlab.labels", json!({ "config": gitlab })),
        ("gitlab.issueStates", json!({ "config": gitlab, "iids": [1] })),
        ("gitlab.upload", json!({ "config": gitlab, "meetingId": "m1" })),
        ("gitlab.issues", json!({ "config": gitlab, "meetingId": "m1" })),
        ("summary.text", json!({ "title": "T", "transcript": "words", "config": llm })),
        ("summary.run", json!({ "meetingId": "m1", "config": llm })),
        ("summary.test", json!({ "config": llm })),
    ]
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn nothing_leaves_without_its_network_activity_entry() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering::SeqCst;
    let (daemon, client) = start_with(&[("LTC_CALENDAR_ALLOWED_HOSTS", "127.0.0.2,127.0.0.1")]).await;
    // Stored again before each round: creating issues marks the items done.
    let meeting = || client.call("db.put", json!({ "store": "meetings", "value": { "id": "m1", "title": "Planning", "createdAt": 1, "startedAt": 1, "transcriptionStatus": "completed", "summary": { "text": "s", "actionItems": ["Ann: send the notes"] } } }));
    meeting().await.unwrap();
    client.call("db.put", json!({ "store": "segments", "value": { "id": "s1", "meetingId": "m1", "startMs": 0, "endMs": 1000, "text": "hello" } })).await.unwrap();
    client.call("settings.set", json!({ "key": "appearance", "value": "#old" })).await.unwrap();
    let entries = || async {
        let log = client.call("settings.get", json!({ "key": "network-log" })).await.unwrap();
        log.as_str().map_or(0, |s| serde_json::from_str::<Vec<Value>>(s).unwrap().len())
    };
    // 127.0.0.2 is not one of the names of "this computer".
    let (away, hits) = server("127.0.0.2");
    let mut missing = Vec::new();
    for (method, params) in outgoing(&away) {
        let (before, sent) = (entries().await, hits.load(SeqCst));
        let answer = client.call(method, params).await;
        if hits.load(SeqCst) > sent && entries().await == before {
            missing.push(format!("{method}: sent with no entry ({answer:?})"));
        }
        assert!(hits.load(SeqCst) > sent, "{method} sent nothing: {answer:?}");
    }
    assert_eq!(missing, Vec::<String>::new());
    // Looking for a server again soon after is the same entry, not one more.
    let before = entries().await;
    let (method, params) = outgoing(&away).into_iter().find(|(m, _)| *m == "calendar.probe").unwrap();
    client.call(method, params).await.unwrap();
    assert_eq!(entries().await, before);

    let file = settings_file(&daemon.dir.path().join("data")).unwrap();
    let folder = file.parent().unwrap().to_path_buf();
    let mode = |path: &std::path::Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(&file, 0);
    let root = std::fs::read(&file).is_ok();
    mode(&file, 0o600);
    if root {
        return; // root reads and writes anything: nothing to show
    }
    let (here, local_hits) = server("127.0.0.1");
    for (path, blocked, usual) in [(&file, 0, 0o600), (&folder, 0o500, 0o700)] {
        meeting().await.unwrap();
        mode(path, blocked);
        let sent = hits.load(SeqCst);
        let mut wrong = Vec::new();
        for (method, params) in outgoing(&away) {
            match client.call(method, params).await {
                Err(e) if e.message.starts_with("Nothing was sent") && !e.message.contains('/') => {}
                // The folder holds the meeting database too: some stop there.
                Err(e) if blocked != 0 && e.message.starts_with("Database error") => {}
                other => wrong.push(format!("{method}: {other:?}")),
            }
        }
        assert_eq!(wrong, Vec::<String>::new(), "{}", path.display());
        assert_eq!(hits.load(SeqCst), sent, "nothing may have left");
        // A server on this computer is used as before.
        for (method, params) in outgoing(&here) {
            let sent = local_hits.load(SeqCst);
            let answer = client.call(method, params).await;
            let no_database = blocked != 0 && answer.as_ref().is_err_and(|e| e.message.starts_with("Database error"));
            assert!(local_hits.load(SeqCst) > sent || no_database, "{method} sent nothing: {answer:?}");
        }
        mode(path, usual);
    }
}
