//! Work the core does on its own, from the user's settings:
//! - `auto-transcribe` = "true": transcribe each recording when it stops
//!   (not when a live transcript was kept, and only with a model installed).
//! - `keep-audio` = "30d" | "exported": remove the audio of transcribed
//!   meetings older than 30 days / whose audio was exported. Transcripts stay.
// Ported from local-transcript-ui src/app/store.tsx (finishStop, applyRetention).
use std::sync::Arc;
use std::time::Duration;

use ltc_protocol::RpcError;
use serde_json::{json, Value};

use crate::core::Core;
use crate::db;

const DAY_MS: u64 = 24 * 3600 * 1000;

/// Meetings whose audio the `keep-audio` rule removes now.
pub fn due_for_removal(meetings: &[Value], rule: &str, now: u64, active: Option<&str>) -> Vec<String> {
    if !matches!(rule, "30d" | "exported") {
        return Vec::new();
    }
    meetings
        .iter()
        .filter(|m| {
            m["audioRemovedAt"].is_null()
                && m["unfinished"] != true
                && m["id"].as_str() != active
                && m["transcriptionStatus"] == "completed"
                && if rule == "30d" {
                    m["createdAt"].as_u64().is_some_and(|c| now.saturating_sub(c) > 30 * DAY_MS)
                } else {
                    m["exports"]["audio"].as_bool() == Some(true) || (m["exports"]["audio"].is_number())
                }
        })
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect()
}

impl Core {
    /// Background work for the daemon's lifetime: retention shortly after
    /// start, then daily.
    pub fn start_background(self: &Arc<Self>) {
        let core = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            loop {
                if let Err(e) = core.apply_retention(false).await {
                    eprintln!("ltcd: keep-audio rule failed: {e}");
                }
                tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
            }
        });
    }

    pub(crate) async fn apply_retention(&self, dry_run: bool) -> Result<Vec<String>, String> {
        let settings = self.settings_map().await;
        let rule = settings["keep-audio"].as_str().unwrap_or("always").to_string();
        let active = crate::recorder::status(false).meeting_id;
        let dir = self.ctx.user_dir.clone();
        let now = crate::recording::now_ms();
        let removed = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
            let mut conn = db::open(&dir)?;
            let mut due = due_for_removal(&db::get_all(&conn, "meetings")?, &rule, now, active.as_deref());
            due.retain(|id| !crate::recording::recording_now(id)); // same guard as meetings.delete
            if dry_run {
                return Ok(due);
            }
            for id in &due {
                crate::recordings::delete(&dir, id)?;
                let mut patch = serde_json::Map::new();
                patch.insert("audioRemovedAt".into(), json!(now));
                db::patch(&mut conn, "meetings", id, patch)?;
            }
            Ok(due)
        })
        .await
        .map_err(|e| e.to_string())??;
        if !dry_run {
            for id in &removed {
                self.emit("meeting.changed", json!({ "id": id, "change": "updated" }));
            }
        }
        Ok(removed)
    }

    /// After Stop: start the whole-file transcription when the user asked for it.
    pub(crate) fn auto_transcribe_later(self: &Arc<Self>, id: String, live: bool) {
        if live {
            return; // the live transcript is kept instead
        }
        let core = self.clone();
        tokio::spawn(async move {
            if core.settings_map().await["auto-transcribe"].as_str() != Some("true") {
                return;
            }
            let models = core.engine_json("native_asr_models", json!({})).await.unwrap_or(Value::Null);
            let installed = models.as_array().is_some_and(|a| a.iter().any(|m| m["installed"] != false));
            if !installed {
                return;
            }
            if let Err(e) = core.transcription("transcription.start", json!({ "meetingId": id })).await {
                eprintln!("ltcd: auto-transcribe of {id} did not start: {}", e.message);
            }
        });
    }

    pub(crate) async fn retention_methods(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "retention.apply" => {
                let removed = self.apply_retention(params["dryRun"] == true).await.map_err(RpcError::failed)?;
                Ok(json!({ "meetingIds": removed }))
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_audio_rule() {
        let now = 100 * DAY_MS;
        let ms = vec![
            json!({ "id": "old", "createdAt": 10 * DAY_MS, "transcriptionStatus": "completed" }),
            json!({ "id": "new", "createdAt": 90 * DAY_MS, "transcriptionStatus": "completed" }),
            json!({ "id": "untranscribed", "createdAt": 1, "transcriptionStatus": "not_started" }),
            json!({ "id": "gone", "createdAt": 1, "transcriptionStatus": "completed", "audioRemovedAt": 5 }),
            json!({ "id": "exported", "createdAt": 99 * DAY_MS, "transcriptionStatus": "completed", "exports": { "audio": 12 } }),
            json!({ "id": "live", "createdAt": 1, "transcriptionStatus": "completed" }),
        ];
        assert_eq!(due_for_removal(&ms, "30d", now, Some("live")), ["old"]);
        assert_eq!(due_for_removal(&ms, "exported", now, None), ["exported"]);
        assert!(due_for_removal(&ms, "always", now, None).is_empty());
    }
}
