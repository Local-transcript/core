//! `transcription.*`: transcribe a stored meeting end to end in the core —
//! decode → 80 Hz high-pass → preprocess → windows or speech chunks → the
//! CLI → one atomic commit. Ported from the desktop app's
//! `TranscriptionService` + `NativeASREngine` (local-transcript@af59ac3):
//! runs are serialized (`queued` stage), a cancel restores the previous
//! status, a failure keeps its reason on `transcriptionError`, and the
//! recording is never touched.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ltc_protocol::RpcError;
use serde_json::{json, Map, Value};

use crate::core::Core;
use crate::pipeline::{self, ChunkPlan, SAMPLE_RATE};
use crate::{asr, db, recordings};

/// Shown for a run the core did not survive.
pub const INTERRUPTED_REASON: &str = "Transcription was interrupted (the core stopped). Retry to run it again.";
const CANCELLED: &str = "Transcription cancelled";

#[derive(Default)]
pub struct Transcriptions {
    running: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// One run at a time: the CLI has one slot, and two large models would
    /// starve a laptop anyway.
    queue: tokio::sync::Mutex<()>,
}

impl Transcriptions {
    pub fn any_running(&self) -> bool {
        !crate::util::lock(&self.running).is_empty()
    }
}

pub(crate) struct Options {
    pub(crate) model: Option<String>,
    pub(crate) language: Option<String>,
}

pub(crate) struct RawSegment {
    pub(crate) sequence: usize,
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
    pub(crate) text: String,
    pub(crate) speaker: Option<&'static str>,
}

pub(crate) fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// `'microphone'` → Me, `'device'` → Others (legacy two-track recordings).
fn track_speaker(track: &str) -> Option<&'static str> {
    match track {
        "microphone" => Some("Me"),
        "device" => Some("Others"),
        _ => None,
    }
}

impl Core {
    pub(crate) async fn transcription(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = params["meetingId"].as_str().unwrap_or_default().to_string();
        match method {
            "transcription.start" => {
                let settings = self.settings_map().await;
                let opts = Options {
                    model: text(&params["model"]).or_else(|| text(&settings["transcription.model"])),
                    language: text(&params["language"]).or_else(|| text(&settings["transcription.language"])),
                };
                let wait = params.get("wait").and_then(Value::as_bool).unwrap_or(false);
                self.start_transcription(id, opts, wait).await
            }
            "transcription.cancel" => {
                let flag = crate::util::lock(&self.transcriptions.running).get(&id).cloned();
                if let Some(flag) = flag {
                    flag.store(true, Ordering::SeqCst);
                    asr::cancel(&self.engine, &self.ctx.user_id);
                }
                Ok(Value::Null)
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }

    pub(crate) async fn settings_map(&self) -> Value {
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        tokio::task::spawn_blocking(move || Value::Object(crate::settings::load(&dir, &key))).await.unwrap_or(Value::Null)
    }

    async fn start_transcription(self: &Arc<Self>, id: String, opts: Options, wait: bool) -> Result<Value, RpcError> {
        let dir = self.ctx.user_dir.clone();
        let mid = id.clone();
        let meeting = tokio::task::spawn_blocking(move || db::get(&db::open(&dir)?, "meetings", &mid))
            .await
            .map_err(|e| RpcError::failed(e.to_string()))?
            .map_err(RpcError::failed)?;
        if meeting.is_null() {
            return Err(RpcError::failed(format!("No meeting with id {id}")));
        }
        if meeting.get("endedAt").is_none_or(Value::is_null) {
            return Err(RpcError::failed("The recording is not finished yet."));
        }
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut running = crate::util::lock(&self.transcriptions.running);
            if running.contains_key(&id) {
                return Ok(json!({ "meetingId": id, "alreadyRunning": true }));
            }
            running.insert(id.clone(), flag.clone());
        }
        self.patch_meeting(&id, json!({ "transcriptionStatus": "processing" })).await;
        self.emit("meeting.changed", json!({ "id": id, "change": "updated" }));

        let core = self.clone();
        let mid = id.clone();
        let run = async move {
            let out = core.run_transcription(&mid, &opts, &flag).await;
            crate::util::lock(&core.transcriptions.running).remove(&mid);
            match &out {
                Ok(count) => {
                    core.progress(&mid, "done", 1.0, json!({ "segments": count }));
                    core.mirror_later(mid.clone(), "if-missing");
                    core.obsidian_later(&mid, crate::obsidian::Trigger::Finished);
                }
                Err(e) if e == CANCELLED => {
                    let dir = core.ctx.user_dir.clone();
                    let id2 = mid.clone();
                    let has = tokio::task::spawn_blocking(move || db::get_by_index(&db::open(&dir)?, "segments", "meetingId", &id2).map(|s| !s.is_empty()))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or(false);
                    core.patch_meeting(&mid, json!({ "transcriptionStatus": if has { "completed" } else { "not_started" } })).await;
                    core.progress(&mid, "cancelled", 0.0, json!({}));
                }
                Err(e) => {
                    let reason: String = e.chars().take(500).collect();
                    core.patch_meeting(&mid, json!({ "transcriptionStatus": "failed", "transcriptionError": reason })).await;
                    core.progress(&mid, "failed", 0.0, json!({ "error": reason }));
                }
            }
            core.emit("meeting.changed", json!({ "id": mid, "change": if out.is_ok() { "transcript" } else { "updated" } }));
            out
        };
        if wait {
            let count = run.await.map_err(RpcError::failed)?;
            Ok(json!({ "meetingId": id, "segments": count }))
        } else {
            tokio::spawn(run);
            Ok(json!({ "meetingId": id, "started": true }))
        }
    }

    fn progress(&self, id: &str, stage: &str, ratio: f64, extra: Value) {
        let mut event = json!({ "job": "transcription", "meetingId": id, "stage": stage, "percent": (ratio * 100.0).round() });
        if let (Some(e), Value::Object(x)) = (event.as_object_mut(), extra) {
            e.extend(x);
        }
        self.emit("job.progress", event);
    }

    async fn patch_meeting(&self, id: &str, patch: Value) {
        let (dir, id) = (self.ctx.user_dir.clone(), id.to_string());
        let Value::Object(patch) = patch else { return };
        // A no-op when the meeting was deleted meanwhile: no zombie records.
        let _ = tokio::task::spawn_blocking(move || db::patch(&mut db::open(&dir)?, "meetings", &id, patch)).await;
    }

    /// Table-agnostic ASR over `<store_root>/<id>/`: queues on `self.transcriptions.queue`,
    /// decodes, preprocesses, chunks, and transcribes without touching `meetings` or `segments`.
    pub(crate) async fn transcribe_audio_root(
        self: &Arc<Self>,
        store_root: &std::path::Path,
        id: &str,
        opts: &Options,
        cancel: &AtomicBool,
        progress: impl Fn(&str, f64),
    ) -> Result<(Vec<RawSegment>, String), String> {
        let check = || if cancel.load(Ordering::SeqCst) { Err(CANCELLED.to_string()) } else { Ok(()) };
        progress("queued", 0.0);
        let _turn = self.transcriptions.queue.lock().await;
        check()?;

        progress("loading-model", 0.0);
        let engine = self.engine.clone();
        let status = tokio::task::spawn_blocking(move || asr::status(&engine)).await.map_err(|e| e.to_string())?;
        if !status.available {
            return Err(status.install_hint.unwrap_or_else(|| "No transcription engine found. Install whisper.cpp (whisper-cli).".into()));
        }
        let speech = pipeline::speech_mode(&status.backend);
        let model_label = opts.model.clone().or(status.recommended_model.clone()).unwrap_or_else(|| "default".into());
        progress("loading-model", 0.15);

        let root_buf = store_root.to_path_buf();
        let mid = id.to_string();
        let tracks = tokio::task::spawn_blocking(move || recordings::list_in(&root_buf, &mid)).await.map_err(|e| e.to_string())??;
        let tracks: Vec<_> = tracks.into_iter().filter(|t| !t.chunks.is_empty()).collect();
        if tracks.is_empty() {
            return Err("Recording audio not found".into());
        }
        let span = 0.8 / tracks.len() as f64;
        let mut collected: Vec<(f64, f64, String, Option<&'static str>)> = Vec::new();
        for (ti, track) in tracks.iter().enumerate() {
            check()?;
            let base = 0.15 + ti as f64 * span;
            progress("decoding-audio", base);
            let (root_buf, mid, name) = (store_root.to_path_buf(), id.to_string(), track.track.clone());
            let audio = tokio::task::spawn_blocking(move || decode_track_in(&root_buf, &mid, &name)).await.map_err(|e| e.to_string())??;
            check()?;

            let pre = tokio::task::spawn_blocking(move || pipeline::preprocess(&audio)).await.map_err(|e| e.to_string())?;
            if pre.empty {
                continue;
            }
            let samples = Arc::new(pre.audio);
            let chunks = if speech {
                pipeline::plan_speech_chunks(&samples, SAMPLE_RATE, &ChunkPlan::default())
            } else {
                pipeline::plan_windows(samples.len(), pipeline::WINDOW_SECONDS * SAMPLE_RATE as usize)
            };
            let payloads: Vec<Vec<f32>> = chunks
                .iter()
                .map(|c| if speech { pipeline::assemble_chunk(&samples, c, SAMPLE_RATE, 300.0) } else { samples[c.start..c.end].to_vec() })
                .collect();
            // Progress by audio actually sent: skipped silence costs nothing.
            let total: usize = payloads.iter().map(Vec::len).sum();
            let mut done = 0usize;
            progress("transcribing", base + span * 0.2);
            for (chunk, payload) in chunks.iter().zip(payloads) {
                check()?;
                let sent = payload.len();
                let segments = asr::transcribe_samples(&self.engine, &self.ctx.user_id, payload, opts.model.clone(), opts.language.clone())
                    .await
                    .map_err(|e| if cancel.load(Ordering::SeqCst) { CANCELLED.to_string() } else { e })?;
                check()?;
                let offset_ms = chunk.start as f64 / SAMPLE_RATE as f64 * 1000.0;
                let end_ms = chunk.end as f64 / SAMPLE_RATE as f64 * 1000.0;
                let texts: Vec<_> = segments.into_iter().filter(|s| !s.text.trim().is_empty()).collect();
                let speaker = track_speaker(&track.track);
                if speech {
                    // Silence was cut from what was sent: the chunk's own span is the honest time.
                    let text = texts.iter().map(|s| s.text.trim()).collect::<Vec<_>>().join(" ");
                    if !text.is_empty() {
                        collected.push((offset_ms, end_ms, text, speaker));
                    }
                } else {
                    for s in texts {
                        collected.push((s.start_ms + offset_ms, (s.end_ms + offset_ms).min(end_ms), s.text.trim().to_string(), speaker));
                    }
                }
                done += sent;
                let r = if total > 0 { done as f64 / total as f64 } else { 1.0 };
                progress("transcribing", base + span * 0.2 + r * span * 0.8);
            }
        }

        check()?;
        progress("saving", 0.95);
        collected.sort_by(|a, b| a.0.total_cmp(&b.0));
        let segments = collected
            .into_iter()
            .enumerate()
            .map(|(i, (start, end, text, speaker))| RawSegment {
                sequence: i,
                start_ms: start.round() as i64,
                end_ms: end.round() as i64,
                text,
                speaker,
            })
            .collect();
        Ok((segments, model_label))
    }

    /// The whole run; returns the number of segments committed.
    async fn run_transcription(self: &Arc<Self>, id: &str, opts: &Options, cancel: &AtomicBool) -> Result<usize, String> {
        let store_root = recordings::root(&self.ctx.user_dir);
        let (raw, model_label) = self
            .transcribe_audio_root(&store_root, id, opts, cancel, |stage, ratio| {
                self.progress(id, stage, ratio, json!({}));
            })
            .await?;
        let segments: Vec<Value> = raw
            .into_iter()
            .map(|seg| {
                let mut s = json!({
                    "id": format!("{id}-seg-{}", seg.sequence),
                    "meetingId": id,
                    "sequence": seg.sequence,
                    "startMs": seg.start_ms,
                    "endMs": seg.end_ms,
                    "text": seg.text,
                });
                if let Some(sp) = seg.speaker {
                    s["speaker"] = json!(sp);
                }
                s
            })
            .collect();
        let count = segments.len();
        let mut patch = Map::new();
        patch.insert("transcriptSource".into(), json!({ "kind": "file", "model": model_label, "createdAt": crate::recording::now_ms() }));
        patch.insert("transcriptionError".into(), Value::Null);
        let (dir, mid) = (self.ctx.user_dir.clone(), id.to_string());
        // Atomic, and a no-op when the meeting was deleted meanwhile.
        tokio::task::spawn_blocking(move || db::commit_transcript(&mut db::open(&dir)?, &mid, &segments, &Value::Object(patch)))
            .await
            .map_err(|e| e.to_string())??;
        Ok(count)
    }
}

/// A track's audio as 16 kHz high-passed floats.
fn decode_track_in(store_root: &std::path::Path, meeting_id: &str, track: &str) -> Result<Vec<f32>, String> {
    let mut data = Vec::new();
    for p in recordings::track_paths_in(store_root, meeting_id, track)? {
        data.extend(std::fs::read(&p).map_err(|e| format!("Could not read {}: {e}", p.display()))?);
    }
    let pcm = crate::decode::decode_to_mono(&data, SAMPLE_RATE)?;
    Ok(pipeline::pcm_to_asr_input(&pcm))
}

/// Startup repair: a run the core did not survive leaves `processing`. Back to
/// `completed` when a transcript exists (commits are atomic), else `failed`.
pub fn recover_interrupted(user_dir: &std::path::Path) -> Result<usize, String> {
    let mut conn = db::open(user_dir)?;
    let mut n = 0;
    for m in db::get_all(&conn, "meetings")? {
        if m.get("transcriptionStatus").and_then(Value::as_str) != Some("processing") {
            continue;
        }
        let Some(id) = m.get("id").and_then(Value::as_str) else { continue };
        let has = !db::get_by_index(&conn, "segments", "meetingId", id)?.is_empty();
        let mut patch = Map::new();
        if has {
            patch.insert("transcriptionStatus".into(), json!("completed"));
        } else {
            patch.insert("transcriptionStatus".into(), json!("failed"));
            patch.insert("transcriptionError".into(), json!(INTERRUPTED_REASON));
        }
        db::patch(&mut conn, "meetings", id, patch)?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Record (synthetic tone) → transcribe through the API with a fake
    /// whisper-cli → the transcript is committed with its source.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recording_is_transcribed_end_to_end() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let cli = root.path().join("whisper-cli");
        std::fs::write(&cli, "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo fake; exit 0; fi\nwhile [ $# -gt 0 ]; do [ \"$1\" = -of ] && base=\"$2\"; shift; done\nprintf '{\"transcription\":[{\"offsets\":{\"from\":0,\"to\":1000},\"text\":\" hello\"}]}' > \"$base.json\"\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(data.join("models")).unwrap();
        std::fs::write(data.join("models/ggml-base.en.bin"), b"model").unwrap();
        let core = Core::open(crate::core::CoreConfig { data_dir: data.clone(), models_dir: None, whisper_cli: Some(cli), diarize_dir: None, mirror_dir: Some(std::env::temp_dir().join(format!("ltc-test-mirror-{}", std::process::id()))), calendar_allowed_hosts: crate::core::all_hosts() }).unwrap();

        db::put(&mut db::open(&data).unwrap(), "meetings", &json!({ "id": "m1", "title": "t", "createdAt": 1, "startedAt": 1, "endedAt": 2, "transcriptionStatus": "failed", "transcriptionError": "old" })).unwrap();
        // 7 s of a modulated tone at 48 kHz.
        let pcm: Vec<f32> = (0..48_000 * 7).map(|i| 0.4 * (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin()).collect();
        assert_eq!(crate::recorder::write_chunks(&recordings::root(&data).join("m1"), &pcm).unwrap(), 2);

        let mut events = core.subscribe();
        let (reply, _) = core.call("transcription.start", json!({ "meetingId": "m1", "wait": true }), None).await.unwrap();
        assert_eq!(reply["segments"], 1);
        let (got, _) = core.call("meetings.get", json!({ "id": "m1" }), None).await.unwrap();
        assert_eq!(got["meeting"]["transcriptionStatus"], "completed");
        assert_eq!(got["meeting"]["transcriptSource"]["kind"], "file");
        assert_eq!(got["segments"][0]["text"], "hello");
        assert_eq!(got["segments"][0]["id"], "m1-seg-0");
        assert!(got["meeting"].get("transcriptionError").is_none(), "a success clears the last failure");
        let mut stages = Vec::new();
        while let Ok(e) = events.try_recv() {
            if e["type"] == "job.progress" {
                stages.push(e["stage"].as_str().unwrap().to_string());
            }
        }
        for s in ["queued", "loading-model", "decoding-audio", "transcribing", "saving", "done"] {
            assert!(stages.iter().any(|x| x == s), "{s} missing from {stages:?}");
        }

        // Not finished → refused; unknown meeting → refused.
        db::put(&mut db::open(&data).unwrap(), "meetings", &json!({ "id": "m2", "createdAt": 3 })).unwrap();
        assert!(core.call("transcription.start", json!({ "meetingId": "m2" }), None).await.is_err());
        assert!(core.call("transcription.start", json!({ "meetingId": "nope" }), None).await.is_err());
    }

    #[test]
    fn interrupted_runs_are_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db::open(dir.path()).unwrap();
        db::put(&mut conn, "meetings", &json!({ "id": "a", "transcriptionStatus": "processing" })).unwrap();
        db::put(&mut conn, "meetings", &json!({ "id": "b", "transcriptionStatus": "processing" })).unwrap();
        db::put(&mut conn, "segments", &json!({ "id": "b-seg-0", "meetingId": "b", "text": "hi" })).unwrap();
        assert_eq!(recover_interrupted(dir.path()).unwrap(), 2);
        let a = db::get(&conn, "meetings", "a").unwrap();
        assert_eq!(a["transcriptionStatus"], "failed");
        assert_eq!(a["transcriptionError"], INTERRUPTED_REASON);
        assert_eq!(db::get(&conn, "meetings", "b").unwrap()["transcriptionStatus"], "completed");
    }
}
