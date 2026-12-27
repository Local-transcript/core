//! The owner's notes of a meeting (`Meeting.notes`): `notes.get` and `notes.save`.
//!
//! `notes.save` is one version-checked write to the meeting record (`db::save_notes`). It never
//! inserts, holds nothing that Stop or delete wait for, and does not look at the recording state.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ltc_protocol::{codes, RpcError};
use serde_json::{json, Value};

use crate::core::{blocking, str_param, Core};
use crate::db::{self, EnhancedSaved, NotesSaved};
use crate::summary::LlmConfig;
use crate::util::lock;

/// The most characters `notes.text` may hold.
pub const MAX_NOTES_CHARS: usize = 120_000;

/// The lines of the notes that count as the owner's: non-blank lines, trailing spaces removed,
/// leading indents kept (nested lists stay nested).
pub fn owner_lines(text: &str) -> Vec<String> {
    text.lines().map(|l| l.trim_end().to_string()).filter(|l| !l.trim().is_empty()).collect()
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
            let t = b["text"].as_str().unwrap_or("").to_string();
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


const TOO_LONG: &str = "This meeting is too long for Fill in notes in this version";
const UNUSABLE: &str = "The AI reply could not be used, so nothing was added.";
const CHANGED_WHILE_WORKING: &str = "Your notes changed while the AI was working; press Fill in notes again.";

/// Meetings with a Fill in notes running (user folder, meeting id): one at a time.
static ENHANCING: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

struct Running(PathBuf, String);

impl Running {
    fn start(dir: &PathBuf, id: &str) -> Option<Running> {
        let mut all = lock(&ENHANCING);
        if all.iter().any(|(d, i)| d == dir && i == id) {
            return None;
        }
        all.push((dir.clone(), id.to_string()));
        Some(Running(dir.clone(), id.to_string()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&ENHANCING).retain(|(d, i)| !(d == &self.0 && i == &self.1));
    }
}

const ENHANCE_SYSTEM: &str = "You help a person who typed notes during a meeting. You get their numbered note lines and the meeting transcript.
Find important things from the transcript that the notes miss: decisions, agreements, numbers, names, tasks and who owns them.
Never rewrite, repeat or reorder their lines. Reply only with additions, one per line, in exactly this form:
after N: <the point, under 25 words>
where N is the number of the note line the point belongs after (0 = at the top). Several points may use the same N.
No headings, no other text. Write in the language of the notes. If there is nothing worth adding, reply with the single word: nothing";

/// The task for the AI: the title and the numbered owner lines.
fn enhance_intro(title: &str, lines: &[String]) -> String {
    let title = if title.is_empty() { "Untitled" } else { title };
    let numbered: Vec<String> = lines.iter().enumerate().map(|(i, l)| format!("{}: {l}", i + 1)).collect();
    let notes = if numbered.is_empty() { "(no note lines)".to_string() } else { numbered.join("\n") };
    format!("Meeting title: {title}\n\nThe person's notes, numbered:\n{notes}")
}

/// The additions in an AI reply as (N, text) in reply order. Lines that are not `after N: text`
/// (or whose N is past the last owner line) are ignored. No usable line: `Ok([])` only for the
/// plain word `nothing`, else `Err`.
fn parse_additions(reply: &str, lines: usize) -> Result<Vec<(usize, String)>, ()> {
    let mut out = Vec::new();
    for raw in reply.lines() {
        let mut l = raw.trim();
        for bullet in ["- ", "* ", "• "] {
            if let Some(r) = l.strip_prefix(bullet) {
                l = r.trim_start();
            }
        }
        if !l.get(..5).is_some_and(|h| h.eq_ignore_ascii_case("after")) {
            continue;
        }
        let rest = l[5..].trim_start();
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let Ok(n) = rest[..digits].parse::<usize>() else { continue };
        let Some(text) = rest[digits..].trim_start().strip_prefix(':').map(str::trim) else { continue };
        if !text.is_empty() && n <= lines {
            out.push((n, text.to_string()));
        }
    }
    if !out.is_empty() {
        return Ok(out);
    }
    let bare = reply.trim().trim_matches(|c: char| matches!(c, '.' | '`' | '*' | '"' | '\'' | '!')).trim();
    if bare.eq_ignore_ascii_case("nothing") {
        Ok(out)
    } else {
        Err(())
    }
}

/// `enhanced.blocks`: the owner lines verbatim, each AI point after its line (N = 0: the top).
fn build_blocks(lines: &[String], adds: &[(usize, String)]) -> Vec<Value> {
    let mut blocks = Vec::new();
    for n in 0..=lines.len() {
        if n > 0 {
            blocks.push(json!({ "kind": "owner", "text": lines[n - 1] }));
        }
        for (_, t) in adds.iter().filter(|(at, _)| *at == n) {
            blocks.push(json!({ "kind": "ai", "text": t }));
        }
    }
    blocks
}

/// What the enhance/setBlock calls return: the `enhanced` record, the notes version and the view.
fn enhanced_result(enhanced: &Value, version: i64, text: &str) -> Value {
    let mut out = enhanced.clone();
    out["version"] = json!(version);
    out["view"] = Value::Array(view(&json!({ "text": text, "enhanced": enhanced })));
    out
}

fn conflict_error(text: String, version: i64, message: &str) -> RpcError {
    RpcError::new(codes::NOTES_CONFLICT, message).with_data(json!({ "text": text, "version": version }))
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
            "notes.enhance" => self.notes_enhance(id, params).await,
            "notes.setBlock" => {
                let index = params.get("index").and_then(Value::as_u64).ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "index must be a whole number"))? as usize;
                let removed = params.get("removed").and_then(Value::as_bool).ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "removed must be true or false"))?;
                let created = params.get("createdAt").and_then(Value::as_i64).ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "createdAt must be an integer"))?;
                let mid = id.clone();
                let saved = blocking(move || db::set_block(&mut db::open(&dir)?, &mid, created, index, removed)).await?;
                self.enhanced_done(&id, saved, "The notes changed since you read them; reload them.")
            }
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("{method} is not implemented yet"))),
        }
    }

    /// Turn a write of `enhanced` into the call's answer (and the events).
    fn enhanced_done(self: &Arc<Self>, id: &str, saved: EnhancedSaved, conflict_message: &str) -> Result<Value, RpcError> {
        match saved {
            EnhancedSaved::Saved { enhanced, version, text } => {
                self.emit("meeting.notes", json!({ "meetingId": id, "version": version }));
                self.emit("meeting.changed", json!({ "id": id, "change": "notes" }));
                self.obsidian_later(id, crate::obsidian::Trigger::Finished);
                Ok(enhanced_result(&enhanced, version, &text))
            }
            EnhancedSaved::Deleted => Err(RpcError::failed("The meeting was deleted")),
            EnhancedSaved::Conflict { text, version } => Err(conflict_error(text, version, conflict_message)),
            EnhancedSaved::BadBlock(m) => Err(RpcError::new(codes::INVALID_PARAMS, m)),
        }
    }

    /// `notes.enhance`: ask the AI for additions, place them, save once if the notes did not move.
    async fn notes_enhance(self: &Arc<Self>, id: String, params: Value) -> Result<Value, RpcError> {
        let _running = Running::start(&self.ctx.user_dir, &id).ok_or_else(|| RpcError::new(codes::BUSY, "Fill in notes is already running for this meeting."))?;
        let config = match params.get("config") {
            Some(c) if !c.is_null() => LlmConfig::from_setting(c),
            _ => LlmConfig::from_setting(&self.settings_map().await["llm-config"]),
        };
        if let Some(p) = config.problem() {
            return Err(RpcError::failed(format!("Set up the AI assistant first: {p}.")));
        }
        let (dir, mid) = (self.ctx.user_dir.clone(), id.clone());
        let (meeting, segments) = blocking(move || {
            let conn = db::open(&dir)?;
            Ok((db::get(&conn, "meetings", &mid)?, db::get_by_index(&conn, "segments", "meetingId", &mid)?))
        })
        .await?;
        if meeting.is_null() {
            return Err(RpcError::failed("The meeting was deleted"));
        }
        if segments.is_empty() {
            return Err(RpcError::failed("Transcribe the meeting before filling in its notes"));
        }
        let notes = read_notes(&meeting);
        let (text, base) = (notes["text"].as_str().unwrap_or("").to_string(), notes["version"].as_i64().unwrap_or(0));
        let lines = owner_lines(&text);
        let title = meeting["title"].as_str().unwrap_or("").to_string();
        let transcript = crate::summary::transcript_markdown(&meeting, &segments);
        if transcript.chars().count() + text.chars().count() > MAX_NOTES_CHARS {
            return Err(RpcError::failed(TOO_LONG));
        }
        let destination = config.destination();
        if let Some(where_) = &destination {
            self.note_first(where_, &format!("Filled in notes for \"{title}\""), &format!("Your notes and full transcript ({} lines)", segments.len())).await?;
        }
        let (cfg, intro, label) = (config.clone(), enhance_intro(&title, &lines), format!("Fill in notes: {}", if title.is_empty() { "Untitled" } else { &title }));
        let reply = blocking(move || crate::summary::complete_blocking(&cfg, ENHANCE_SYSTEM, &intro, &transcript, &label)).await?;
        let adds = parse_additions(&reply, lines.len()).map_err(|_| RpcError::new(codes::NOTES_CHANGED, UNUSABLE))?;
        let blocks = build_blocks(&lines, &adds);
        // Owner lines are kept by construction; check it before anything is saved.
        let kept: Vec<&str> = blocks.iter().filter(|b| b["kind"] == "owner").filter_map(|b| b["text"].as_str()).collect();
        if kept != lines.iter().map(String::as_str).collect::<Vec<_>>() {
            return Err(RpcError::new(codes::NOTES_CHANGED, UNUSABLE));
        }
        let enhanced = json!({
            "blocks": blocks,
            "model": config.model.trim(),
            "createdAt": crate::recording::now_ms() as i64,
            "basedOnVersion": base,
            "destination": destination,
        });
        let (dir, mid) = (self.ctx.user_dir.clone(), id.clone());
        let saved = blocking(move || db::save_enhanced(&mut db::open(&dir)?, &mid, base, &enhanced)).await?;
        let mut out = self.enhanced_done(&id, saved, CHANGED_WHILE_WORKING)?;
        if adds.is_empty() {
            out["nothing"] = json!(true);
        }
        Ok(out)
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
            "text": "intro\n\nbudget  \nbudget\nend",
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
        assert_eq!(owner_lines("a\n \n  b  \n"), vec!["a", "  b"]);
    }

    // --- Fill in notes (C2), with a fake AI on localhost -------------------------------------

    /// One OpenAI-compatible reply after `delay_ms`; returns the config for it and the request.
    fn fake_ai(reply: &str, delay_ms: u64) -> (Value, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = json!({ "choices": [{ "message": { "content": reply } }] }).to_string();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let (mut buf, mut got) = (vec![0u8; 65536], Vec::new());
            loop {
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                let t = String::from_utf8_lossy(&got).to_string();
                if let Some(h) = t.find("\r\n\r\n") {
                    let len: usize = t.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
                    if got.len() >= h + 4 + len {
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len());
            String::from_utf8_lossy(&got).to_string()
        });
        (json!({ "preset": "ollama", "baseUrl": format!("http://127.0.0.1:{port}/v1"), "model": "fake-1" }), server)
    }

    fn seed_transcript(root: &std::path::Path, id: &str, notes: &str) {
        seed(root, id);
        let mut conn = db::open(root).unwrap();
        db::put(&mut conn, "segments", &json!({ "id": format!("{id}-s0"), "meetingId": id, "sequence": 0, "startMs": 0, "text": "We agreed to ship on Friday." })).unwrap();
        if !notes.is_empty() {
            assert!(matches!(db::save_notes(&mut conn, id, notes, 0, 5).unwrap(), NotesSaved::Saved { .. }));
        }
    }

    async fn netlog_rows(core: &Arc<Core>) -> usize {
        match &core.settings_map().await["network-log"] {
            Value::String(s) => serde_json::from_str::<Vec<Value>>(s).unwrap().len(),
            Value::Array(a) => a.len(),
            _ => 0,
        }
    }

    #[test]
    fn additions_are_read_leniently_and_placed_by_number() {
        assert_eq!(
            parse_additions("After 2: b\n- after 1: a\nrandom words\nafter 9: far\nafter 0 : top\nafter x: no", 2).unwrap(),
            [(2, "b".to_string()), (1, "a".to_string()), (0, "top".to_string())]
        );
        assert_eq!(parse_additions("Nothing.", 3).unwrap(), []);
        assert!(parse_additions("I rewrote your notes:\n1: Budget", 1).is_err());
        assert!(parse_additions("after 7: only out of range", 2).is_err());
        let lines = vec!["one".to_string(), "two".to_string()];
        let blocks = build_blocks(&lines, &[(2, "b".into()), (1, "a".into()), (0, "top".into()), (1, "a2".into())]);
        let shape: Vec<(&str, &str)> = blocks.iter().map(|b| (b["kind"].as_str().unwrap(), b["text"].as_str().unwrap())).collect();
        assert_eq!(shape, [("ai", "top"), ("owner", "one"), ("ai", "a"), ("ai", "a2"), ("owner", "two"), ("ai", "b")]);
    }

    #[tokio::test]
    async fn notes_md_shows_the_ai_points_after_fill_in_notes_and_indents_stay() {
        crate::obsidian::AFTER_STOP_MS.store(50, std::sync::atomic::Ordering::SeqCst);
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed_transcript(root.path(), "m1", "Plan\n  - sub item\n");
        // The meeting folder exists (Stop made it).
        let folder = root.path().join("mirror").join(crate::mirror::folder_name(&stored(root.path(), "m1")));
        std::fs::create_dir_all(&folder).unwrap();
        let mut events = core.subscribe();
        let (config, _server) = fake_ai("after 1: Decision: go", 0);
        call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": config })).await.unwrap();
        for _ in 0..60 {
            if std::fs::read_to_string(folder.join("notes.md")).map(|t| t.contains("*(AI)*")).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let md = std::fs::read_to_string(folder.join("notes.md")).expect("notes.md written");
        assert!(md.contains("- Decision: go *(AI)*"), "{md}");
        assert!(md.contains("\n  - sub item"), "indent kept: {md}");
        while events.try_recv().is_ok() {}
    }

    #[test]
    fn owner_lines_keep_indents_and_drop_blank_lines_and_trailing_spaces() {
        assert_eq!(owner_lines("- a  \n\t\n    - b\r\n   \n"), vec!["- a", "    - b"]);
    }

    #[tokio::test]
    async fn a_good_reply_adds_points_and_keeps_every_owner_line() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed_transcript(root.path(), "m1", "Budget  \n\n  Friday launch\n");
        let mut events = core.subscribe();
        let (config, server) = fake_ai("after 2: Ship date is Friday (Ana)\nafter 0: Decision: budget approved\nafter 1: Cap is 5k", 0);
        let out = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": config })).await.unwrap();
        let shape: Vec<(String, String)> = out["blocks"].as_array().unwrap().iter().map(|b| (b["kind"].as_str().unwrap().into(), b["text"].as_str().unwrap().into())).collect();
        assert_eq!(
            shape.iter().map(|(k, t)| (k.as_str(), t.as_str())).collect::<Vec<_>>(),
            [("ai", "Decision: budget approved"), ("owner", "Budget"), ("ai", "Cap is 5k"), ("owner", "  Friday launch"), ("ai", "Ship date is Friday (Ana)")]
        );
        assert_eq!((out["model"].as_str(), out["basedOnVersion"].as_i64(), out["version"].as_i64()), (Some("fake-1"), Some(1), Some(1)));
        assert_eq!(out["destination"], Value::Null);
        assert!(out["nothing"].is_null());
        assert_eq!(out["view"].as_array().unwrap().len(), 5);
        // Stored once; the text and the version are the owner's, untouched.
        let m = stored(root.path(), "m1");
        assert_eq!(m["notes"]["text"], "Budget  \n\n  Friday launch\n");
        assert_eq!(m["notes"]["version"], 1);
        assert_eq!(m["notes"]["enhanced"]["blocks"], out["blocks"]);
        // The AI saw the numbered lines and the transcript.
        let request = server.join().unwrap();
        assert!(request.contains("1: Budget") && request.contains("2:   Friday launch") && request.contains("We agreed to ship on Friday."), "{request}");
        let mut seen = vec![];
        while let Ok(e) = events.try_recv() {
            seen.push((e["type"].as_str().unwrap().to_string(), e["version"].clone()));
        }
        assert!(seen.contains(&("meeting.notes".into(), json!(1))));
        // The owner keeps typing: the points stay with their lines, an orphan goes to the end.
        call(&core, "notes.save", json!({ "meetingId": "m1", "text": "  Friday launch\nnew line", "baseVersion": 1 })).await.unwrap();
        let got = call(&core, "notes.get", json!({ "meetingId": "m1" })).await.unwrap();
        let view: Vec<String> = got["view"].as_array().unwrap().iter().map(|v| format!("{}:{}{}", v["kind"].as_str().unwrap(), v["text"].as_str().unwrap(), if v["orphan"] == true { "!" } else { "" })).collect();
        assert_eq!(view, ["ai:Decision: budget approved", "owner:  Friday launch", "ai:Ship date is Friday (Ana)", "owner:new line", "ai:Cap is 5k!"]);
    }

    #[tokio::test]
    async fn a_reply_that_rewrites_drops_or_reorders_owner_lines_saves_nothing() {
        for reply in [
            "Budget (reworded)\nFriday launch",                  // changed
            "1: Budget",                                          // dropped the second line
            "Friday launch\nBudget",                             // reordered
            "after 5: out of range\nafter x: no number",         // no usable line
        ] {
            let root = tempfile::tempdir().unwrap();
            let core = open(root.path());
            seed_transcript(root.path(), "m1", "Budget\nFriday launch");
            let (config, _server) = fake_ai(reply, 0);
            let err = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": config })).await.unwrap_err();
            assert_eq!(err.code, codes::NOTES_CHANGED, "{reply}");
            assert!(err.message.contains("nothing was added"));
            let m = stored(root.path(), "m1");
            assert!(m["notes"]["enhanced"].is_null(), "{reply}");
            assert_eq!(m["notes"]["text"], "Budget\nFriday launch");
        }
    }

    #[tokio::test]
    async fn nothing_to_add_is_saved_and_not_an_error() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed_transcript(root.path(), "m1", "Budget");
        let (config, _s) = fake_ai("nothing", 0);
        let out = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": config })).await.unwrap();
        assert_eq!(out["nothing"], true);
        assert_eq!(out["blocks"], json!([{ "kind": "owner", "text": "Budget" }]));
        assert_eq!(stored(root.path(), "m1")["notes"]["enhanced"]["blocks"], out["blocks"]);
    }

    #[tokio::test]
    async fn notes_that_moved_during_the_ai_call_are_not_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed_transcript(root.path(), "m1", "Budget");
        let (config, _s) = fake_ai("after 1: point", 500);
        let task = {
            let (core, config) = (core.clone(), config.clone());
            tokio::spawn(async move { call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": config })).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        // Fill in notes counts as busy; a second press is refused; typing still works.
        assert!(core.is_busy());
        let (c2, _s2) = fake_ai("after 1: x", 0);
        assert_eq!(call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": c2 })).await.unwrap_err().code, codes::BUSY);
        assert_eq!(call(&core, "notes.save", json!({ "meetingId": "m1", "text": "Budget\nmore", "baseVersion": 1 })).await.unwrap()["version"], 2);
        let err = task.await.unwrap().unwrap_err();
        assert_eq!(err.code, codes::NOTES_CONFLICT);
        assert_eq!(err.data, Some(json!({ "text": "Budget\nmore", "version": 2 })));
        assert!(err.message.contains("press Fill in notes again"));
        assert!(stored(root.path(), "m1")["notes"]["enhanced"].is_null());
        assert!(!core.is_busy());
        // The guard is released: a new press works.
        let (c3, _s3) = fake_ai("nothing", 0);
        assert!(call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": c3 })).await.is_ok());
    }

    #[tokio::test]
    async fn deleting_during_the_ai_call_does_not_bring_the_meeting_back() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed_transcript(root.path(), "m1", "Budget");
        let (config, _s) = fake_ai("after 1: point", 400);
        let task = {
            let (core, config) = (core.clone(), config.clone());
            tokio::spawn(async move { call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": config })).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        db::delete_meeting(&mut db::open(root.path()).unwrap(), "m1").unwrap();
        let err = task.await.unwrap().unwrap_err();
        assert_eq!((err.code, err.message.as_str()), (codes::FAILED, "The meeting was deleted"));
        assert!(stored(root.path(), "m1").is_null());
        let err = call(&core, "notes.setBlock", json!({ "meetingId": "m1", "index": 0, "removed": true, "createdAt": 1 })).await.unwrap_err();
        assert_eq!(err.message, "The meeting was deleted");
        assert!(stored(root.path(), "m1").is_null());
    }

    #[tokio::test]
    async fn refusals_send_nothing_and_note_nothing() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        // No AI chosen.
        seed_transcript(root.path(), "m1", "Budget");
        let off = json!({ "preset": "openai", "baseUrl": "https://ai.example.invalid/v1", "model": "x", "enabled": false });
        let err = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": off })).await.unwrap_err();
        assert!(err.message.contains("Set up the AI assistant first"));
        // No transcript.
        seed(root.path(), "bare");
        let outside = json!({ "preset": "openai", "baseUrl": "https://ai.example.invalid/v1", "model": "x" });
        let err = call(&core, "notes.enhance", json!({ "meetingId": "bare", "config": outside })).await.unwrap_err();
        assert!(err.message.contains("Transcribe the meeting"));
        // Too long: notes plus transcript over 120 000 characters; nothing is sent, nothing is noted.
        {
            let mut conn = db::open(root.path()).unwrap();
            db::put(&mut conn, "segments", &json!({ "id": "m1-big", "meetingId": "m1", "sequence": 1, "startMs": 1000, "text": "x".repeat(119_500) })).unwrap();
            db::save_notes(&mut conn, "m1", &"y".repeat(1_000), 1, 6).unwrap();
        }
        let err = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": outside })).await.unwrap_err();
        assert_eq!(err.message, "This meeting is too long for Fill in notes in this version");
        assert_eq!(netlog_rows(&core).await, 0);
        assert!(stored(root.path(), "m1")["notes"]["enhanced"].is_null());
        assert!(call(&core, "notes.enhance", json!({ "meetingId": "gone", "config": outside })).await.is_err());
    }

    #[tokio::test]
    async fn an_outside_ai_is_noted_once_and_a_local_one_not_at_all() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed_transcript(root.path(), "m1", "Budget");
        // Local: nothing in Network activity.
        let (local, _s) = fake_ai("nothing", 0);
        let first = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": local })).await.unwrap();
        assert_eq!(netlog_rows(&core).await, 0);
        // Outside: one entry per press, written before the request (which here cannot connect).
        let outside = json!({ "preset": "openai", "baseUrl": "https://ai.example.invalid/v1", "model": "x" });
        let err = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": outside })).await.unwrap_err();
        assert_eq!(err.code, codes::FAILED);
        assert_eq!(netlog_rows(&core).await, 1);
        let log: Vec<Value> = serde_json::from_str(core.settings_map().await["network-log"].as_str().unwrap()).unwrap();
        assert_eq!(log[0]["host"], "ai.example.invalid");
        assert_eq!(log[0]["sent"], "Your notes and full transcript (1 lines)");
        assert_eq!(log[0]["why"], "Filled in notes for \"Sync\"");
        // The failed press left the earlier result as it was.
        assert_eq!(stored(root.path(), "m1")["notes"]["enhanced"]["createdAt"], first["createdAt"]);
    }

    #[tokio::test]
    async fn removing_a_point_does_not_move_the_version() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        seed_transcript(root.path(), "m1", "Budget");
        let (config, _s) = fake_ai("after 1: point", 0);
        let made = call(&core, "notes.enhance", json!({ "meetingId": "m1", "config": config })).await.unwrap();
        let created = made["createdAt"].as_i64().unwrap();
        let mut events = core.subscribe();
        let out = call(&core, "notes.setBlock", json!({ "meetingId": "m1", "index": 1, "removed": true, "createdAt": created })).await.unwrap();
        assert_eq!(out["blocks"][1]["removed"], true);
        assert_eq!(out["version"], 1);
        assert_eq!(out["view"][1]["removed"], true);
        let m = stored(root.path(), "m1");
        assert_eq!((m["notes"]["version"].as_i64(), m["notes"]["text"].as_str()), (Some(1), Some("Budget")));
        let mut notes_events = vec![];
        while let Ok(e) = events.try_recv() {
            if e["type"] == "meeting.notes" {
                notes_events.push(e["version"].clone());
            }
        }
        assert_eq!(notes_events, [json!(1)]);
        // Restore; the owner's line cannot be removed; unknown index; a stale `createdAt`.
        let back = call(&core, "notes.setBlock", json!({ "meetingId": "m1", "index": 1, "removed": false, "createdAt": created })).await.unwrap();
        assert!(back["blocks"][1]["removed"].is_null());
        for index in [0, 7] {
            let err = call(&core, "notes.setBlock", json!({ "meetingId": "m1", "index": index, "removed": true, "createdAt": created })).await.unwrap_err();
            assert_eq!(err.code, codes::INVALID_PARAMS, "{index}");
        }
        let err = call(&core, "notes.setBlock", json!({ "meetingId": "m1", "index": 1, "removed": true, "createdAt": created + 1 })).await.unwrap_err();
        assert_eq!(err.code, codes::NOTES_CONFLICT);
        assert_eq!(call(&core, "notes.setBlock", json!({ "meetingId": "m1", "index": 1, "removed": true })).await.unwrap_err().code, codes::INVALID_PARAMS);
    }

    #[test]
    fn fill_in_notes_counts_as_busy_work() {
        assert!(crate::core::LONG_METHODS.contains(&"notes.enhance"));
    }
}
