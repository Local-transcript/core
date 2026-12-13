//! `migrate.*`: bring the desktop app's own files into the core, once.
//!
//! The desktop app (`io.localtranscribe.app`, local-transcript ≤ 0.x) keeps:
//! - native recordings in `<app data>/recordings/meetings/<id>/…` (same layout
//!   as the core's store: copied as they are);
//! - settings in `<app config>/settings.json` (plain JSON, 0600): each key the
//!   core does not have yet is imported; the transcription model and language
//!   also become `transcription.model` / `transcription.language`;
//! - meetings, transcripts and webview recordings in WebKit's IndexedDB/OPFS,
//!   which only the webview can read: the new UI pushes those through
//!   `db.*` and `recordings.writeChunk`.
//!
//! Nothing of the old app is changed or deleted: it keeps working until the
//! user removes it.
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::{recordings, settings};

const IDENTIFIER: &str = "io.localtranscribe.app";
/// Set once the files were imported (ms since the epoch).
pub const DONE_KEY: &str = "migrate.filesImportedAt";

/// The desktop app's (data, config) folders, as Tauri resolves them.
/// `LT_LEGACY_DATA_DIR` / `LT_LEGACY_CONFIG_DIR` override (tests, odd setups).
pub fn legacy_dirs() -> Option<(PathBuf, PathBuf)> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let (Some(d), Some(c)) = (env("LT_LEGACY_DATA_DIR"), env("LT_LEGACY_CONFIG_DIR")) {
        return Some((d, c));
    }
    let home = env("HOME").or_else(|| env("USERPROFILE"))?;
    #[cfg(target_os = "macos")]
    {
        let d = home.join("Library/Application Support").join(IDENTIFIER);
        Some((d.clone(), d))
    }
    #[cfg(windows)]
    {
        let roaming = env("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"));
        let d = roaming.join(IDENTIFIER);
        Some((d.clone(), d))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let data = env("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        let config = env("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        Some((data.join(IDENTIFIER), config.join(IDENTIFIER)))
    }
}

fn legacy_settings(config: &Path) -> Map<String, Value> {
    std::fs::read(config.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

fn recording_ids(store: &Path) -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(store)
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    ids.retain(|id| recordings::valid_segment(id));
    ids.sort();
    ids
}

/// What the desktop app left that the core can import.
pub fn scan(user_dir: &Path, key: &[u8; 32]) -> Value {
    let done = settings::load(user_dir, key).get(DONE_KEY).cloned().unwrap_or(Value::Null);
    let Some((data, config)) = legacy_dirs() else {
        return json!({ "found": false, "importedAt": done });
    };
    // The old store has the core's layout: `<data>/recordings/meetings/<id>`.
    let legacy_user = data.clone();
    let store = recordings::root(&legacy_user);
    let mine = recordings::root(user_dir);
    let list: Vec<Value> = recording_ids(&store)
        .into_iter()
        .map(|id| {
            let tracks = recordings::list(&legacy_user, &id).unwrap_or_default();
            let chunks: usize = tracks.iter().map(|t| t.chunks.len()).sum();
            let mime = recordings::read_meta(&legacy_user, &id)
                .ok()
                .flatten()
                .and_then(|m| serde_json::from_str::<Value>(&m).ok())
                .and_then(|m| m["mimeType"].as_str().map(String::from));
            json!({ "meetingId": id, "chunks": chunks, "mimeType": mime, "imported": mine.join(&id).exists() })
        })
        .collect();
    let keys: Vec<String> = legacy_settings(&config).keys().cloned().collect();
    json!({
        "found": store.is_dir() || !keys.is_empty(),
        "dataDir": data, "configDir": config,
        "recordings": list, "settingsKeys": keys,
        "importedAt": done,
    })
}

/// Copy the recordings the core lacks and the settings it does not have.
pub fn import_files(user_dir: &Path, key: &[u8; 32]) -> Result<Value, String> {
    let (data, config) = legacy_dirs().ok_or("The desktop app's folders could not be found.")?;
    let store = recordings::root(&data);
    let mine = recordings::root(user_dir);
    let (mut copied, mut skipped) = (0usize, 0usize);
    for id in recording_ids(&store) {
        let dest = mine.join(&id);
        if dest.exists() {
            skipped += 1;
            continue;
        }
        // Into a temp folder first: an interrupted import leaves nothing half-copied.
        let tmp = mine.join(format!(".import-{id}"));
        let _ = std::fs::remove_dir_all(&tmp);
        let copy = || -> Result<(), String> {
            let meta = recordings::read_meta(&data, &id)?;
            for t in recordings::list(&data, &id)? {
                let from = if t.track.is_empty() { store.join(&id) } else { store.join(&id).join(&t.track) };
                let to = if t.track.is_empty() { tmp.clone() } else { tmp.join(&t.track) };
                std::fs::create_dir_all(&to).map_err(|e| format!("Could not create {}: {e}", to.display()))?;
                for c in &t.chunks {
                    std::fs::copy(from.join(c), to.join(c)).map_err(|e| format!("Could not copy {c} of {id}: {e}"))?;
                }
            }
            if let Some(meta) = meta {
                std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
                crate::util::write_atomic(&tmp.join("meta.json"), meta.as_bytes(), None)?;
            }
            std::fs::rename(&tmp, &dest).map_err(|e| format!("Could not move {id} into place: {e}"))
        };
        if let Err(e) = copy() {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
        copied += 1;
    }

    let current = settings::load(user_dir, key);
    let mut imported = 0usize;
    let mut set = |name: &str, value: Value| -> Result<(), String> {
        if current.contains_key(name) || value.is_null() {
            return Ok(());
        }
        settings::set(user_dir, key, name, value)?;
        imported += 1;
        Ok(())
    };
    let legacy = legacy_settings(&config);
    if let Some(model) = legacy.get("asr-model-meta-desktop").and_then(|m| m["modelId"].as_str().or(m["model"].as_str())) {
        set("transcription.model", json!(model))?;
    }
    if let Some(lang) = legacy.get("asr-language-desktop").and_then(Value::as_str) {
        set("transcription.language", json!(lang))?;
    }
    for (k, v) in legacy {
        set(&k, v)?;
    }
    let now = crate::recording::now_ms();
    settings::set(user_dir, key, DONE_KEY, json!(now))?;
    Ok(json!({ "recordingsCopied": copied, "recordingsSkipped": skipped, "settingsImported": imported, "importedAt": now }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_recordings_and_settings_once_without_touching_the_old_app() {
        let root = tempfile::tempdir().unwrap();
        let (data, config, core) = (root.path().join("old-data"), root.path().join("old-config"), root.path().join("core"));
        let rec = data.join("recordings/meetings/m1");
        std::fs::create_dir_all(&rec).unwrap();
        std::fs::write(rec.join("000000.ogg"), b"OggS1").unwrap();
        std::fs::write(rec.join("000001.ogg"), b"OggS2").unwrap();
        std::fs::write(rec.join("meta.json"), br#"{"mimeType":"audio/ogg;codecs=opus","native":true}"#).unwrap();
        std::fs::create_dir_all(data.join("recordings/meetings/m2/microphone")).unwrap();
        std::fs::write(data.join("recordings/meetings/m2/microphone/000001.webm"), b"webm").unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("settings.json"),
            br#"{"asr-model-meta-desktop":{"modelId":"large-v3-turbo","status":"ready"},"asr-language-desktop":"pl","gitlab-config":{"url":"x"}}"#,
        )
        .unwrap();
        std::env::set_var("LT_LEGACY_DATA_DIR", &data);
        std::env::set_var("LT_LEGACY_CONFIG_DIR", &config);
        let key = [3u8; 32];
        settings::set(&core, &key, "gitlab-config", json!({"url": "mine"})).unwrap();

        let before = scan(&core, &key);
        assert_eq!(before["found"], true);
        assert_eq!(before["recordings"].as_array().unwrap().len(), 2);
        assert_eq!(before["recordings"][0]["imported"], false);
        assert_eq!(before["recordings"][0]["mimeType"], "audio/ogg;codecs=opus");

        let out = import_files(&core, &key).unwrap();
        assert_eq!(out["recordingsCopied"], 2);
        assert_eq!(std::fs::read(core.join("recordings/meetings/m1/000001.ogg")).unwrap(), b"OggS2");
        assert_eq!(std::fs::read(core.join("recordings/meetings/m2/microphone/000001.webm")).unwrap(), b"webm");
        assert!(core.join("recordings/meetings/m1/meta.json").exists());
        let s = settings::load(&core, &key);
        assert_eq!(s["transcription.model"], "large-v3-turbo");
        assert_eq!(s["transcription.language"], "pl");
        assert_eq!(s["gitlab-config"]["url"], "mine", "the core's own settings win");
        assert!(s.contains_key(DONE_KEY));
        // The old app is untouched; a second run copies nothing.
        assert!(rec.join("000000.ogg").exists());
        assert_eq!(import_files(&core, &key).unwrap()["recordingsSkipped"], 2);
        assert_eq!(scan(&core, &key)["recordings"][0]["imported"], true);
        std::env::remove_var("LT_LEGACY_DATA_DIR");
        std::env::remove_var("LT_LEGACY_CONFIG_DIR");
    }
}
