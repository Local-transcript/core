//! The meeting folders: every finished meeting is also copied to a folder
//! the user can open (`<Documents>/Local Transcribe/<title>-<id8>/`: audio,
//! transcript.txt|md|json, agenda.md, diagnostics.json, meeting.json), unless
//! setting `desktop-save-to-disk` is "false". The folder is setting
//! `storage-dir` when set. The core writes it itself after Stop and after
//! each transcription, so it happens with no window open too.
// Ported from local-transcript-ui src/features/meetings/disk-sync.ts and the
// shell's storage.rs / system.rs (storage folder).
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ltc_protocol::RpcError;
use serde_json::{json, Value};

use crate::core::Core;
use crate::{db, export};

const APP_FOLDER: &str = "Local Transcribe";

fn home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}

/// The user's Documents folder (XDG user-dirs on Linux).
pub fn documents_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_DOCUMENTS_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    #[cfg(target_os = "linux")]
    {
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
        if let Ok(text) = std::fs::read_to_string(config.join("user-dirs.dirs")) {
            for line in text.lines() {
                if let Some(v) = line.trim().strip_prefix("XDG_DOCUMENTS_DIR=") {
                    let v = v.trim().trim_matches('"').replace("$HOME", &home().to_string_lossy());
                    if !v.is_empty() {
                        return PathBuf::from(v);
                    }
                }
            }
        }
    }
    let docs = home().join("Documents");
    if docs.is_dir() { docs } else { home() }
}

/// The meeting-folders root: the core's override (`LTC_MIRROR_DIR`), else
/// setting `storage-dir`, else Documents/Local Transcribe. Test builds never
/// fall through to the real Documents folder.
pub fn root(settings: &Value, override_dir: Option<&Path>) -> PathBuf {
    if let Some(d) = override_dir {
        return d.to_path_buf();
    }
    if cfg!(test) {
        return std::env::temp_dir().join(format!("ltc-test-mirror-{}", std::process::id()));
    }
    match settings["storage-dir"].as_str().map(str::trim) {
        Some(p) if !p.is_empty() && Path::new(p).is_absolute() => PathBuf::from(p),
        _ => documents_dir().join(APP_FOLDER),
    }
}

pub fn enabled(settings: &Value) -> bool {
    settings["desktop-save-to-disk"].as_str() != Some("false") && settings["desktop-save-to-disk"] != Value::Bool(false)
}

/// `"Weekly planning-1a2b3c4d"` (the UI's `folderName`).
pub fn folder_name(meeting: &Value) -> String {
    let title = meeting["title"].as_str().unwrap_or("");
    let kept: String = (if title.is_empty() { "meeting" } else { title })
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || c.is_whitespace() || *c == '-')
        .collect();
    let mut base = kept.split_whitespace().collect::<Vec<_>>().join("-");
    base = base.chars().take(60).collect();
    if base.is_empty() {
        base = "meeting".into();
    }
    let id = meeting["id"].as_str().unwrap_or("");
    let tail: String = id.chars().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{base}-{tail}")
}

/// Where the recorder appends a new recording's audio (`recording.start mirrorPath`).
pub fn audio_path(root: &Path, meeting: &Value) -> PathBuf {
    root.join(folder_name(meeting)).join(format!("audio.{}", export::audio_extension(meeting["mimeType"].as_str().unwrap_or("audio/ogg"))))
}

/// Reject absolute paths and `..`.
pub fn safe_relative(path: &str) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for c in Path::new(path).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return Err(format!("Refusing unsafe path: {path}")),
        }
    }
    if out.as_os_str().is_empty() { Err(format!("Refusing unsafe path: {path}")) } else { Ok(out) }
}

fn write(path: &Path, bytes: &[u8]) -> Result<String, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    }
    crate::util::write_atomic(path, bytes, None)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Refresh only `notes.md` of a meeting's folder (after `notes.save`). Nothing when the meeting is
/// gone or has no notes.
pub fn write_notes_md(user_dir: &Path, root: &Path, meeting_id: &str) -> Result<(), String> {
    let meeting = db::get(&db::open(user_dir)?, "meetings", meeting_id)?;
    if meeting.is_null() {
        return Ok(());
    }
    // Only a folder that is already there: Stop's copy makes it (and writes `notes.md` with it).
    let folder = root.join(folder_name(&meeting));
    if !folder.is_dir() {
        return Ok(());
    }
    if let Some(notes) = export::notes_markdown(&meeting) {
        write(&folder.join("notes.md"), notes.as_bytes())?;
    }
    Ok(())
}

/// `if-missing` (default): copy audio only when the folder has none;
/// `copy`: always; `skip`: never (the recorder wrote it while recording).
pub fn mirror_blocking(user_dir: &Path, root: &Path, meeting: &Value, segments: &[Value], audio: &str) -> Result<Vec<String>, String> {
    let folder = root.join(folder_name(meeting));
    let mut written = Vec::new();
    let id = meeting["id"].as_str().unwrap_or("");
    let mime = meeting["mimeType"].as_str().unwrap_or("audio/ogg");
    let tracks: Vec<String> = match meeting["tracks"].as_array() {
        Some(t) if !t.is_empty() => t.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![String::new()],
    };
    if audio != "skip" {
        for track in &tracks {
            let name = if track.is_empty() { format!("audio.{}", export::audio_extension(mime)) } else { format!("{track}.{}", export::audio_extension(mime)) };
            let path = folder.join(name);
            if audio == "if-missing" && std::fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
                continue;
            }
            let chunks = crate::recordings::track_paths(user_dir, id, track).unwrap_or_default();
            if chunks.is_empty() {
                continue;
            }
            let mut bytes = Vec::new();
            for c in chunks {
                bytes.extend(std::fs::read(&c).map_err(|e| format!("Could not read {}: {e}", c.display()))?);
            }
            written.push(write(&path, &bytes)?);
        }
    }
    let agenda: Vec<Value> = meeting["agenda"]["items"].as_array().cloned().unwrap_or_default();
    if !agenda.is_empty() {
        written.push(write(&folder.join("agenda.md"), export::render("agenda", meeting, segments)?.as_bytes())?);
    }
    if let Some(notes) = export::notes_markdown(meeting) {
        written.push(write(&folder.join("notes.md"), notes.as_bytes())?);
    }
    written.push(write(&folder.join("transcript.txt"), export::render("txt", meeting, segments)?.as_bytes())?);
    if !segments.is_empty() {
        written.push(write(&folder.join("transcript.md"), export::render("md", meeting, segments)?.as_bytes())?);
        written.push(write(&folder.join("transcript.json"), export::render("json", meeting, segments)?.as_bytes())?);
    }
    if let Some(d) = meeting.get("diagnostics").filter(|d| !d.is_null()) {
        written.push(write(&folder.join("diagnostics.json"), serde_json::to_string_pretty(d).unwrap_or_default().as_bytes())?);
    }
    let mut info = json!({
        "id": meeting["id"], "title": meeting["title"], "mode": meeting["mode"],
        "startedAt": meeting["startedAt"], "endedAt": meeting.get("endedAt").cloned().unwrap_or(Value::Null),
        "durationMs": meeting.get("durationMs").cloned().unwrap_or(Value::Null),
        "mimeType": meeting["mimeType"], "tracks": tracks, "transcriptionStatus": meeting["transcriptionStatus"],
        "savedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    if !agenda.is_empty() {
        info["agenda"] = export::agenda_json(&agenda);
    }
    written.push(write(&folder.join("meeting.json"), serde_json::to_string_pretty(&info).unwrap_or_default().as_bytes())?);
    Ok(written)
}

fn move_children(from: &Path, to: &Path) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(from) else { return Ok(()) };
    for e in entries.flatten() {
        let target = to.join(e.file_name());
        if target.exists() {
            continue; // never overwrite
        }
        if std::fs::rename(e.path(), &target).is_err() {
            copy_tree(&e.path(), &target)?;
            let _ = if e.path().is_dir() { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
        }
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    if from.is_dir() {
        std::fs::create_dir_all(to).map_err(|e| e.to_string())?;
        for e in std::fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
            copy_tree(&e.path(), &to.join(e.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to).map(|_| ()).map_err(|e| format!("Could not copy {}: {e}", from.display()))
    }
}

impl Core {
    pub(crate) async fn mirror_root(&self) -> PathBuf {
        root(&self.settings_map().await, self.mirror_dir.as_deref())
    }

    /// Copy one meeting to its folder now (when the user has it on).
    pub(crate) async fn mirror_meeting(&self, id: &str, audio: &str, force: bool) -> Result<Vec<String>, String> {
        let settings = self.settings_map().await;
        if !force && !enabled(&settings) {
            return Ok(Vec::new());
        }
        let (dir, root, mid, audio) = (self.ctx.user_dir.clone(), root(&settings, self.mirror_dir.as_deref()), id.to_string(), audio.to_string());
        tokio::task::spawn_blocking(move || {
            let conn = db::open(&dir)?;
            let meeting = db::get(&conn, "meetings", &mid)?;
            if meeting.is_null() {
                return Err("Meeting not found".to_string());
            }
            let segments = db::get_by_index(&conn, "segments", "meetingId", &mid)?;
            drop(conn);
            mirror_blocking(&dir, &root, &meeting, &segments, &audio)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Best-effort background copy (after Stop / a transcription).
    pub(crate) fn mirror_later(self: &Arc<Self>, id: String, audio: &'static str) {
        let core = self.clone();
        tokio::spawn(async move {
            if let Err(e) = core.mirror_meeting(&id, audio, false).await {
                eprintln!("ltcd: could not copy meeting {id} to its folder: {e}");
            }
        });
    }

    pub(crate) async fn export_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<(Value, Option<Vec<u8>>), RpcError> {
        let failed = |e: String| RpcError::failed(e);
        let id = || params["meetingId"].as_str().map(String::from).ok_or_else(|| RpcError::new(ltc_protocol::codes::INVALID_PARAMS, "meetingId is required"));
        match method {
            "export.meeting" => {
                let (mid, format) = (id()?, params["format"].as_str().unwrap_or("md").to_string());
                let dir = self.ctx.user_dir.clone();
                let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
                    if format == "audio" {
                        let mut out = Vec::new();
                        for c in crate::recordings::track_paths(&dir, &mid, "")? {
                            out.extend(std::fs::read(&c).map_err(|e| e.to_string())?);
                        }
                        return Ok(out);
                    }
                    let conn = db::open(&dir)?;
                    let meeting = db::get(&conn, "meetings", &mid)?;
                    if meeting.is_null() {
                        return Err("Meeting not found".into());
                    }
                    let segments = db::get_by_index(&conn, "segments", "meetingId", &mid)?;
                    Ok(export::render(&format, &meeting, &segments)?.into_bytes())
                })
                .await
                .map_err(|e| failed(e.to_string()))?
                .map_err(failed)?;
                Ok((json!({ "bytes": bytes.len() }), Some(bytes)))
            }
            "mirror.dir" => {
                let root = self.mirror_root().await;
                let _ = std::fs::create_dir_all(&root);
                Ok((json!({ "path": root, "enabled": enabled(&self.settings_map().await) }), None))
            }
            "mirror.meeting" => {
                let audio = params["audio"].as_str().unwrap_or("if-missing").to_string();
                if !matches!(audio.as_str(), "if-missing" | "copy" | "skip") {
                    return Err(RpcError::new(ltc_protocol::codes::INVALID_PARAMS, "audio: if-missing | copy | skip"));
                }
                let written = self.mirror_meeting(&id()?, &audio, params["force"] == true).await.map_err(failed)?;
                Ok((json!({ "written": written }), None))
            }
            "mirror.writeFile" => {
                // A file in the meeting folders (the webview recorder's live audio copy).
                let rel = safe_relative(params["relativePath"].as_str().unwrap_or("")).map_err(failed)?;
                let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, params["dataBase64"].as_str().unwrap_or(""))
                    .map_err(|e| failed(format!("Invalid file payload: {e}")))?;
                let (target, append) = (self.mirror_root().await.join(rel), params["append"] == true);
                let path = tokio::task::spawn_blocking(move || -> Result<String, String> {
                    if let Some(dir) = target.parent() {
                        std::fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
                    }
                    if append {
                        use std::io::Write;
                        std::fs::OpenOptions::new().create(true).append(true).open(&target).and_then(|mut f| f.write_all(&bytes))
                    } else {
                        std::fs::write(&target, &bytes)
                    }
                    .map_err(|e| format!("Could not write {}: {e}", target.display()))?;
                    Ok(target.to_string_lossy().into_owned())
                })
                .await
                .map_err(|e| failed(e.to_string()))?
                .map_err(failed)?;
                Ok((json!(path), None))
            }
            "mirror.fileSize" => {
                let rel = safe_relative(params["relativePath"].as_str().unwrap_or("")).map_err(failed)?;
                let target = self.mirror_root().await.join(rel);
                Ok((json!(std::fs::metadata(&target).ok().filter(|m| m.is_file()).map(|m| m.len())), None))
            }
            "mirror.setDir" => {
                let old = self.mirror_root().await;
                let path = params["path"].as_str().unwrap_or("").trim().to_string();
                let new = if path.is_empty() { documents_dir().join(APP_FOLDER) } else { PathBuf::from(&path) };
                if !new.is_absolute() {
                    return Err(failed("Pick a full folder path.".into()));
                }
                if new.starts_with(&old) && new != old {
                    return Err(failed("The new folder cannot be inside the current one.".into()));
                }
                // Before any file moves: the new folder must be one that can be saved.
                let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
                tokio::task::spawn_blocking(move || crate::settings::current(&dir, &key))
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(failed)?;
                let move_files = params["moveFiles"] == true;
                let (n2, o2) = (new.clone(), old.clone());
                tokio::task::spawn_blocking(move || -> Result<(), String> {
                    std::fs::create_dir_all(&n2).map_err(|e| format!("Could not create {}: {e}", n2.display()))?;
                    if move_files && n2 != o2 {
                        move_children(&o2, &n2)?;
                    }
                    Ok(())
                })
                .await
                .map_err(|e| failed(e.to_string()))?
                .map_err(failed)?;
                let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
                let value = if path.is_empty() { String::new() } else { new.to_string_lossy().into_owned() };
                tokio::task::spawn_blocking(move || crate::settings::set(&dir, &key, "storage-dir", Value::String(value)))
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(failed)?;
                Ok((json!({ "path": new }), None))
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_match_the_ui() {
        assert_eq!(folder_name(&json!({ "id": "abcd-1234-5678-9012", "title": "Weekly  planning: Q4!" })), "Weekly-planning-Q4-678-9012");
        assert_eq!(folder_name(&json!({ "id": "12345678", "title": "" })), "meeting-12345678");
        assert_eq!(folder_name(&json!({ "id": "12345678", "title": "???" })), "meeting-12345678");
        // JS `\w` is ASCII: "Żółw plan" keeps only "w plan".
        assert_eq!(folder_name(&json!({ "id": "12345678", "title": "Żółw plan" })), "w-plan-12345678");
        assert!(safe_relative("../x").is_err() && safe_relative("/etc").is_err());
        assert!(!enabled(&json!({ "desktop-save-to-disk": "false" })) && enabled(&json!({})));
    }

    #[test]
    fn mirrors_a_meeting_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let root = tmp.path().join("Docs");
        let m = json!({ "id": "m-00000001", "title": "Sync", "startedAt": 0, "mimeType": "audio/ogg", "transcriptionStatus": "completed",
            "agenda": { "items": [{ "id": "a", "title": "Plan" }] } });
        let chunk = crate::recordings::WriteChunkRequest { meeting_id: "m-00000001".into(), track: String::new(), name: "000000.ogg".into(), data_base64: "T2dnUw==".into() };
        crate::recordings::write_chunk(&user, &chunk, u64::MAX).unwrap();
        let segs = vec![json!({ "sequence": 0, "startMs": 0, "endMs": 1, "text": "hello" })];
        let written = mirror_blocking(&user, &root, &m, &segs, "if-missing").unwrap();
        let folder = root.join("Sync-00000001");
        assert_eq!(std::fs::read(folder.join("audio.ogg")).unwrap(), b"OggS");
        assert_eq!(std::fs::read_to_string(folder.join("transcript.txt")).unwrap(), "Agenda:\n1. Plan\n\nTranscript:\nhello");
        assert!(folder.join("agenda.md").is_file() && folder.join("transcript.json").is_file());
        let info: Value = serde_json::from_str(&std::fs::read_to_string(folder.join("meeting.json")).unwrap()).unwrap();
        assert_eq!(info["agenda"][0]["title"], "Plan");
        assert_eq!(written.len(), 6);
        // Audio already there: not copied again.
        assert_eq!(mirror_blocking(&user, &root, &m, &segs, "if-missing").unwrap().len(), 5);
    }

    #[test]
    fn mirrors_the_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let (user, root) = (tmp.path().join("user"), tmp.path().join("Docs"));
        let m = json!({ "id": "m-00000002", "title": "Sync", "startedAt": 0, "transcriptionStatus": "completed",
            "notes": { "text": "buy milk\n\ncall Ana", "version": 1, "updatedAt": 5, "enhanced": { "blocks": [
                { "kind": "owner", "text": "buy milk" }, { "kind": "ai", "text": "milk is oat" }, { "kind": "ai", "text": "dropped", "removed": true } ] } } });
        let segs = vec![json!({ "sequence": 0, "startMs": 0, "endMs": 1, "text": "hello" })];
        let written = mirror_blocking(&user, &root, &m, &segs, "skip").unwrap();
        let folder = root.join("Sync-00000002");
        assert_eq!(std::fs::read_to_string(folder.join("notes.md")).unwrap(), "# Sync\n\n## Notes\n\nbuy milk\n\n- milk is oat *(AI)*\n\ncall Ana\n");
        assert!(std::fs::read_to_string(folder.join("transcript.txt")).unwrap().starts_with("Notes:\nbuy milk\n(AI) milk is oat\ncall Ana\n\nhello"));
        assert!(written.iter().any(|p| p.ends_with("notes.md")));
        // No notes, no notes.md.
        let plain = json!({ "id": "m-00000003", "title": "Plain", "startedAt": 0 });
        mirror_blocking(&user, &root, &plain, &segs, "skip").unwrap();
        assert!(!root.join("Plain-00000003").join("notes.md").exists());
    }
}
