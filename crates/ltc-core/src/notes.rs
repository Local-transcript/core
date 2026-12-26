//! The owner's notes of a meeting (`Meeting.notes`): `notes.get` and `notes.save`.
//!
//! `notes.save` is one version-checked write to the meeting record (`db::save_notes`). It never
//! inserts, holds nothing that Stop or delete wait for, and does not look at the recording state.
use std::collections::HashMap;
use std::sync::Arc;

use ltc_protocol::{codes, RpcError};
use serde_json::{json, Value};

use crate::core::{blocking, str_param, Core};
use crate::db::{self, NotesSaved};

/// The most characters `notes.text` may hold.
pub const MAX_NOTES_CHARS: usize = 120_000;

/// The lines of the notes that count as the owner's: non-empty after trimming spaces.
pub fn owner_lines(text: &str) -> Vec<String> {
    text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

/// The notes as shown (the one placement rule): the owner's lines in order; an AI point stays
/// after the owner line it followed when that exact line (same text, same nth occurrence) still
/// exists, else it goes to the end with `orphan: true`. A point that came before any owner line
/// goes to the top. Entries are `{kind, text, removed?, index?, orphan?}`; `index` points into
/// `enhanced.blocks` (owner entries have none).
pub fn view(notes: &Value) -> Vec<Value> {
    let lines = owner_lines(notes["text"].as_str().unwrap_or(""));
    let blocks = notes["enhanced"]["blocks"].as_array().cloned().unwrap_or_default();
    let ai_entry = |i: usize, b: &Value, orphan: bool| {
        let mut e = json!({ "kind": "ai", "text": b["text"], "index": i });
        if b["removed"].as_bool() == Some(true) {
            e["removed"] = json!(true);
        }
        if orphan {
            e["orphan"] = json!(true);
        }
        e
    };
    // Each current line gets its (text, nth occurrence) key.
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let keys: Vec<(&str, usize)> = lines
        .iter()
        .map(|l| {
            let n = seen.entry(l.as_str()).or_insert(0);
            *n += 1;
            (l.as_str(), *n)
        })
        .collect();
    // Anchor each AI block to the owner block before it.
    let mut after: HashMap<(String, usize), Vec<usize>> = HashMap::new();
    let (mut top, mut orphans): (Vec<usize>, Vec<usize>) = (vec![], vec![]);
    let mut owner_seen: HashMap<String, usize> = HashMap::new();
    let mut anchor: Option<(String, usize)> = None;
    for (i, b) in blocks.iter().enumerate() {
        if b["kind"] == "owner" {
            let t = b["text"].as_str().unwrap_or("").trim().to_string();
            let n = owner_seen.entry(t.clone()).or_insert(0);
            *n += 1;
            anchor = Some((t, *n));
        } else {
            match &anchor {
                None => top.push(i),
                Some(a) if keys.iter().any(|(t, n)| (*t, *n) == (a.0.as_str(), a.1)) => after.entry(a.clone()).or_default().push(i),
                Some(_) => orphans.push(i),
            }
        }
    }
    let mut out = Vec::new();
    for &i in &top {
        out.push(ai_entry(i, &blocks[i], false));
    }
    for (line, (t, n)) in lines.iter().zip(&keys) {
        out.push(json!({ "kind": "owner", "text": line }));
        for &i in after.get(&(t.to_string(), *n)).into_iter().flatten() {
            out.push(ai_entry(i, &blocks[i], false));
        }
    }
    for &i in &orphans {
        out.push(ai_entry(i, &blocks[i], true));
    }
    out
}

/// `{text, version, updatedAt, enhanced?, view}` of a meeting record; version 0 when it has none.
pub fn read_notes(meeting: &Value) -> Value {
    let n = &meeting["notes"];
    let mut out = json!({
        "text": n["text"].as_str().unwrap_or(""),
        "version": n["version"].as_i64().unwrap_or(0),
        "updatedAt": n["updatedAt"].as_i64().unwrap_or(0),
    });
    if n["enhanced"].is_object() {
        out["enhanced"] = n["enhanced"].clone();
    }
    out["view"] = Value::Array(view(&json!({ "text": out["text"], "enhanced": n["enhanced"] })));
    out
}

impl Core {
    pub(crate) async fn notes_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = str_param(&params, "meetingId")?;
        let dir = self.ctx.user_dir.clone();
        match method {
            "notes.get" => {
                let mid = id.clone();
                let meeting = blocking(move || db::get(&db::open(&dir)?, "meetings", &mid)).await?;
                if meeting.is_null() {
                    return Err(RpcError::failed(format!("Meeting not found: {id}")));
                }
                Ok(read_notes(&meeting))
            }
            "notes.save" => {
                let text = str_param(&params, "text")?;
                let base = params
                    .get("baseVersion")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "baseVersion must be an integer"))?;
                if text.chars().count() > MAX_NOTES_CHARS {
                    return Err(RpcError::failed(format!("The notes are too long (limit {MAX_NOTES_CHARS} characters).")));
                }
                let (mid, now) = (id.clone(), crate::recording::now_ms() as i64);
                let saved = blocking(move || db::save_notes(&mut db::open(&dir)?, &mid, &text, base, now)).await?;
                match saved {
                    NotesSaved::Saved { version, .. } => {
                        self.emit("meeting.notes", json!({ "meetingId": id, "version": version }));
                        self.emit("meeting.changed", json!({ "id": id, "change": "notes" }));
                        // `notes.md` and the Obsidian note follow, later and on their own.
                        self.obsidian_later(&id, crate::obsidian::Trigger::NotesSaved);
                        Ok(json!({ "version": version }))
                    }
                    NotesSaved::Deleted => Ok(json!({ "version": 0, "deleted": true })),
                    NotesSaved::Conflict { text, version } => Err(RpcError::new(
                        codes::NOTES_CONFLICT,
                        "The notes changed since you read them.",
                    )
                    .with_data(json!({ "text": text, "version": version }))),
                }
            }
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("{method} is not implemented yet"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn open(root: &std::path::Path) -> Arc<Core> {
        Core::open(crate::core::CoreConfig {
            data_dir: root.into(),
            models_dir: None,
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.join("mirror")),
            calendar_allowed_hosts: crate::core::all_hosts(),
        })
        .unwrap()
    }

    fn seed(root: &std::path::Path, id: &str) {
        let mut conn = db::open(root).unwrap();
        db::put(&mut conn, "meetings", &json!({ "id": id, "title": "Sync", "createdAt": 1, "startedAt": 1 })).unwrap();
    }

    async fn call(core: &Arc<Core>, method: &str, params: Value) -> Result<Value, RpcError> {
        core.call(method, params, None).await.map(|(v, _)| v)
    }

    fn stored(root: &std::path::Path, id: &str) -> Value {
        db::get(&db::open(root).unwrap(), "meetings", id).unwrap()
    }

    #[tokio::test]
    async fn round_trip_and_old_meetings() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed(root.path(), "m1");
        let mut events = core.subscribe();
        let first = call(&core, "notes.get", json!({ "meetingId": "m1" })).await.unwrap();
        assert_eq!((first["text"].as_str(), first["version"].as_i64(), first["updatedAt"].as_i64()), (Some(""), Some(0), Some(0)));
        assert_eq!(first["view"], json!([]));
        assert_eq!(call(&core, "notes.save", json!({ "meetingId": "m1", "text": "a\n\nb", "baseVersion": 0 })).await.unwrap(), json!({ "version": 1 }));
        assert_eq!(call(&core, "notes.save", json!({ "meetingId": "m1", "text": "a\nb\nc", "baseVersion": 1 })).await.unwrap(), json!({ "version": 2 }));
        let got = call(&core, "notes.get", json!({ "meetingId": "m1" })).await.unwrap();
        assert_eq!((got["text"].as_str(), got["version"].as_i64()), (Some("a\nb\nc"), Some(2)));
        assert!(got["updatedAt"].as_i64().unwrap() > 0);
        assert_eq!(got["view"], json!([{ "kind": "owner", "text": "a" }, { "kind": "owner", "text": "b" }, { "kind": "owner", "text": "c" }]));
        // Events: notes + changed, per save.
        let mut seen = vec![];
        while let Ok(e) = events.try_recv() {
            seen.push((e["type"].as_str().unwrap().to_string(), e["version"].clone(), e["change"].clone()));
        }
        assert!(seen.contains(&("meeting.notes".into(), json!(2), Value::Null)));
        assert!(seen.contains(&("meeting.changed".into(), Value::Null, json!("notes"))));
        // An unknown meeting is a failure; the record only has the new field.
        assert_eq!(call(&core, "notes.get", json!({ "meetingId": "nope" })).await.unwrap_err().code, codes::FAILED);
        assert_eq!(stored(root.path(), "m1")["title"], "Sync");
    }

    #[tokio::test]
    async fn a_stale_save_gets_the_current_text() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed(root.path(), "m1");
        call(&core, "notes.save", json!({ "meetingId": "m1", "text": "mine", "baseVersion": 0 })).await.unwrap();
        let err = call(&core, "notes.save", json!({ "meetingId": "m1", "text": "other", "baseVersion": 0 })).await.unwrap_err();
        assert_eq!(err.code, codes::NOTES_CONFLICT);
        assert_eq!(err.data, Some(json!({ "text": "mine", "version": 1 })));
        let wire = serde_json::to_value(&err).unwrap();
        assert_eq!(wire["data"]["version"], 1);
        assert_eq!(call(&core, "notes.get", json!({ "meetingId": "m1" })).await.unwrap()["text"], "mine");
        // A base from the future is a conflict too.
        assert_eq!(call(&core, "notes.save", json!({ "meetingId": "m1", "text": "x", "baseVersion": 9 })).await.unwrap_err().code, codes::NOTES_CONFLICT);
    }

    #[tokio::test]
    async fn two_saves_on_one_version_have_one_winner() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed(root.path(), "m1");
        for round in 0..8 {
            let mut tasks = vec![];
            for n in 0..6 {
                let (core, text) = (core.clone(), format!("r{round}-{n}"));
                tasks.push(tokio::spawn(async move { call(&core, "notes.save", json!({ "meetingId": "m1", "text": text, "baseVersion": round })).await }));
            }
            let mut wins = 0;
            for t in tasks {
                match t.await.unwrap() {
                    Ok(v) => {
                        assert_eq!(v["version"], round + 1);
                        wins += 1;
                    }
                    Err(e) => assert_eq!(e.code, codes::NOTES_CONFLICT),
                }
            }
            assert_eq!(wins, 1, "round {round}");
        }
        assert_eq!(stored(root.path(), "m1")["notes"]["version"], 8);
    }

    #[tokio::test]
    async fn a_deleted_meeting_stays_deleted() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        // Never existed / deleted: a no-op, no record appears.
        let out = call(&core, "notes.save", json!({ "meetingId": "gone", "text": "x", "baseVersion": 0 })).await.unwrap();
        assert_eq!(out, json!({ "version": 0, "deleted": true }));
        assert!(stored(root.path(), "gone").is_null());
        seed(root.path(), "m1");
        call(&core, "notes.save", json!({ "meetingId": "m1", "text": "x", "baseVersion": 0 })).await.unwrap();
        db::delete_meeting(&mut db::open(root.path()).unwrap(), "m1").unwrap();
        let out = call(&core, "notes.save", json!({ "meetingId": "m1", "text": "y", "baseVersion": 1 })).await.unwrap();
        assert_eq!(out["deleted"], true);
        assert!(stored(root.path(), "m1").is_null());
        // Deletes racing saves: afterwards the record is gone, whatever the order.
        for n in 0..20 {
            let id = format!("r{n}");
            seed(root.path(), &id);
            let (c, i) = (core.clone(), id.clone());
            let save = tokio::spawn(async move { call(&c, "notes.save", json!({ "meetingId": i, "text": "x", "baseVersion": 0 })).await });
            let dir = root.path().to_path_buf();
            let i = id.clone();
            let del = tokio::task::spawn_blocking(move || db::delete_meeting(&mut db::open(&dir).unwrap(), &i));
            del.await.unwrap().unwrap();
            let _ = save.await.unwrap();
            assert!(stored(root.path(), &id).is_null(), "{id} stays deleted");
        }
    }

    #[tokio::test]
    async fn saving_works_while_stop_saves_and_does_not_delay_it() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed(root.path(), "m1");
        let guard = crate::recording::Closing::begin(&core, "m1");
        assert!(crate::recording::recording_now("m1"));
        let saving_before = core.saving.load(std::sync::atomic::Ordering::SeqCst);
        let out = call(&core, "notes.save", json!({ "meetingId": "m1", "text": "during stop", "baseVersion": 0 })).await.unwrap();
        assert_eq!(out["version"], 1);
        // The save neither counted as busy work nor touched the recording state.
        assert_eq!(core.saving.load(std::sync::atomic::Ordering::SeqCst), saving_before);
        assert!(crate::recording::recording_now("m1"));
        assert_eq!(call(&core, "notes.get", json!({ "meetingId": "m1" })).await.unwrap()["text"], "during stop");
        drop(guard);
        assert!(!crate::recording::recording_now("m1"));
    }

    #[tokio::test]
    async fn the_size_cap() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed(root.path(), "m1");
        let big = "é".repeat(MAX_NOTES_CHARS);
        assert_eq!(call(&core, "notes.save", json!({ "meetingId": "m1", "text": big, "baseVersion": 0 })).await.unwrap()["version"], 1);
        let too_big = "x".repeat(MAX_NOTES_CHARS + 1);
        let err = call(&core, "notes.save", json!({ "meetingId": "m1", "text": too_big, "baseVersion": 1 })).await.unwrap_err();
        assert_eq!(err.code, codes::FAILED);
        assert!(err.message.contains("120000"));
        assert_eq!(stored(root.path(), "m1")["notes"]["version"], 1);
    }

    #[tokio::test]
    async fn client_writes_keep_the_notes() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed(root.path(), "m1");
        call(&core, "notes.save", json!({ "meetingId": "m1", "text": "keep me", "baseVersion": 0 })).await.unwrap();
        let notes = stored(root.path(), "m1")["notes"].clone();
        let forged = json!({ "text": "forged", "version": 99, "updatedAt": 5 });
        // A whole-record put (also one carrying other notes), put_if_exists and patch keep them.
        call(&core, "db.put", json!({ "store": "meetings", "value": { "id": "m1", "title": "Renamed", "createdAt": 1 } })).await.unwrap();
        call(&core, "db.put", json!({ "store": "meetings", "value": { "id": "m1", "title": "Renamed 2", "notes": forged, "obsidian": { "x": 1 } } })).await.unwrap();
        call(&core, "db.putIfExists", json!({ "store": "meetings", "value": { "id": "m1", "title": "Renamed 3" } })).await.unwrap();
        call(&core, "db.patch", json!({ "store": "meetings", "key": "m1", "patch": { "title": "Patched", "notes": forged, "obsidian": { "x": 1 } } })).await.unwrap();
        let now = stored(root.path(), "m1");
        assert_eq!((now["title"].as_str(), &now["notes"]), (Some("Patched"), &notes));
        assert!(now.get("obsidian").is_none());
        // putIfUnchanged: notes left out of the comparison, and still kept.
        let before = now.clone();
        call(&core, "notes.save", json!({ "meetingId": "m1", "text": "newer", "baseVersion": 1 })).await.unwrap();
        let mut renamed = before.clone();
        renamed["title"] = json!("By the UI");
        let ok = call(&core, "db.putIfUnchanged", json!({ "store": "meetings", "value": renamed, "expected": before })).await.unwrap();
        assert_eq!(ok, json!(true));
        let now = stored(root.path(), "m1");
        assert_eq!((now["title"].as_str(), now["notes"]["text"].as_str(), now["notes"]["version"].as_i64()), (Some("By the UI"), Some("newer"), Some(2)));
        // …but another field that changed still makes it refuse.
        let mut stale = before.clone();
        stale["title"] = json!("nope");
        let refused = call(&core, "db.putIfUnchanged", json!({ "store": "meetings", "value": before, "expected": stale })).await.unwrap();
        assert_eq!(refused, json!(false));
        // The AI part survives a save of the text.
        let mut m = stored(root.path(), "m1");
        m["notes"]["enhanced"] = json!({ "blocks": [{ "kind": "owner", "text": "newer" }, { "kind": "ai", "text": "point" }], "model": "x", "createdAt": 1, "basedOnVersion": 2, "destination": "local" });
        db::put_in_test(root.path(), &m);
        call(&core, "notes.save", json!({ "meetingId": "m1", "text": "newest", "baseVersion": 2 })).await.unwrap();
        let got = call(&core, "notes.get", json!({ "meetingId": "m1" })).await.unwrap();
        assert_eq!(got["enhanced"]["model"], "x");
        assert_eq!(got["view"], json!([{ "kind": "owner", "text": "newest" }, { "kind": "ai", "text": "point", "index": 1, "orphan": true }]));
    }

    #[test]
    fn placement_rule() {
        let notes = json!({
            "text": "intro\n\n  budget  \nbudget\nend",
            "enhanced": { "blocks": [
                { "kind": "ai", "text": "top point" },
                { "kind": "owner", "text": "intro" },
                { "kind": "ai", "text": "after intro" },
                { "kind": "owner", "text": "budget" },
                { "kind": "ai", "text": "after first budget", "removed": true },
                { "kind": "owner", "text": "budget" },
                { "kind": "ai", "text": "after second budget" },
                { "kind": "owner", "text": "gone line" },
                { "kind": "ai", "text": "lost" },
                { "kind": "owner", "text": "third" },
                { "kind": "ai", "text": "lost too" },
            ] }
        });
        let v: Vec<(String, String, bool, bool)> = view(&notes)
            .iter()
            .map(|e| (e["kind"].as_str().unwrap().into(), e["text"].as_str().unwrap().into(), e["removed"] == true, e["orphan"] == true))
            .collect();
        let t = |k: &str, s: &str, r: bool, o: bool| (k.to_string(), s.to_string(), r, o);
        assert_eq!(v, vec![
            t("ai", "top point", false, false),
            t("owner", "intro", false, false),
            t("ai", "after intro", false, false),
            t("owner", "budget", false, false),
            t("ai", "after first budget", true, false),
            t("owner", "budget", false, false),
            t("ai", "after second budget", false, false),
            t("owner", "end", false, false),
            t("ai", "lost", false, true),
            t("ai", "lost too", false, true),
        ]);
        assert_eq!(view(&notes)[2]["index"], 2);
        // One of two equal lines deleted: the point of the second one is lost, not moved.
        let two = json!({ "text": "budget", "enhanced": notes["enhanced"].clone() });
        let kinds: Vec<_> = view(&two).iter().map(|e| e["text"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds.first().map(String::as_str), Some("top point"));
        assert!(view(&two).iter().any(|e| e["text"] == "after second budget" && e["orphan"] == true));
        assert_eq!(owner_lines("a\n \n  b  \n"), vec!["a", "b"]);
    }
}
