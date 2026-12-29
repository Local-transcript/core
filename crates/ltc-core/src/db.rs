//! Per-user meeting database (`<user_dir>/meetings.db`) behind the `server_db_*`
//! commands. It replaces the webview's IndexedDB in server mode: the values are
//! the frontend's own JSON objects, stored whole.
//!
//! Tables: `meetings(id PK, json)`, `segments(id PK, meeting_id indexed, json)`,
//! `kv(key PK, json)`.
use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{Map, Value};

use crate::util::Args;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meetings(id TEXT PRIMARY KEY, json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS segments(id TEXT PRIMARY KEY, meeting_id TEXT NOT NULL, json TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS segments_by_meeting ON segments(meeting_id);
CREATE TABLE IF NOT EXISTS kv(key TEXT PRIMARY KEY, json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS notetaker_sessions(id TEXT PRIMARY KEY, json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS notetaker_segments(id TEXT PRIMARY KEY, session_id TEXT NOT NULL, json TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS notetaker_segments_by_session ON notetaker_segments(session_id);
";

fn sql(e: rusqlite::Error) -> String {
    format!("Database error: {e}")
}

pub fn db_path(user_dir: &Path) -> std::path::PathBuf {
    user_dir.join("meetings.db")
}

pub fn open(user_dir: &Path) -> Result<Connection, String> {
    std::fs::create_dir_all(user_dir).map_err(|e| format!("Could not create the user folder: {e}"))?;
    let conn = Connection::open(db_path(user_dir)).map_err(sql)?;
    conn.busy_timeout(Duration::from_secs(10)).map_err(sql)?;
    // WAL persists in the file; `query_row` because the pragma returns a row.
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)).map_err(sql)?;
    conn.pragma_update(None, "synchronous", "NORMAL").map_err(sql)?;
    conn.execute_batch(SCHEMA).map_err(sql)?;
    Ok(conn)
}

#[derive(Clone, Copy, PartialEq)]
enum Store {
    Meetings,
    Segments,
    Kv,
}

impl Store {
    fn parse(name: &str) -> Result<Self, String> {
        match name {
            "meetings" => Ok(Self::Meetings),
            "segments" => Ok(Self::Segments),
            "kv" => Ok(Self::Kv),
            _ => Err(format!("Unknown store: {name}")),
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Meetings => "meetings",
            Self::Segments => "segments",
            Self::Kv => "kv",
        }
    }

    fn key_column(self) -> &'static str {
        if self == Self::Kv { "key" } else { "id" }
    }

    /// The key field of a stored object (`id`, or `key` for kv).
    fn key_of(self, value: &Value) -> Result<String, String> {
        let field = self.key_column();
        value
            .get(field)
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("The value has no string `{field}`."))
    }
}

fn text(value: &Value) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("Could not encode the value: {e}"))
}

fn parse(json: String) -> Result<Value, String> {
    serde_json::from_str(&json).map_err(|e| format!("Stored value is damaged: {e}"))
}

/// Meeting fields only core-owned paths (`notes.save`, Obsidian export, Gmail audit trail) may
/// write. A client's whole-record `put`/`put_if_unchanged` or a `patch` never changes them.
const PROTECTED: &[&str] = &["notes", "obsidian", "gmailMessages"];

fn without_protected(meeting: &Value) -> Value {
    let mut copy = meeting.clone();
    if let Some(obj) = copy.as_object_mut() {
        for field in PROTECTED {
            obj.remove(*field);
        }
    }
    copy
}

/// `value` with the stored `notes`/`obsidian` of the same meeting in place of whatever the
/// caller sent (none stored: none kept).
fn keep_notes(tx: &Transaction<'_>, store: Store, value: &Value) -> Result<Value, String> {
    if store != Store::Meetings {
        return Ok(value.clone());
    }
    let mut out = value.clone();
    let Some(obj) = out.as_object_mut() else { return Ok(out) };
    let stored = match value.get("id").and_then(Value::as_str) {
        Some(id) => read(tx, store, id)?,
        None => Value::Null,
    };
    for field in PROTECTED {
        match stored.get(*field) {
            Some(v) => {
                obj.insert((*field).to_string(), v.clone());
            }
            None => {
                obj.remove(*field);
            }
        }
    }
    Ok(out)
}

/// Test helper: store `value` as it is (the way an AI step would write `notes.enhanced`).
#[cfg(test)]
pub fn put_in_test(user_dir: &Path, value: &Value) {
    let mut conn = open(user_dir).unwrap();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
    put_in(&tx, Store::Meetings, value).unwrap();
    tx.commit().unwrap();
}

/// Record what the Obsidian write did (`Meeting.obsidian`): the core's own write path, never inserts.
/// Returns false when the meeting is gone.
pub fn set_obsidian(conn: &mut Connection, meeting_id: &str, record: &Value) -> Result<bool, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let mut meeting = read(&tx, Store::Meetings, meeting_id)?;
    let Some(obj) = meeting.as_object_mut() else { return Ok(false) };
    obj.insert("obsidian".into(), record.clone());
    put_in(&tx, Store::Meetings, &meeting)?;
    tx.commit().map_err(sql)?;
    Ok(true)
}

/// Append a Gmail draft/sent audit record onto `Meeting.gmailMessages` atomically.
/// Returns false when the meeting is gone.
pub fn append_gmail_message(conn: &mut Connection, meeting_id: &str, record: Value) -> Result<bool, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let mut meeting = read(&tx, Store::Meetings, meeting_id)?;
    let Some(obj) = meeting.as_object_mut() else { return Ok(false) };
    let mut list = obj.get("gmailMessages").and_then(Value::as_array).cloned().unwrap_or_default();
    list.push(record);
    obj.insert("gmailMessages".into(), Value::Array(list));
    put_in(&tx, Store::Meetings, &meeting)?;
    tx.commit().map_err(sql)?;
    Ok(true)
}

/// What `notes.save` did.
#[derive(Debug, PartialEq)]
pub enum NotesSaved {
    Saved { version: i64, updated_at: i64 },
    Deleted,
    Conflict { text: String, version: i64 },
}

/// Save the notes text of a meeting when `base_version` is still the stored version: one
/// transaction, never inserts (a deleted meeting stays deleted). The AI part (`enhanced`) stays.
pub fn save_notes(conn: &mut Connection, meeting_id: &str, text: &str, base_version: i64, now: i64) -> Result<NotesSaved, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let mut meeting = read(&tx, Store::Meetings, meeting_id)?;
    let Some(obj) = meeting.as_object_mut() else { return Ok(NotesSaved::Deleted) };
    let notes = obj.get("notes").cloned().unwrap_or(Value::Null);
    let version = notes.get("version").and_then(Value::as_i64).unwrap_or(0);
    if version != base_version {
        let current = notes.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        return Ok(NotesSaved::Conflict { text: current, version });
    }
    let mut next = Map::new();
    next.insert("text".into(), Value::String(text.to_string()));
    next.insert("version".into(), Value::from(version + 1));
    next.insert("updatedAt".into(), Value::from(now));
    if let Some(enhanced) = notes.get("enhanced") {
        next.insert("enhanced".into(), enhanced.clone());
    }
    obj.insert("notes".into(), Value::Object(next));
    put_in(&tx, Store::Meetings, &meeting)?;
    tx.commit().map_err(sql)?;
    Ok(NotesSaved::Saved { version: version + 1, updated_at: now })
}

/// What a write of the AI part of the notes (`notes.enhanced`) did.
#[derive(Debug, PartialEq)]
pub enum EnhancedSaved {
    /// The new `enhanced` and the unchanged notes version.
    Saved { enhanced: Value, version: i64, text: String },
    Deleted,
    /// The notes version moved (enhance) or `createdAt` differs (setBlock).
    Conflict { text: String, version: i64 },
    /// `setBlock`: index out of range or an owner line.
    BadBlock(String),
}

fn notes_of(meeting: &Value) -> Value {
    meeting.get("notes").cloned().filter(Value::is_object).unwrap_or_else(|| serde_json::json!({ "text": "", "version": 0, "updatedAt": 0 }))
}

/// Store `enhanced` when the notes are still at `base_version`. Version and text stay as they are.
/// One transaction, never inserts.
pub fn save_enhanced(conn: &mut Connection, meeting_id: &str, base_version: i64, enhanced: &Value) -> Result<EnhancedSaved, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let mut meeting = read(&tx, Store::Meetings, meeting_id)?;
    let Some(obj) = meeting.as_object_mut() else { return Ok(EnhancedSaved::Deleted) };
    let mut notes = notes_of(&Value::Object(obj.clone()));
    let version = notes["version"].as_i64().unwrap_or(0);
    if version != base_version {
        return Ok(EnhancedSaved::Conflict { text: notes["text"].as_str().unwrap_or("").to_string(), version });
    }
    notes["enhanced"] = enhanced.clone();
    let text = notes["text"].as_str().unwrap_or("").to_string();
    obj.insert("notes".into(), notes);
    put_in(&tx, Store::Meetings, &meeting)?;
    tx.commit().map_err(sql)?;
    Ok(EnhancedSaved::Saved { enhanced: enhanced.clone(), version, text })
}

/// Mark one AI point removed or restored. `created_at` must be the stored `enhanced.createdAt`.
/// The notes version does not move.
pub fn set_block(conn: &mut Connection, meeting_id: &str, created_at: i64, index: usize, removed: bool) -> Result<EnhancedSaved, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let mut meeting = read(&tx, Store::Meetings, meeting_id)?;
    let Some(obj) = meeting.as_object_mut() else { return Ok(EnhancedSaved::Deleted) };
    let mut notes = notes_of(&Value::Object(obj.clone()));
    let version = notes["version"].as_i64().unwrap_or(0);
    let conflict = |notes: &Value| EnhancedSaved::Conflict { text: notes["text"].as_str().unwrap_or("").to_string(), version };
    if notes["enhanced"]["createdAt"].as_i64() != Some(created_at) {
        return Ok(conflict(&notes));
    }
    let Some(block) = notes["enhanced"]["blocks"].get_mut(index) else {
        return Ok(EnhancedSaved::BadBlock("There is no such point.".into()));
    };
    if block["kind"] != "ai" {
        return Ok(EnhancedSaved::BadBlock("Only the AI's points can be removed.".into()));
    }
    if removed {
        block["removed"] = Value::Bool(true);
    } else if let Some(b) = block.as_object_mut() {
        b.remove("removed");
    }
    let (enhanced, text) = (notes["enhanced"].clone(), notes["text"].as_str().unwrap_or("").to_string());
    obj.insert("notes".into(), notes);
    put_in(&tx, Store::Meetings, &meeting)?;
    tx.commit().map_err(sql)?;
    Ok(EnhancedSaved::Saved { enhanced, version, text })
}

fn put_in(tx: &Transaction<'_>, store: Store, value: &Value) -> Result<(), String> {
    if !value.is_object() {
        return Err("Only objects can be stored.".into());
    }
    let key = store.key_of(value)?;
    let json = text(value)?;
    if store == Store::Segments {
        let meeting_id = value
            .get("meetingId")
            .and_then(Value::as_str)
            .ok_or("The segment has no string `meetingId`.")?;
        tx.execute(
            "INSERT INTO segments(id, meeting_id, json) VALUES(?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET meeting_id = excluded.meeting_id, json = excluded.json",
            params![key, meeting_id, json],
        )
        .map_err(sql)?;
    } else {
        tx.execute(
            &format!(
                "INSERT INTO {t}({k}, json) VALUES(?1, ?2) ON CONFLICT({k}) DO UPDATE SET json = excluded.json",
                t = store.table(),
                k = store.key_column()
            ),
            params![key, json],
        )
        .map_err(sql)?;
    }
    Ok(())
}

fn exists(tx: &Transaction<'_>, store: Store, key: &str) -> Result<bool, String> {
    tx.query_row(
        &format!("SELECT 1 FROM {} WHERE {} = ?1", store.table(), store.key_column()),
        [key],
        |_| Ok(()),
    )
    .optional()
    .map(|r| r.is_some())
    .map_err(sql)
}

pub fn get(conn: &Connection, store: &str, key: &str) -> Result<Value, String> {
    read(conn, Store::parse(store)?, key)
}

fn read(conn: &Connection, store: Store, key: &str) -> Result<Value, String> {
    let json: Option<String> = conn
        .query_row(
            &format!("SELECT json FROM {} WHERE {} = ?1", store.table(), store.key_column()),
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    json.map(parse).transpose().map(|v| v.unwrap_or(Value::Null))
}

fn collect(conn: &Connection, query: &str, bind: &[&dyn rusqlite::ToSql]) -> Result<Vec<Value>, String> {
    let mut stmt = conn.prepare(query).map_err(sql)?;
    let rows = stmt.query_map(bind, |r| r.get::<_, String>(0)).map_err(sql)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(parse(row.map_err(sql)?)?);
    }
    Ok(out)
}

pub fn get_all(conn: &Connection, store: &str) -> Result<Vec<Value>, String> {
    let store = Store::parse(store)?;
    collect(conn, &format!("SELECT json FROM {} ORDER BY {}", store.table(), store.key_column()), &[])
}

pub fn get_by_index(conn: &Connection, store: &str, index: &str, key: &str) -> Result<Vec<Value>, String> {
    if Store::parse(store)? != Store::Segments || !matches!(index, "by-meeting" | "meetingId") {
        return Err(format!("Unknown index {index} on {store}."));
    }
    collect(conn, "SELECT json FROM segments WHERE meeting_id = ?1 ORDER BY id", &[&key])
}

pub fn put(conn: &mut Connection, store: &str, value: &Value) -> Result<(), String> {
    let store = Store::parse(store)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let value = keep_notes(&tx, store, value)?;
    put_in(&tx, store, &value)?;
    tx.commit().map_err(sql)
}

pub fn delete(conn: &Connection, store: &str, key: &str) -> Result<(), String> {
    let store = Store::parse(store)?;
    conn.execute(&format!("DELETE FROM {} WHERE {} = ?1", store.table(), store.key_column()), [key])
        .map_err(sql)?;
    Ok(())
}

/// Replace `value` only when its key already exists (one transaction).
pub fn put_if_exists(conn: &mut Connection, store: &str, value: &Value) -> Result<bool, String> {
    let store = Store::parse(store)?;
    let key = store.key_of(value)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    if !exists(&tx, store, &key)? {
        return Ok(false);
    }
    let value = keep_notes(&tx, store, value)?;
    put_in(&tx, store, &value)?;
    tx.commit().map_err(sql)?;
    Ok(true)
}

/// Merge the supplied fields into an existing record without changing its key.
pub fn patch(
    conn: &mut Connection,
    store: &str,
    key: &str,
    mut patch: Map<String, Value>,
) -> Result<Value, String> {
    let store = Store::parse(store)?;
    if store == Store::Meetings {
        for field in PROTECTED {
            patch.remove(*field);
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let mut current = read(&tx, store, key)?;
    if current.is_null() {
        return Ok(Value::Null);
    }
    current.as_object_mut().ok_or("Stored value is not an object.")?.extend(patch);
    if store.key_of(&current)? != key {
        return Err("A patch cannot change the record key.".into());
    }
    put_in(&tx, store, &current)?;
    tx.commit().map_err(sql)?;
    Ok(current)
}

/// Replace an existing record only when it still matches the caller's snapshot.
pub fn put_if_unchanged(
    conn: &mut Connection,
    store: &str,
    value: &Value,
    expected: &Value,
) -> Result<bool, String> {
    let store = Store::parse(store)?;
    let key = store.key_of(value)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let current = read(&tx, store, &key)?;
    if current.is_null() {
        return Ok(false);
    }
    if store == Store::Meetings {
        if without_protected(&current) != without_protected(expected) {
            return Ok(false);
        }
    } else if &current != expected {
        return Ok(false);
    }
    let value = keep_notes(&tx, store, value)?;
    put_in(&tx, store, &value)?;
    tx.commit().map_err(sql)?;
    Ok(true)
}

/// If the meeting exists: replace its segments, then store
/// `{...meeting, ...patch, transcriptionStatus: "completed"}` — all or nothing.
/// A `null` in the patch removes that field (JSON merge-patch).
pub fn commit_transcript(
    conn: &mut Connection,
    meeting_id: &str,
    segments: &[Value],
    patch: &Value,
) -> Result<bool, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let current: Option<String> = tx
        .query_row("SELECT json FROM meetings WHERE id = ?1", [meeting_id], |r| r.get(0))
        .optional()
        .map_err(sql)?;
    let Some(current) = current else { return Ok(false) };
    let mut meeting = match parse(current)? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Value::Object(patch) = patch {
        for (k, v) in patch {
            if v.is_null() {
                meeting.remove(k);
            } else {
                meeting.insert(k.clone(), v.clone());
            }
        }
    }
    meeting.insert("transcriptionStatus".into(), Value::String("completed".into()));
    tx.execute("DELETE FROM segments WHERE meeting_id = ?1", [meeting_id]).map_err(sql)?;
    for segment in segments {
        // The segment belongs to this meeting whatever its own field says.
        let mut segment = segment.clone();
        match segment.as_object_mut() {
            Some(obj) => obj.insert("meetingId".into(), Value::String(meeting_id.to_string())),
            None => return Err("Segments must be objects.".into()),
        };
        put_in(&tx, Store::Segments, &segment)?;
    }
    put_in(&tx, Store::Meetings, &Value::Object(meeting))?;
    tx.commit().map_err(sql)?;
    Ok(true)
}

/// Set `speaker` on the listed segments of a meeting (`{segmentId: speaker}`).
pub fn set_segment_speakers(conn: &mut Connection, meeting_id: &str, speakers: &Map<String, Value>) -> Result<(), String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let rows: Vec<(String, String)> = {
        let mut stmt = tx.prepare("SELECT id, json FROM segments WHERE meeting_id = ?1").map_err(sql)?;
        let rows = stmt
            .query_map([meeting_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(sql)?;
        rows.collect::<Result<_, _>>().map_err(sql)?
    };
    for (id, json) in rows {
        let Some(speaker) = speakers.get(&id) else { continue };
        let mut value = parse(json)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("speaker".into(), speaker.clone());
        }
        tx.execute("UPDATE segments SET json = ?1 WHERE id = ?2", params![text(&value)?, id]).map_err(sql)?;
    }
    tx.commit().map_err(sql)
}

/// The meeting and all its segments, in one transaction.
pub fn delete_meeting(conn: &mut Connection, id: &str) -> Result<(), String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    tx.execute("DELETE FROM segments WHERE meeting_id = ?1", [id]).map_err(sql)?;
    tx.execute("DELETE FROM meetings WHERE id = ?1", [id]).map_err(sql)?;
    tx.commit().map_err(sql)
}

/// `server_db_*` dispatch (`cmd` without the prefix).
pub fn handle(user_dir: &Path, cmd: &str, args: &Args) -> Result<Value, String> {
    let mut conn = open(user_dir)?;
    match cmd {
        "get" => get(&conn, &args.get::<String>("store")?, &key_arg(args)?),
        "get_all" => Ok(Value::Array(get_all(&conn, &args.get::<String>("store")?)?)),
        "get_by_index" => Ok(Value::Array(get_by_index(
            &conn,
            &args.get::<String>("store")?,
            &args.get::<String>("index")?,
            &key_arg(args)?,
        )?)),
        "put" => put(&mut conn, &args.get::<String>("store")?, &args.raw("value")?).map(|_| Value::Null),
        "delete" => delete(&conn, &args.get::<String>("store")?, &key_arg(args)?).map(|_| Value::Null),
        "put_if_exists" => {
            put_if_exists(&mut conn, &args.get::<String>("store")?, &args.raw("value")?).map(Value::Bool)
        }
        "patch" => patch(&mut conn, &args.get::<String>("store")?, &key_arg(args)?, args.get("patch")?),
        "put_if_unchanged" => put_if_unchanged(
            &mut conn, &args.get::<String>("store")?, &args.raw("value")?, &args.raw("expected")?,
        ).map(Value::Bool),
        "commit_transcript" => {
            let segments: Vec<Value> = args.get("segments")?;
            commit_transcript(&mut conn, &args.get::<String>("meetingId")?, &segments, &args.raw("patch")?)
                .map(Value::Bool)
        }
        "set_segment_speakers" => {
            set_segment_speakers(&mut conn, &args.get::<String>("meetingId")?, &args.get::<Map<String, Value>>("speakers")?)
                .map(|_| Value::Null)
        }
        "delete_meeting" => delete_meeting(&mut conn, &args.get::<String>("id")?).map(|_| Value::Null),
        _ => Err(format!("Unknown command: server_db_{cmd}")),
    }
}

fn key_arg(args: &Args) -> Result<String, String> {
    args.get("key")
}

/// Write one table as a JSON array while keeping only one row in memory.
pub fn export_table(conn: Option<&Connection>, store: &str, out: &mut impl std::io::Write) -> Result<(), String> {
    let io_err = |e: std::io::Error| format!("Could not write the export: {e}");
    let store = Store::parse(store)?;
    out.write_all(b"[").map_err(io_err)?;
    if let Some(conn) = conn {
        let mut stmt = conn.prepare(&format!("SELECT json FROM {} ORDER BY {}", store.table(), store.key_column())).map_err(sql)?;
        let mut rows = stmt.query([]).map_err(sql)?;
        let mut first = true;
        while let Some(row) = rows.next().map_err(sql)? {
            if !first {
                out.write_all(b",").map_err(io_err)?;
            }
            let json: String = row.get(0).map_err(sql)?;
            out.write_all(json.as_bytes()).map_err(io_err)?;
            first = false;
        }
    }
    out.write_all(b"]").map_err(io_err)
}

pub fn nt_list(conn: &Connection) -> Result<Vec<Value>, String> {
    collect(conn, "SELECT json FROM notetaker_sessions ORDER BY id", &[])
}

pub fn nt_get(conn: &Connection, id: &str) -> Result<Value, String> {
    let json: Option<String> = conn
        .query_row("SELECT json FROM notetaker_sessions WHERE id = ?1", [id], |r| r.get(0))
        .optional()
        .map_err(sql)?;
    json.map(parse).transpose().map(|v| v.unwrap_or(Value::Null))
}

pub fn nt_put(conn: &mut Connection, id: &str, value: &Value) -> Result<(), String> {
    if !value.is_object() {
        return Err("Only objects can be stored.".into());
    }
    let json = text(value)?;
    conn.execute(
        "INSERT INTO notetaker_sessions(id, json) VALUES(?1, ?2)
         ON CONFLICT(id) DO UPDATE SET json = excluded.json",
        params![id, json],
    )
    .map_err(sql)?;
    Ok(())
}

pub fn nt_patch(conn: &mut Connection, id: &str, patch: Map<String, Value>) -> Result<Value, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let existing: Option<String> = tx
        .query_row("SELECT json FROM notetaker_sessions WHERE id = ?1", [id], |r| r.get(0))
        .optional()
        .map_err(sql)?;
    let Some(existing) = existing else {
        return Ok(Value::Null);
    };
    let mut current = parse(existing)?;
    current.as_object_mut().ok_or("Stored value is not an object.")?.extend(patch);
    tx.execute(
        "UPDATE notetaker_sessions SET json = ?1 WHERE id = ?2",
        params![text(&current)?, id],
    )
    .map_err(sql)?;
    tx.commit().map_err(sql)?;
    Ok(current)
}

pub fn nt_get_segments(conn: &Connection, session_id: &str) -> Result<Vec<Value>, String> {
    collect(conn, "SELECT json FROM notetaker_segments WHERE session_id = ?1 ORDER BY id", &[&session_id])
}

/// Replace a Notetaker session's segments and patch its record atomically.
/// Returns false if the session no longer exists (no-op on deleted sessions).
pub fn nt_commit_segments(
    conn: &mut Connection,
    session_id: &str,
    segments: &[Value],
    patch: &Map<String, Value>,
) -> Result<bool, String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    let existing: Option<String> = tx
        .query_row("SELECT json FROM notetaker_sessions WHERE id = ?1", [session_id], |r| r.get(0))
        .optional()
        .map_err(sql)?;
    let Some(existing) = existing else {
        return Ok(false);
    };
    let mut session = match parse(existing)? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    for (k, v) in patch {
        session.insert(k.clone(), v.clone());
    }
    tx.execute("DELETE FROM notetaker_segments WHERE session_id = ?1", [session_id]).map_err(sql)?;
    for segment in segments {
        let mut segment = segment.clone();
        let seg_id = segment
            .get("id")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
            .ok_or("The segment has no string `id`.")?
            .to_string();
        match segment.as_object_mut() {
            Some(obj) => {
                obj.insert("sessionId".into(), Value::String(session_id.to_string()));
            }
            None => return Err("Segments must be objects.".into()),
        }
        tx.execute(
            "INSERT INTO notetaker_segments(id, session_id, json) VALUES(?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET session_id = excluded.session_id, json = excluded.json",
            params![seg_id, session_id, text(&segment)?],
        )
        .map_err(sql)?;
    }
    tx.execute(
        "UPDATE notetaker_sessions SET json = ?1 WHERE id = ?2",
        params![text(&Value::Object(session))?, session_id],
    )
    .map_err(sql)?;
    tx.commit().map_err(sql)?;
    Ok(true)
}

pub fn nt_delete(conn: &mut Connection, id: &str) -> Result<(), String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
    tx.execute("DELETE FROM notetaker_segments WHERE session_id = ?1", [id]).map_err(sql)?;
    tx.execute("DELETE FROM notetaker_sessions WHERE id = ?1", [id]).map_err(sql)?;
    tx.commit().map_err(sql)
}
