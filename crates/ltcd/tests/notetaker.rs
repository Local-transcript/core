//! Daemon integration tests for Notetaker (Mind Flow) over a real `ltcd` socket.
use std::process::{Child, Command};
use std::time::Duration;

use ltc_protocol::client::Client;
use serde_json::json;

struct Daemon {
    child: Child,
    _dir: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(clippy::zombie_processes)]
async fn start(dir: tempfile::TempDir) -> (Daemon, Client) {
    let socket = if cfg!(windows) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::path::PathBuf::from(format!(r"\\.\pipe\ltc-nt-test-{}-{n}", std::process::id()))
    } else {
        dir.path().join("core.sock")
    };
    let child = Command::new(env!("CARGO_BIN_EXE_ltcd"))
        .env("LTC_SOCKET", &socket)
        .env("LTC_DATA_DIR", dir.path().join("data"))
        .env("LTC_MIRROR_DIR", dir.path().join("folders"))
        .env("LTC_MODELS_DIR", dir.path().join("models"))
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if let Ok(c) = Client::connect(&socket).await {
            return (Daemon { child, _dir: dir }, c);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("ltcd did not start");
}

#[tokio::test]
async fn notetaker_status_list_prepare_and_meeting_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    // Seed a Notetaker session + segments directly in SQLite before starting ltcd
    // (simulating a captured session ready for preparation).
    std::fs::create_dir_all(&data).unwrap();
    {
        let conn = rusqlite::Connection::open(data.join("meetings.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS notetaker_sessions(id TEXT PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS notetaker_segments(id TEXT PRIMARY KEY, session_id TEXT NOT NULL, json TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS notetaker_segments_by_session ON notetaker_segments(session_id);",
        )
        .unwrap();
        let note = json!({
            "id": "nt-daemon-1",
            "title": "Architecture Brainstorm",
            "mode": "speaker",
            "phase": "failed",
            "createdAt": 1_700_000_000_000u64,
            "startedAt": 1_700_000_000_000u64,
            "endedAt": 1_700_000_010_000u64,
            "durationMs": 10_000,
            "error": "previous failure",
            "transcript": null,
            "segmentCount": 2,
            "asrModel": "base"
        });
        conn.execute(
            "INSERT INTO notetaker_sessions(id, json) VALUES(?1, ?2)",
            rusqlite::params!["nt-daemon-1", note.to_string()],
        )
        .unwrap();
        for (seq, start, end, text) in [
            (0, 0, 1500, "First we isolate the Mind Flow tables."),
            (1, 5000, 7000, "Second we format paragraphs cleanly."),
        ] {
            let seg = json!({
                "id": format!("nt-daemon-1-seg-{seq}"),
                "sessionId": "nt-daemon-1",
                "sequence": seq,
                "startMs": start,
                "endMs": end,
                "text": text,
            });
            conn.execute(
                "INSERT INTO notetaker_segments(id, session_id, json) VALUES(?1, ?2, ?3)",
                rusqlite::params![format!("nt-daemon-1-seg-{seq}"), "nt-daemon-1", seg.to_string()],
            )
            .unwrap();
        }
    }

    let (_daemon, client) = start(dir).await;

    // 1. Status is idle with no active capture.
    let status = client.call("notetaker.status", json!({})).await.unwrap();
    assert_eq!(status, json!({ "active": null, "processingIds": [] }));

    // 2. Completely isolated from meetings.list and meetings.search.
    assert_eq!(client.call("meetings.list", json!({})).await.unwrap(), json!([]));
    assert_eq!(client.call("meetings.search", json!({ "query": "Mind Flow" })).await.unwrap(), json!([]));

    // 3. Visible via notetaker.list.
    let list = client.call("notetaker.list", json!({})).await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], "nt-daemon-1");

    // 4. Prepare with fallback formats clean paragraphs and transitions to ready.
    let prep = client
        .call("notetaker.prepare", json!({ "id": "nt-daemon-1", "fallback": true }))
        .await
        .unwrap();
    assert_eq!(prep["id"], "nt-daemon-1");
    assert_eq!(prep["phase"], "preparing");

    let mut ready = false;
    for _ in 0..100 {
        let got = client.call("notetaker.get", json!({ "id": "nt-daemon-1" })).await.unwrap();
        if got["note"]["phase"] == "ready" {
            assert_eq!(got["note"]["transcript"]["mode"], "fallback");
            assert_eq!(
                got["note"]["transcript"]["markdown"],
                "First we isolate the Mind Flow tables.\n\nSecond we format paragraphs cleanly."
            );
            assert_eq!(got["segments"].as_array().unwrap().len(), 2);
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "notetaker.prepare did not reach ready phase");

    // 5. Still zero leakage into meetings.list.
    assert_eq!(client.call("meetings.list", json!({})).await.unwrap(), json!([]));

    // 6. Rename & delete.
    client
        .call("notetaker.rename", json!({ "id": "nt-daemon-1", "title": "Final Brainstorm" }))
        .await
        .unwrap();
    let got = client.call("notetaker.get", json!({ "id": "nt-daemon-1" })).await.unwrap();
    assert_eq!(got["note"]["title"], "Final Brainstorm");

    client.call("notetaker.delete", json!({ "id": "nt-daemon-1" })).await.unwrap();
    assert_eq!(client.call("notetaker.list", json!({})).await.unwrap(), json!([]));
}
