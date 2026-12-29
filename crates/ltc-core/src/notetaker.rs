//! Notetaker (Mind Flow): dedicated voice-capture and comprehensive-transcript domain,
//! isolated from `meetings` / `segments` tables and `recordings/meetings`.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use ltc_protocol::{codes, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::core::{blocking, str_param, Core};
use crate::recording::{new_id, now_ms};
use crate::summary::{self, LlmConfig};
use crate::transcription::{self, Options};
use crate::util::lock;
use crate::{db, recorder, recordings};

const CHUNK_MS: u64 = 5_000;
const MAX_LLM_CHARS: usize = 120_000;
const PARAGRAPH_GAP_MS: i64 = 2_500;
const PARAGRAPH_TARGET_CHARS: usize = 500;

pub const INTERRUPTED_REASON: &str = "Mind Flow capture was interrupted (the core stopped). Retry to transcribe the saved audio.";

const MIND_FLOW_SYSTEM: &str = "You turn a spoken stream-of-consciousness recording into a complete, thorough, well-structured Markdown transcript.
Preserve every idea, detail, reasoning step, nuance, and concrete example the speaker expressed — do NOT summarize or condense into a brief bullet list.
Organize the text into clean prose paragraphs grouped under logical Markdown topic headings (`## Heading`).
Remove only filler words, verbal stutters, and false starts while staying faithful to the speaker's meaning and voice.
Write in the language of the transcript. Output only the Markdown document with no preamble or meta-commentary.";

pub fn audio_root(user_dir: &Path) -> PathBuf {
    user_dir.join("recordings").join("notetaker")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotetakerPhase {
    Recording,
    Paused,
    Stopping,
    Transcribing,
    Preparing,
    Ready,
    Failed,
}

impl NotetakerPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Paused => "paused",
            Self::Stopping => "stopping",
            Self::Transcribing => "transcribing",
            Self::Preparing => "preparing",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ComprehensiveTranscript {
    pub markdown: String,
    /// `"llm"` or `"fallback"`
    pub mode: String,
    pub model: Option<String>,
    pub fallback_reason: Option<String>,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotetakerSegment {
    pub id: String,
    pub session_id: String,
    pub sequence: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotetakerNote {
    pub id: String,
    pub title: String,
    pub mode: String,
    pub phase: NotetakerPhase,
    pub created_at: u64,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub transcript: Option<ComprehensiveTranscript>,
    pub segment_count: usize,
    pub asr_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obsidian: Option<Value>,
}

#[derive(Default)]
pub struct NotetakerState {
    closing: Mutex<Option<String>>,
    processing: Mutex<HashSet<String>>,
}

impl NotetakerState {
    pub fn any_active(&self) -> bool {
        lock(&self.closing).is_some() || !lock(&self.processing).is_empty()
    }

    fn is_closing(&self, id: &str) -> bool {
        lock(&self.closing).as_deref() == Some(id)
    }

    fn is_processing(&self, id: &str) -> bool {
        lock(&self.processing).contains(id)
    }

    fn processing_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = lock(&self.processing).iter().cloned().collect();
        ids.sort();
        ids
    }
}

struct ClosingGuard(Arc<Core>);

impl ClosingGuard {
    fn begin(core: &Arc<Core>, id: &str) -> Self {
        *lock(&core.notetaker.closing) = Some(id.to_string());
        Self(core.clone())
    }
}

impl Drop for ClosingGuard {
    fn drop(&mut self) {
        *lock(&self.0.notetaker.closing) = None;
    }
}

struct ProcessingGuard(Arc<Core>, String);

impl ProcessingGuard {
    fn register(core: &Arc<Core>, id: &str) -> Option<Self> {
        let mut set = lock(&core.notetaker.processing);
        if !set.insert(id.to_string()) {
            return None;
        }
        Some(Self(core.clone(), id.to_string()))
    }
}

impl Drop for ProcessingGuard {
    fn drop(&mut self) {
        lock(&self.0.notetaker.processing).remove(&self.1);
    }
}

fn default_title(ms: u64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(ms as i64).single() {
        Some(t) => format!("Mind Flow {}", t.format("%Y-%m-%d %H:%M")),
        None => "Mind Flow".into(),
    }
}

fn ends_sentence(s: &str) -> bool {
    let trimmed = s.trim_end_matches(['"', '\'', ')', ']', ' ']);
    trimmed.ends_with(['.', '!', '?', '…'])
}

/// Deterministic fallback formatter: merges segments into readable paragraphs split at
/// pause gaps > 2.5 s or sentence boundaries around ~500 characters.
pub fn format_clean_paragraphs(segments: &[NotetakerSegment]) -> String {
    let mut ordered: Vec<&NotetakerSegment> = segments.iter().collect();
    ordered.sort_by_key(|s| s.sequence);

    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_end_ms: Option<i64> = None;

    for seg in ordered {
        let cleaned: String = seg.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() {
            continue;
        }
        let gap_split = prev_end_ms.is_some_and(|prev| seg.start_ms.saturating_sub(prev) > PARAGRAPH_GAP_MS);
        let length_split = !current.is_empty() && current.chars().count() >= PARAGRAPH_TARGET_CHARS && ends_sentence(&current);
        if !current.is_empty() && (gap_split || length_split) {
            paragraphs.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&cleaned);
        prev_end_ms = Some(seg.end_ms);
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }
    paragraphs.join("\n\n")
}

fn raw_transcript_text(segments: &[NotetakerSegment]) -> String {
    let mut ordered: Vec<&NotetakerSegment> = segments.iter().collect();
    ordered.sort_by_key(|s| s.sequence);
    ordered
        .into_iter()
        .filter_map(|s| {
            let t = s.text.trim();
            if t.is_empty() {
                return None;
            }
            let ms = s.start_ms.max(0);
            Some(format!("[{:02}:{:02}] {}", ms / 60_000, (ms % 60_000) / 1_000, t))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn meeting_busy_err() -> RpcError {
    RpcError::new(codes::BUSY, "A meeting is currently recording. Stop it first.")
}

fn parse_note(v: Value) -> Result<NotetakerNote, String> {
    serde_json::from_value(v).map_err(|e| format!("Stored Notetaker session is damaged: {e}"))
}

fn parse_segments(vals: Vec<Value>) -> Result<Vec<NotetakerSegment>, String> {
    let mut out = Vec::with_capacity(vals.len());
    for v in vals {
        out.push(serde_json::from_value(v).map_err(|e| format!("Stored Notetaker segment is damaged: {e}"))?);
    }
    out.sort_by_key(|s: &NotetakerSegment| s.sequence);
    Ok(out)
}

async fn off<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(work).await.map_err(|e| RpcError::failed(format!("Background task failed: {e}")))
}

impl Core {
    pub(crate) async fn notetaker_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "notetaker.status" => self.notetaker_status().await,
            "notetaker.start" => self.start_notetaker(params).await,
            "notetaker.stop" => self.stop_notetaker().await,
            "notetaker.toggle" => self.toggle_notetaker(params).await,
            "notetaker.pause" => self.pause_notetaker(true).await,
            "notetaker.resume" => self.pause_notetaker(false).await,
            "notetaker.list" => self.list_notetaker(params).await,
            "notetaker.get" => self.get_notetaker(params).await,
            "notetaker.rename" => self.rename_notetaker(params).await,
            "notetaker.prepare" => self.prepare_notetaker(params).await,
            "notetaker.exportObsidian" => self.export_obsidian_notetaker(params).await,
            "notetaker.delete" => self.delete_notetaker(params).await,
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }

    async fn notetaker_status(self: &Arc<Self>) -> Result<Value, RpcError> {
        let processing_ids = self.notetaker.processing_ids();
        let closing_id = lock(&self.notetaker.closing).clone();
        let active = if recorder::owner() == Some(recorder::Owner::Notetaker) {
            let status = off(|| recorder::status(false)).await?;
            if let Some(id) = status.meeting_id {
                let dir = self.ctx.user_dir.clone();
                let nid = id.clone();
                let note = blocking(move || {
                    let v = db::nt_get(&db::open(&dir)?, &nid)?;
                    if v.is_null() { Ok(None) } else { parse_note(v).map(Some) }
                })
                .await?;
                let phase = if status.state == "paused" { "paused" } else { "recording" };
                let (title, mode, started_at) = match note {
                    Some(n) => (n.title, n.mode, n.started_at),
                    None => (String::new(), "speaker".into(), 0),
                };
                Some(json!({
                    "id": id,
                    "title": title,
                    "phase": phase,
                    "mode": mode,
                    "startedAt": started_at,
                    "elapsedMs": status.elapsed_ms,
                    "levels": status.levels,
                }))
            } else {
                None
            }
        } else if let Some(id) = closing_id {
            let dir = self.ctx.user_dir.clone();
            let nid = id.clone();
            let note = blocking(move || {
                let v = db::nt_get(&db::open(&dir)?, &nid)?;
                if v.is_null() { Ok(None) } else { parse_note(v).map(Some) }
            })
            .await?;
            let (title, mode, started_at, elapsed_ms) = match note {
                Some(n) => (n.title, n.mode, n.started_at, n.duration_ms),
                None => (String::new(), "speaker".into(), 0, 0),
            };
            Some(json!({
                "id": id,
                "title": title,
                "phase": "stopping",
                "mode": mode,
                "startedAt": started_at,
                "elapsedMs": elapsed_ms,
                "levels": [],
            }))
        } else {
            None
        };
        Ok(json!({ "active": active, "processingIds": processing_ids }))
    }

    async fn start_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        match recorder::owner() {
            Some(recorder::Owner::Meeting) => return Err(meeting_busy_err()),
            Some(recorder::Owner::Notetaker) => {
                return Err(RpcError::new(codes::BUSY, "Notetaker (Mind Flow) is already recording."));
            }
            None => {}
        }
        let text = |k: &str| params.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let mode = text("mode").unwrap_or_else(|| "speaker".into());
        if !matches!(mode.as_str(), "speaker" | "device" | "dual") {
            return Err(RpcError::new(codes::INVALID_PARAMS, format!("Unknown recording mode: {mode} (speaker | device | dual)")));
        }
        let now = now_ms();
        let id = new_id();
        let title = text("title").unwrap_or_else(|| default_title(now));
        let request = recorder::StartRequest {
            meeting_id: id.clone(),
            mode: mode.clone(),
            microphone: text("microphone"),
            output: text("output"),
            mirror_path: None,
            live: false,
            started_at: now,
            owner: recorder::Owner::Notetaker,
        };
        let root = audio_root(self.data_dir());
        let reply = off(move || recorder::start(&root, request)).await?.map_err(RpcError::failed)?;

        let note = NotetakerNote {
            id: id.clone(),
            title: title.clone(),
            mode,
            phase: NotetakerPhase::Recording,
            created_at: now,
            started_at: now,
            ended_at: None,
            duration_ms: 0,
            error: None,
            transcript: None,
            segment_count: 0,
            asr_model: None,
            obsidian: None,
        };
        let record = serde_json::to_value(&note).map_err(|e| RpcError::failed(e.to_string()))?;
        let dir = self.ctx.user_dir.clone();
        let nid = id.clone();
        if let Err(e) = blocking(move || db::nt_put(&mut db::open(&dir)?, &nid, &record)).await {
            let _ = off(recorder::stop).await;
            let root = audio_root(self.data_dir());
            let nid = id.clone();
            let _ = off(move || recordings::delete_in(&root, &nid)).await;
            return Err(e);
        }

        self.host_recording_started().await;
        self.emit("notetaker.state", json!({ "id": id, "phase": "recording" }));
        self.emit("notetaker.changed", json!({ "id": id, "change": "created" }));
        Ok(json!({ "id": id, "title": title, "phase": "recording", "inputs": reply.inputs }))
    }

    pub(crate) async fn stop_notetaker(self: &Arc<Self>) -> Result<Value, RpcError> {
        match recorder::owner() {
            Some(recorder::Owner::Meeting) => return Err(meeting_busy_err()),
            None => return Err(RpcError::failed("No Notetaker recording is running.")),
            Some(recorder::Owner::Notetaker) => {}
        }
        let Some(id) = recorder::status(false).meeting_id else {
            return Err(RpcError::failed("No Notetaker recording is running."));
        };
        let _closing = ClosingGuard::begin(self, &id);
        self.emit("notetaker.state", json!({ "id": id, "phase": "stopping" }));
        let reply = off(recorder::stop).await?.map_err(RpcError::failed)?;
        let _ = self.host_recording_stopped().await;

        let mut patch = Map::new();
        patch.insert("endedAt".into(), json!(now_ms()));
        patch.insert("durationMs".into(), json!(reply.duration_ms));
        patch.insert("phase".into(), json!(NotetakerPhase::Transcribing));
        patch.insert("error".into(), Value::Null);
        let dir = self.ctx.user_dir.clone();
        let nid = id.clone();
        blocking(move || db::nt_patch(&mut db::open(&dir)?, &nid, patch).map(|_| ())).await?;

        self.emit("notetaker.state", json!({ "id": id, "phase": "transcribing" }));
        self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));

        if let Some(guard) = ProcessingGuard::register(self, &id) {
            let core = self.clone();
            let nid = id.clone();
            tokio::spawn(async move {
                core.run_pipeline(nid, false, false, guard).await;
            });
        }
        Ok(json!({ "id": id, "phase": "transcribing", "durationMs": reply.duration_ms }))
    }

    async fn toggle_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        match recorder::owner() {
            None => {
                let mut res = self.start_notetaker(params).await?;
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("action".into(), json!("started"));
                }
                Ok(res)
            }
            Some(recorder::Owner::Notetaker) => {
                let mut res = self.stop_notetaker().await?;
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("action".into(), json!("stopped"));
                }
                Ok(res)
            }
            Some(recorder::Owner::Meeting) => Err(meeting_busy_err()),
        }
    }

    async fn pause_notetaker(self: &Arc<Self>, paused: bool) -> Result<Value, RpcError> {
        match recorder::owner() {
            Some(recorder::Owner::Meeting) => return Err(meeting_busy_err()),
            None => return Err(RpcError::failed("No Notetaker recording is running.")),
            Some(recorder::Owner::Notetaker) => {}
        }
        off(move || recorder::set_paused(paused)).await?.map_err(RpcError::failed)?;
        let status = recorder::status(false);
        let phase = if paused { NotetakerPhase::Paused } else { NotetakerPhase::Recording };
        if let Some(id) = status.meeting_id {
            let dir = self.ctx.user_dir.clone();
            let nid = id.clone();
            let patch = Map::from_iter([("phase".to_string(), json!(phase))]);
            let _ = blocking(move || db::nt_patch(&mut db::open(&dir)?, &nid, patch).map(|_| ())).await;
            self.emit("notetaker.state", json!({ "id": id, "phase": phase.as_str() }));
            self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));
        }
        Ok(Value::Null)
    }

    async fn list_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        let limit = params.get("limit").and_then(Value::as_u64).map(|n| n as usize);
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);
        let dir = self.ctx.user_dir.clone();
        blocking(move || {
            let conn = db::open(&dir)?;
            let mut notes: Vec<NotetakerNote> = db::nt_list(&conn)?
                .into_iter()
                .map(parse_note)
                .collect::<Result<_, _>>()?;
            if let Some(q) = query {
                let mut matched = Vec::with_capacity(notes.len());
                for note in notes {
                    let title_hit = note.title.to_lowercase().contains(&q);
                    let md_hit = note
                        .transcript
                        .as_ref()
                        .is_some_and(|t| t.markdown.to_lowercase().contains(&q));
                    let seg_hit = if !title_hit && !md_hit {
                        db::nt_get_segments(&conn, &note.id)?
                            .iter()
                            .any(|s| s.get("text").and_then(Value::as_str).is_some_and(|t| t.to_lowercase().contains(&q)))
                    } else {
                        false
                    };
                    if title_hit || md_hit || seg_hit {
                        matched.push(note);
                    }
                }
                notes = matched;
            }
            notes.sort_by_key(|n| std::cmp::Reverse(n.created_at));
            if let Some(n) = limit {
                notes.truncate(n);
            }
            serde_json::to_value(notes).map_err(|e| e.to_string())
        })
        .await
    }

    async fn get_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        let id = str_param(&params, "id")?;
        let dir = self.ctx.user_dir.clone();
        blocking(move || {
            let conn = db::open(&dir)?;
            let v = db::nt_get(&conn, &id)?;
            if v.is_null() {
                return Err(format!("No Notetaker session with id {id}"));
            }
            let note = parse_note(v)?;
            let segments = parse_segments(db::nt_get_segments(&conn, &id)?)?;
            Ok(json!({ "note": note, "segments": segments }))
        })
        .await
    }

    async fn rename_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        let id = str_param(&params, "id")?;
        let title = str_param(&params, "title")?;
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(RpcError::failed("The title cannot be empty."));
        }
        let dir = self.ctx.user_dir.clone();
        let nid = id.clone();
        let patch = Map::from_iter([("title".to_string(), json!(trimmed))]);
        let updated = blocking(move || db::nt_patch(&mut db::open(&dir)?, &nid, patch)).await?;
        if updated.is_null() {
            return Err(RpcError::failed(format!("No Notetaker session with id {id}")));
        }
        self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));
        Ok(Value::Null)
    }

    async fn prepare_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        let id = str_param(&params, "id")?;
        let fallback = params.get("fallback").and_then(Value::as_bool).unwrap_or(false);
        if self.is_notetaker_recording(&id) || self.notetaker.is_closing(&id) {
            return Err(RpcError::new(codes::RECORDING_ACTIVE, "This Mind Flow session is still recording. Stop it first."));
        }
        let dir = self.ctx.user_dir.clone();
        let nid = id.clone();
        let has_segments = blocking(move || {
            let conn = db::open(&dir)?;
            if db::nt_get(&conn, &nid)?.is_null() {
                return Err(format!("No Notetaker session with id {nid}"));
            }
            Ok(!db::nt_get_segments(&conn, &nid)?.is_empty())
        })
        .await?;

        let Some(guard) = ProcessingGuard::register(self, &id) else {
            return Err(RpcError::new(codes::BUSY, "This Mind Flow session is already being processed."));
        };
        let phase = if has_segments { NotetakerPhase::Preparing } else { NotetakerPhase::Transcribing };
        let dir = self.ctx.user_dir.clone();
        let nid = id.clone();
        let patch = Map::from_iter([
            ("phase".to_string(), json!(phase)),
            ("error".to_string(), Value::Null),
        ]);
        blocking(move || db::nt_patch(&mut db::open(&dir)?, &nid, patch).map(|_| ())).await?;

        self.emit("notetaker.state", json!({ "id": id, "phase": phase.as_str() }));
        self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));

        let core = self.clone();
        let nid = id.clone();
        tokio::spawn(async move {
            core.run_pipeline(nid, has_segments, fallback, guard).await;
        });
        Ok(json!({ "id": id, "phase": phase.as_str() }))
    }

    async fn export_obsidian_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        let id = str_param(&params, "id")?;
        let cfg = crate::obsidian::config(&self.settings_map().await["obsidian-config"]);
        if cfg.vault_dir.trim().is_empty() {
            return Err(RpcError::new(codes::FAILED, "No Obsidian vault is configured in Settings."));
        }
        let dir = self.ctx.user_dir.clone();
        let nid = id.clone();
        let outcome = blocking(move || crate::obsidian::write_notetaker_note(&dir, &nid, &cfg, false)).await?;
        match outcome {
            crate::obsidian::Outcome::Gone => Err(RpcError::failed(format!("No Notetaker session with id {id}"))),
            crate::obsidian::Outcome::Done { status, path } => {
                self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));
                let path_val = if path.is_empty() { Value::Null } else { json!(path) };
                Ok(json!({ "path": path_val, "status": status.name() }))
            }
        }
    }

    async fn delete_notetaker(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        let id = str_param(&params, "id")?;
        if self.is_notetaker_recording(&id) || self.notetaker.is_closing(&id) || self.notetaker.is_processing(&id) {
            return Err(RpcError::new(codes::RECORDING_ACTIVE, "This Mind Flow session is active. Stop or wait for it first."));
        }
        let dir = self.ctx.user_dir.clone();
        let root = audio_root(&dir);
        let nid = id.clone();
        blocking(move || {
            recordings::delete_in(&root, &nid)?;
            db::nt_delete(&mut db::open(&dir)?, &nid)
        })
        .await?;
        self.emit("notetaker.changed", json!({ "id": id, "change": "deleted" }));
        Ok(Value::Null)
    }

    fn is_notetaker_recording(&self, id: &str) -> bool {
        recorder::owner() == Some(recorder::Owner::Notetaker)
            && recorder::status(false).meeting_id.as_deref() == Some(id)
    }

    async fn patch_notetaker(&self, id: &str, patch: Map<String, Value>) {
        let dir = self.ctx.user_dir.clone();
        let nid = id.to_string();
        let _ = tokio::task::spawn_blocking(move || db::nt_patch(&mut db::open(&dir)?, &nid, patch)).await;
    }

    async fn run_pipeline(self: &Arc<Self>, id: String, skip_asr: bool, fallback: bool, _guard: ProcessingGuard) {
        let settings = self.settings_map().await;

        if !skip_asr {
            let opts = Options {
                model: transcription::text(&settings["transcription.model"]),
                language: transcription::text(&settings["transcription.language"]),
            };
            let cancel = AtomicBool::new(false);
            let root = audio_root(&self.ctx.user_dir);
            match self.transcribe_audio_root(&root, &id, &opts, &cancel, |_, _| {}).await {
                Ok((raw_segments, model_label)) => {
                    let seg_values: Vec<Value> = raw_segments
                        .into_iter()
                        .map(|s| {
                            json!({
                                "id": format!("{id}-seg-{}", s.sequence),
                                "sessionId": id,
                                "sequence": s.sequence,
                                "startMs": s.start_ms,
                                "endMs": s.end_ms,
                                "text": s.text,
                            })
                        })
                        .collect();
                    let count = seg_values.len();
                    let mut patch = Map::new();
                    patch.insert("segmentCount".into(), json!(count));
                    patch.insert("asrModel".into(), json!(model_label));
                    patch.insert("phase".into(), json!(NotetakerPhase::Preparing));
                    patch.insert("error".into(), Value::Null);
                    let dir = self.ctx.user_dir.clone();
                    let nid = id.clone();
                    let committed = tokio::task::spawn_blocking(move || {
                        db::nt_commit_segments(&mut db::open(&dir)?, &nid, &seg_values, &patch)
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false);
                    if !committed {
                        return;
                    }
                    self.emit("notetaker.state", json!({ "id": id, "phase": "preparing" }));
                    self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));
                }
                Err(e) => {
                    let reason: String = e.chars().take(500).collect();
                    let mut patch = Map::new();
                    patch.insert("phase".into(), json!(NotetakerPhase::Failed));
                    patch.insert("error".into(), json!(reason));
                    self.patch_notetaker(&id, patch).await;
                    self.emit("notetaker.state", json!({ "id": id, "phase": "failed", "error": reason }));
                    self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));
                    return;
                }
            }
        }

        let dir = self.ctx.user_dir.clone();
        let nid = id.clone();
        let loaded = tokio::task::spawn_blocking(move || -> Result<Option<(NotetakerNote, Vec<NotetakerSegment>)>, String> {
            let conn = db::open(&dir)?;
            let v = db::nt_get(&conn, &nid)?;
            if v.is_null() {
                return Ok(None);
            }
            let note = parse_note(v)?;
            let segments = parse_segments(db::nt_get_segments(&conn, &nid)?)?;
            Ok(Some((note, segments)))
        })
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();

        let Some((note, segments)) = loaded else {
            return;
        };

        let transcript = if segments.is_empty() {
            ComprehensiveTranscript {
                markdown: String::new(),
                mode: "fallback".into(),
                model: None,
                fallback_reason: Some("No speech detected in recording".into()),
                created_at: now_ms(),
            }
        } else {
            self.build_comprehensive_transcript(&note.title, &segments, &settings, fallback).await
        };

        let mut patch = Map::new();
        patch.insert("transcript".into(), serde_json::to_value(&transcript).unwrap_or(Value::Null));
        patch.insert("phase".into(), json!(NotetakerPhase::Ready));
        patch.insert("error".into(), Value::Null);
        self.patch_notetaker(&id, patch).await;
        self.emit("notetaker.state", json!({ "id": id, "phase": "ready" }));
        self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));

        let fresh_settings = self.settings_map().await;
        let obs_cfg = crate::obsidian::config(&fresh_settings["obsidian-config"]);
        if obs_cfg.notetaker_auto_export && !obs_cfg.vault_dir.is_empty() {
            let dir = self.ctx.user_dir.clone();
            let nid = id.clone();
            if let Ok(Ok(crate::obsidian::Outcome::Done { status, .. })) = tokio::task::spawn_blocking(move || {
                crate::obsidian::write_notetaker_note(&dir, &nid, &obs_cfg, true)
            })
            .await
            {
                if matches!(status, crate::obsidian::Status::Written | crate::obsidian::Status::SideCopy) {
                    self.emit("notetaker.changed", json!({ "id": id, "change": "updated" }));
                }
            }
        }
    }

    async fn build_comprehensive_transcript(
        &self,
        title: &str,
        segments: &[NotetakerSegment],
        settings: &Value,
        force_fallback: bool,
    ) -> ComprehensiveTranscript {
        let fallback_with = |reason: String| ComprehensiveTranscript {
            markdown: format_clean_paragraphs(segments),
            mode: "fallback".into(),
            model: None,
            fallback_reason: Some(reason),
            created_at: now_ms(),
        };

        if force_fallback {
            return fallback_with("Plain paragraph formatting requested".into());
        }

        let config = LlmConfig::from_setting(&settings["llm-config"]);
        if let Some(problem) = config.problem() {
            return fallback_with(format!("AI assistant not configured: {problem}"));
        }

        let raw = raw_transcript_text(segments);
        if raw.chars().count() > MAX_LLM_CHARS {
            return fallback_with("Transcript exceeds AI length limit".into());
        }

        if let Some(where_) = config.destination() {
            if let Err(e) = self
                .note_first(
                    &where_,
                    &format!("Prepared Mind Flow \"{title}\""),
                    &format!("Full transcript ({} segments)", segments.len()),
                )
                .await
            {
                return fallback_with(e.message);
            }
        }

        let intro = format!("Title: {title}\n\nProduce a comprehensive Markdown transcript of this Mind Flow recording.");
        let label = format!("Mind Flow: {title}");
        let cfg = config.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            summary::complete_blocking(&cfg, MIND_FLOW_SYSTEM, &intro, &raw, &label)
        })
        .await;

        match outcome {
            Ok(Ok(md)) if !md.trim().is_empty() => ComprehensiveTranscript {
                markdown: md.trim().to_string(),
                mode: "llm".into(),
                model: Some(config.model.trim().to_string()),
                fallback_reason: None,
                created_at: now_ms(),
            },
            Ok(Ok(_)) => fallback_with("AI returned an empty reply".into()),
            Ok(Err(e)) => fallback_with(e.chars().take(300).collect()),
            Err(e) => fallback_with(format!("Background task failed: {e}")),
        }
    }
}

/// Startup repair for Notetaker sessions interrupted by a core crash or restart.
pub fn recover_interrupted(user_dir: &Path) -> Result<usize, String> {
    let mut conn = db::open(user_dir)?;
    let root = audio_root(user_dir);
    let mut n = 0;
    for v in db::nt_list(&conn)? {
        let Ok(note) = parse_note(v) else { continue };
        match note.phase {
            NotetakerPhase::Recording
            | NotetakerPhase::Paused
            | NotetakerPhase::Stopping
            | NotetakerPhase::Transcribing => {
                let mut patch = Map::new();
                let duration = if note.duration_ms == 0 {
                    let chunks: usize = recordings::list_in(&root, &note.id)
                        .map(|t| t.iter().map(|t| t.chunks.len()).max().unwrap_or(0))
                        .unwrap_or(0);
                    chunks as u64 * CHUNK_MS
                } else {
                    note.duration_ms
                };
                patch.insert("durationMs".into(), json!(duration));
                if note.ended_at.is_none() {
                    patch.insert("endedAt".into(), json!(note.started_at + duration));
                }
                patch.insert("phase".into(), json!(NotetakerPhase::Failed));
                patch.insert("error".into(), json!(INTERRUPTED_REASON));
                db::nt_patch(&mut conn, &note.id, patch)?;
                n += 1;
            }
            NotetakerPhase::Preparing => {
                let segments = parse_segments(db::nt_get_segments(&conn, &note.id)?)?;
                let mut patch = Map::new();
                if !segments.is_empty() {
                    let transcript = ComprehensiveTranscript {
                        markdown: format_clean_paragraphs(&segments),
                        mode: "fallback".into(),
                        model: None,
                        fallback_reason: Some("Recovered after core restart".into()),
                        created_at: now_ms(),
                    };
                    patch.insert("transcript".into(), serde_json::to_value(transcript).unwrap_or(Value::Null));
                    patch.insert("phase".into(), json!(NotetakerPhase::Ready));
                    patch.insert("error".into(), Value::Null);
                } else {
                    patch.insert("phase".into(), json!(NotetakerPhase::Failed));
                    patch.insert("error".into(), json!(INTERRUPTED_REASON));
                }
                db::nt_patch(&mut conn, &note.id, patch)?;
                n += 1;
            }
            NotetakerPhase::Ready | NotetakerPhase::Failed => {}
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{all_hosts, CoreConfig};

    fn test_core(root: &Path) -> Arc<Core> {
        Core::open(CoreConfig {
            data_dir: root.join("data"),
            models_dir: Some(root.join("models")),
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.join("folders")),
            calendar_allowed_hosts: all_hosts(),
        })
        .unwrap()
    }

    fn seg(seq: usize, start_ms: i64, end_ms: i64, text: &str) -> NotetakerSegment {
        NotetakerSegment {
            id: format!("nt1-seg-{seq}"),
            session_id: "nt1".into(),
            sequence: seq,
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    fn sample_note(id: &str, phase: NotetakerPhase, created_at: u64) -> NotetakerNote {
        NotetakerNote {
            id: id.into(),
            title: format!("Mind Flow {id}"),
            mode: "speaker".into(),
            phase,
            created_at,
            started_at: created_at,
            ended_at: Some(created_at + 10_000),
            duration_ms: 10_000,
            error: None,
            transcript: None,
            segment_count: 0,
            asr_model: None,
            obsidian: None,
        }
    }

    #[test]
    fn phase_serializes_snake_case() {
        for (phase, expected) in [
            (NotetakerPhase::Recording, "\"recording\""),
            (NotetakerPhase::Paused, "\"paused\""),
            (NotetakerPhase::Stopping, "\"stopping\""),
            (NotetakerPhase::Transcribing, "\"transcribing\""),
            (NotetakerPhase::Preparing, "\"preparing\""),
            (NotetakerPhase::Ready, "\"ready\""),
            (NotetakerPhase::Failed, "\"failed\""),
        ] {
            assert_eq!(serde_json::to_string(&phase).unwrap(), expected);
            assert_eq!(serde_json::from_str::<NotetakerPhase>(expected).unwrap(), phase);
        }
    }

    #[test]
    fn format_clean_paragraphs_splits_on_pause_gaps_and_length() {
        let segs = vec![
            seg(0, 0, 1000, "First thought here."),
            seg(1, 1200, 2000, "Continuing the same thought."),
            // 3.5 s pause gap -> new paragraph
            seg(2, 5500, 7000, "A brand new topic after a pause."),
            seg(3, 7100, 7500, "   "),
        ];
        assert_eq!(
            format_clean_paragraphs(&segs),
            "First thought here. Continuing the same thought.\n\nA brand new topic after a pause."
        );

        let long_sentence = format!("{}.", "word ".repeat(110).trim());
        let long_segs = vec![
            seg(0, 0, 1000, &long_sentence),
            seg(1, 1100, 2000, "Next paragraph starts here."),
        ];
        let out = format_clean_paragraphs(&long_segs);
        assert!(out.contains("\n\nNext paragraph starts here."), "expected length split: {out}");
    }

    #[tokio::test]
    async fn notetaker_is_isolated_from_meetings_and_generic_db() {
        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());
        let note = sample_note("nt-iso", NotetakerPhase::Ready, 100);
        let mut conn = db::open(core.data_dir()).unwrap();
        db::nt_put(&mut conn, &note.id, &serde_json::to_value(&note).unwrap()).unwrap();
        let seg_val = serde_json::to_value(seg(0, 0, 1000, "secret mind flow thought")).unwrap();
        db::nt_commit_segments(&mut conn, &note.id, &[seg_val], &Map::new()).unwrap();

        let (meetings, _) = core.call("meetings.list", json!({}), None).await.unwrap();
        assert_eq!(meetings, json!([]));
        let (hits, _) = core.call("meetings.search", json!({ "query": "secret" }), None).await.unwrap();
        assert_eq!(hits, json!([]));
        // Generic db.* refuses notetaker tables.
        assert!(core.call("db.getAll", json!({ "store": "notetaker_sessions" }), None).await.is_err());
        assert!(core.call("db.getAll", json!({ "store": "notetaker_segments" }), None).await.is_err());

        // Notetaker API sees it.
        let (nt_list, _) = core.call("notetaker.list", json!({ "query": "secret" }), None).await.unwrap();
        assert_eq!(nt_list.as_array().unwrap().len(), 1);
        assert_eq!(nt_list[0]["id"], "nt-iso");
    }

    #[test]
    fn crash_recovery_repairs_stuck_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db::open(dir.path()).unwrap();

        // Stuck in recording with 3 chunks (durationMs == 0)
        let mut rec = sample_note("nt-rec", NotetakerPhase::Recording, 1000);
        rec.ended_at = None;
        rec.duration_ms = 0;
        db::nt_put(&mut conn, &rec.id, &serde_json::to_value(&rec).unwrap()).unwrap();
        let chunks = audio_root(dir.path()).join(&rec.id);
        std::fs::create_dir_all(&chunks).unwrap();
        for name in ["000000.ogg", "000001.ogg", "000002.ogg"] {
            std::fs::write(chunks.join(name), b"OggS").unwrap();
        }

        // Stuck in preparing with existing segments
        let prep = sample_note("nt-prep", NotetakerPhase::Preparing, 2000);
        db::nt_put(&mut conn, &prep.id, &serde_json::to_value(&prep).unwrap()).unwrap();
        let s0 = serde_json::to_value(NotetakerSegment {
            id: "nt-prep-seg-0".into(),
            session_id: "nt-prep".into(),
            sequence: 0,
            start_ms: 0,
            end_ms: 1000,
            text: "Recovered thought.".into(),
        })
        .unwrap();
        db::nt_commit_segments(&mut conn, &prep.id, &[s0], &Map::new()).unwrap();

        // Already ready: untouched
        let ready = sample_note("nt-ready", NotetakerPhase::Ready, 3000);
        db::nt_put(&mut conn, &ready.id, &serde_json::to_value(&ready).unwrap()).unwrap();

        assert_eq!(recover_interrupted(dir.path()).unwrap(), 2);

        let rec_after: NotetakerNote = serde_json::from_value(db::nt_get(&conn, "nt-rec").unwrap()).unwrap();
        assert_eq!(rec_after.phase, NotetakerPhase::Failed);
        assert_eq!(rec_after.duration_ms, 15_000);
        assert_eq!(rec_after.ended_at, Some(16_000));
        assert_eq!(rec_after.error.as_deref(), Some(INTERRUPTED_REASON));
        assert!(chunks.join("000000.ogg").exists(), "audio must stay intact for retry");

        let prep_after: NotetakerNote = serde_json::from_value(db::nt_get(&conn, "nt-prep").unwrap()).unwrap();
        assert_eq!(prep_after.phase, NotetakerPhase::Ready);
        let tr = prep_after.transcript.unwrap();
        assert_eq!(tr.mode, "fallback");
        assert_eq!(tr.markdown, "Recovered thought.");

        assert_eq!(recover_interrupted(dir.path()).unwrap(), 0, "idempotent");
    }

    #[tokio::test]
    async fn prepare_fallback_formats_segments_and_crud_works() {
        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());
        let note = sample_note("nt-prep-1", NotetakerPhase::Failed, 500);
        {
            let mut conn = db::open(core.data_dir()).unwrap();
            db::nt_put(&mut conn, &note.id, &serde_json::to_value(&note).unwrap()).unwrap();
            let segs = vec![
                json!({ "id": "nt-prep-1-seg-0", "sessionId": "nt-prep-1", "sequence": 0, "startMs": 0, "endMs": 1000, "text": "Idea one." }),
                json!({ "id": "nt-prep-1-seg-1", "sessionId": "nt-prep-1", "sequence": 1, "startMs": 5000, "endMs": 6000, "text": "Idea two." }),
            ];
            let mut patch = Map::new();
            patch.insert("segmentCount".into(), json!(2));
            db::nt_commit_segments(&mut conn, &note.id, &segs, &patch).unwrap();
        }

        let (res, _) = core.call("notetaker.prepare", json!({ "id": "nt-prep-1", "fallback": true }), None).await.unwrap();
        assert_eq!(res["phase"], "preparing");

        for _ in 0..100 {
            let (got, _) = core.call("notetaker.get", json!({ "id": "nt-prep-1" }), None).await.unwrap();
            if got["note"]["phase"] == "ready" {
                assert_eq!(got["note"]["transcript"]["mode"], "fallback");
                assert_eq!(got["note"]["transcript"]["markdown"], "Idea one.\n\nIdea two.");
                assert_eq!(got["segments"].as_array().unwrap().len(), 2);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (got, _) = core.call("notetaker.get", json!({ "id": "nt-prep-1" }), None).await.unwrap();
        assert_eq!(got["note"]["phase"], "ready");

        core.call("notetaker.rename", json!({ "id": "nt-prep-1", "title": "Renamed Flow" }), None).await.unwrap();
        let (got, _) = core.call("notetaker.get", json!({ "id": "nt-prep-1" }), None).await.unwrap();
        assert_eq!(got["note"]["title"], "Renamed Flow");

        core.call("notetaker.delete", json!({ "id": "nt-prep-1" }), None).await.unwrap();
        let (list, _) = core.call("notetaker.list", json!({}), None).await.unwrap();
        assert_eq!(list, json!([]));
    }

    fn seed_note_with_segments(core: &Core, id: &str, title: &str, started_at: u64, segs: &[(usize, i64, i64, &str)]) {
        let mut note = sample_note(id, NotetakerPhase::Failed, started_at);
        note.title = title.into();
        let mut conn = db::open(core.data_dir()).unwrap();
        db::nt_put(&mut conn, &note.id, &serde_json::to_value(&note).unwrap()).unwrap();
        let seg_vals: Vec<Value> = segs
            .iter()
            .map(|(seq, start, end, text)| {
                json!({
                    "id": format!("{id}-seg-{seq}"),
                    "sessionId": id,
                    "sequence": seq,
                    "startMs": start,
                    "endMs": end,
                    "text": text,
                })
            })
            .collect();
        let mut patch = Map::new();
        patch.insert("segmentCount".into(), json!(seg_vals.len()));
        db::nt_commit_segments(&mut conn, &note.id, &seg_vals, &patch).unwrap();
    }

    async fn wait_ready(core: &Arc<Core>, id: &str) -> Value {
        for _ in 0..100 {
            let (got, _) = core.call("notetaker.get", json!({ "id": id }), None).await.unwrap();
            if got["note"]["phase"] == "ready" && !core.notetaker.is_processing(id) {
                return got;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("notetaker session {id} did not finish processing");
    }

    #[tokio::test]
    async fn obsidian_auto_export_is_off_by_default_and_when_unconfigured() {
        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());
        let vault = root.path().join("vault");
        std::fs::create_dir_all(vault.join(".obsidian")).unwrap();

        // 1) No vault configured at all.
        seed_note_with_segments(&core, "nt-no-vault", "No Vault Flow", 1_766_757_900_000, &[(0, 0, 1000, "Quiet thought.")]);
        core.call("notetaker.prepare", json!({ "id": "nt-no-vault", "fallback": true }), None).await.unwrap();
        let got = wait_ready(&core, "nt-no-vault").await;
        assert!(got["note"].get("obsidian").is_none());
        assert!(!vault.join("Notetaker").exists());

        // Manual export fails cleanly when no vault is configured.
        let err = core.call("notetaker.exportObsidian", json!({ "id": "nt-no-vault" }), None).await.unwrap_err();
        assert_eq!(err.code, codes::FAILED);

        // 2) Vault configured, meetings enabled, but notetakerAutoExport is false (default).
        core.call(
            "settings.set",
            json!({
                "key": "obsidian-config",
                "value": { "enabled": true, "vaultDir": vault, "subfolder": "Meetings", "notetakerAutoExport": false }
            }),
            None,
        )
        .await
        .unwrap();
        seed_note_with_segments(&core, "nt-auto-off", "Auto Off Flow", 1_766_757_900_000, &[(0, 0, 1000, "Should not auto write.")]);
        core.call("notetaker.prepare", json!({ "id": "nt-auto-off", "fallback": true }), None).await.unwrap();
        let got = wait_ready(&core, "nt-auto-off").await;
        assert!(got["note"].get("obsidian").is_none());
        assert!(!vault.join("Notetaker").exists());
    }

    #[tokio::test]
    async fn obsidian_auto_export_writes_when_opted_in() {
        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());
        let vault = root.path().join("vault");
        std::fs::create_dir_all(vault.join(".obsidian")).unwrap();

        core.call(
            "settings.set",
            json!({
                "key": "obsidian-config",
                "value": {
                    "enabled": false,
                    "vaultDir": vault,
                    "notetakerAutoExport": true,
                    "notetakerSubfolder": "MindFlowNotes"
                }
            }),
            None,
        )
        .await
        .unwrap();

        seed_note_with_segments(
            &core,
            "nt-auto-on",
            "Morning Walk",
            1_766_757_900_000,
            &[
                (0, 0, 1000, "First idea."),
                (1, 5_000, 6_000, "Second idea."),
            ],
        );
        core.call("notetaker.prepare", json!({ "id": "nt-auto-on", "fallback": true }), None).await.unwrap();
        let got = wait_ready(&core, "nt-auto-on").await;
        let obs = got["note"]["obsidian"].clone();
        let path_str = obs["path"].as_str().expect("obsidian.path should be set");
        let path = PathBuf::from(path_str);
        assert!(path.is_file());
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "MindFlowNotes");
        assert!(path.file_name().unwrap().to_string_lossy().ends_with(" Morning Walk.md"));
        assert!(obs["sha256"].as_str().is_some_and(|s| s.len() == 64));
        assert!(obs["updatedAt"].as_u64().unwrap_or(0) > 0);

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("---\ndate: \""));
        assert!(content.contains("title: \"Morning Walk\"\n"));
        assert!(content.contains("type: \"notetaker\"\n"));
        assert!(content.contains("source: \"Local Transcribe\"\n---\n\n"));
        assert!(content.contains("First idea.\n\nSecond idea.\n"));
        assert!(content.contains("\n> [!note]- Raw transcript\n> [00:00] First idea.\n> [00:05] Second idea.\n"));
    }

    #[tokio::test]
    async fn manual_export_works_when_auto_off_and_protects_hand_edits() {
        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());
        let vault = root.path().join("vault");
        std::fs::create_dir_all(vault.join(".obsidian")).unwrap();

        core.call(
            "settings.set",
            json!({
                "key": "obsidian-config",
                "value": {
                    "enabled": false,
                    "vaultDir": vault,
                    "notetakerAutoExport": false,
                    "notetakerSubfolder": "Notetaker"
                }
            }),
            None,
        )
        .await
        .unwrap();

        seed_note_with_segments(
            &core,
            "nt-manual",
            "Manual Flow",
            1_766_757_900_000,
            &[(0, 0, 1000, "Original thought.")],
        );
        core.call("notetaker.prepare", json!({ "id": "nt-manual", "fallback": true }), None).await.unwrap();
        let _ = wait_ready(&core, "nt-manual").await;
        assert!(!vault.join("Notetaker").exists());

        // Manual export succeeds even with notetakerAutoExport: false.
        let (res, _) = core.call("notetaker.exportObsidian", json!({ "id": "nt-manual" }), None).await.unwrap();
        assert_eq!(res["status"], "written");
        let file = PathBuf::from(res["path"].as_str().unwrap());
        assert!(file.is_file());

        // Re-exporting unchanged content returns unchanged.
        let (res2, _) = core.call("notetaker.exportObsidian", json!({ "id": "nt-manual" }), None).await.unwrap();
        assert_eq!(res2["status"], "unchanged");

        // User edits the file in Obsidian -> next export writes `(app copy).md` and preserves the user's edit.
        std::fs::write(&file, "My handwritten notes in Obsidian").unwrap();
        core.call("notetaker.rename", json!({ "id": "nt-manual", "title": "Manual Flow Updated" }), None).await.unwrap();
        let (res3, _) = core.call("notetaker.exportObsidian", json!({ "id": "nt-manual" }), None).await.unwrap();
        assert_eq!(res3["status"], "side-copy");
        let copy = PathBuf::from(res3["path"].as_str().unwrap());
        assert!(copy.file_name().unwrap().to_string_lossy().ends_with(" (app copy).md"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "My handwritten notes in Obsidian");
        assert!(std::fs::read_to_string(&copy).unwrap().contains("title: \"Manual Flow Updated\""));
    }
}
