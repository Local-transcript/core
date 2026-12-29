//! `recording.*` and `audio.*`: the core records natively (see `recorder`),
//! owns the meeting record from the first second and publishes
//! `recording.state` / `recording.levels` events, so any client (GUI, `ltc`,
//! TUI) can show a running recording or stop it.
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use ltc_protocol::RpcError;
use serde_json::{json, Map, Value};

use crate::core::Core;
use crate::{db, recorder, recordings};

/// Chunk files are 5 s each (`recorder::engine`): recovered durations.
const CHUNK_MS: u64 = 5_000;
const LEVELS_EVERY: Duration = Duration::from_millis(250);

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A random UUID v4 (meeting ids are UUIDs, like the desktop app's).
pub fn new_id() -> String {
    use chacha20poly1305::aead::rand_core::RngCore;
    let mut b = [0u8; 16];
    chacha20poly1305::aead::OsRng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// `Meeting <date time>` in local time, like the desktop app names untitled meetings.
fn default_title(ms: u64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(ms as i64).single() {
        Some(t) => format!("Meeting {}", t.format("%Y-%m-%d %H:%M")),
        None => "Meeting".into(),
    }
}

/// Meetings whose Stop is still saving them. The recorder already says idle
/// then, but the meeting has no end yet: a delete now would lose the recording.
static CLOSING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Keeps a meeting in `CLOSING` (and the core busy, so `shutdown { whenIdle }`
/// waits) until it is dropped, also on an early return.
pub(crate) struct Closing(String, Arc<Core>);

impl Closing {
    pub(crate) fn begin(core: &Arc<Core>, id: &str) -> Closing {
        crate::util::lock(&CLOSING).push(id.to_string());
        core.saving.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Closing(id.to_string(), core.clone())
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.1.saving.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        let mut all = crate::util::lock(&CLOSING);
        if let Some(i) = all.iter().position(|m| *m == self.0) {
            all.remove(i);
        }
    }
}

/// Is `id` the meeting the recorder is working on (recording, paused, in an
/// error that the user can still stop), or being saved by Stop?
pub(crate) fn recording_now(id: &str) -> bool {
    #[cfg(test)]
    if crate::util::lock(&tests::PRETEND_RECORDING).iter().any(|m| m == id) {
        return true;
    }
    crate::util::lock(&CLOSING).iter().any(|m| m == id) || recorder::status(false).meeting_id.as_deref() == Some(id)
}

/// The recorder's status; while Stop saves a meeting the recorder is idle, so
/// say `stopping` with that meeting instead (other windows keep it hidden).
/// When Notetaker owns the recorder, report idle so Meeting UIs never mistake
/// a Mind Flow capture for a Meeting.
fn status_with_closing(diagnostics: bool) -> recorder::Status {
    if recorder::owner() == Some(recorder::Owner::Notetaker) {
        return recorder::Status { state: "idle".into(), ..Default::default() };
    }
    let mut status = recorder::status(diagnostics);
    if status.meeting_id.is_none() {
        if let Some(id) = crate::util::lock(&CLOSING).first() {
            status.state = "stopping".into();
            status.meeting_id = Some(id.clone());
        }
    }
    status
}

fn reject_if_notetaker_recording() -> Result<(), RpcError> {
    if recorder::owner() == Some(recorder::Owner::Notetaker) {
        return Err(RpcError::new(
            ltc_protocol::codes::BUSY,
            "Notetaker (Mind Flow) is currently recording. Stop it first.",
        ));
    }
    Ok(())
}

/// Refuse to delete a meeting, or its audio, while it is being recorded: the
/// recording would go on into a folder that belongs to no meeting.
pub(crate) fn refuse_while_recording(id: &str) -> Result<(), RpcError> {
    if recording_now(id) {
        return Err(RpcError::new(ltc_protocol::codes::RECORDING_ACTIVE, "This meeting is still recording. Stop it first."));
    }
    Ok(())
}

fn failed(e: impl Into<String>) -> RpcError {
    RpcError::failed(e)
}

impl Core {
    pub(crate) async fn recording(self: &Arc<Self>, method: &str, params: Value, binary: Option<Vec<u8>>) -> Result<(Value, Option<Vec<u8>>), RpcError> {
        let ok = |v: Value| Ok((v, None));
        match method {
            "recording.devices" => ok(json!(off(recorder::devices).await?)),
            "recording.start" => ok(self.start_recording(params).await?),
            "recording.pause" | "recording.resume" => {
                reject_if_notetaker_recording()?;
                let paused = method == "recording.pause";
                off(move || recorder::set_paused(paused)).await?.map_err(failed)?;
                let status = recorder::status(false);
                self.emit("recording.state", json!({ "meetingId": status.meeting_id, "state": status.state }));
                ok(Value::Null)
            }
            "recording.status" => {
                let diagnostics = params.get("diagnostics").and_then(Value::as_bool).unwrap_or(false);
                ok(json!(off(move || status_with_closing(diagnostics)).await?))
            }
            "recording.retry" => ok(json!(off(recorder::retry).await?)),
            "recording.liveTake" => Ok((Value::Null, Some(recorder::live_take()))),
            "recording.stop" => ok(self.stop_recording().await?),
            "recording.monitorStart" => {
                let inputs: Vec<recorder::monitor::MonitorInput> =
                    serde_json::from_value(params["inputs"].clone()).map_err(|e| RpcError::new(ltc_protocol::codes::INVALID_PARAMS, format!("inputs: {e}")))?;
                ok(json!(off(move || recorder::monitor::start(inputs)).await?.map_err(failed)?))
            }
            "recording.monitorPoll" => ok(json!(recorder::monitor::poll())),
            "recording.monitorStop" => {
                off(recorder::monitor::stop).await?;
                ok(Value::Null)
            }
            "audio.decode" => {
                let rate = rate_param(&params)?;
                let data = binary.unwrap_or_default();
                let pcm = off(move || crate::decode::decode_to_mono(&data, rate).map(|p| p.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>()))
                    .await?
                    .map_err(failed)?;
                Ok((json!({ "sampleRate": rate }), Some(pcm)))
            }
            "audio.pcm" => {
                let rate = rate_param(&params)?;
                let id = params["meetingId"].as_str().unwrap_or_default().to_string();
                let dir = self.data_dir().to_path_buf();
                let pcm = off(move || {
                    let paths = recordings::track_paths(&dir, &id, "")?;
                    if paths.is_empty() {
                        return Err(format!("Meeting {id} has no recording."));
                    }
                    let mut data = Vec::new();
                    for p in paths {
                        data.extend(std::fs::read(&p).map_err(|e| format!("Could not read {}: {e}", p.display()))?);
                    }
                    let pcm = crate::decode::decode_to_mono(&data, rate)?;
                    Ok(pcm.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>())
                })
                .await?
                .map_err(failed)?;
                Ok((json!({ "sampleRate": rate }), Some(pcm)))
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }

    async fn start_recording(self: &Arc<Self>, params: Value) -> Result<Value, RpcError> {
        reject_if_notetaker_recording()?;
        let mode = params["mode"].as_str().unwrap_or_default().to_string();
        if !matches!(mode.as_str(), "speaker" | "device" | "dual") {
            return Err(RpcError::new(ltc_protocol::codes::INVALID_PARAMS, format!("Unknown recording mode: {mode} (speaker | device | dual)")));
        }
        let text = |k: &str| params.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let now = now_ms();
        // A client that keeps its own meeting record (the desktop UI's store)
        // passes its id; otherwise the core names a new meeting.
        let given = text("meetingId");
        if let Some(g) = &given {
            if !recordings::valid_segment(g) {
                return Err(RpcError::new(ltc_protocol::codes::INVALID_PARAMS, format!("Invalid meeting id: {g}")));
            }
        }
        let id = given.clone().unwrap_or_else(new_id);
        let title = text("title").unwrap_or_else(|| default_title(now));
        let live = params.get("live").and_then(Value::as_bool).unwrap_or(false);
        // The meeting folder gets the audio while it records, unless the user
        // turned the folder copy off (or the client chose a path itself).
        let mirror_path = match text("mirrorPath") {
            Some(p) => Some(std::path::PathBuf::from(p)),
            None => {
                let settings = self.settings_map().await;
                crate::mirror::enabled(&settings).then(|| {
                    crate::mirror::audio_path(&crate::mirror::root(&settings, self.mirror_dir.as_deref()), &json!({ "id": id, "title": title, "mimeType": "audio/ogg" }))
                })
            }
        };
        let request = recorder::StartRequest {
            meeting_id: id.clone(),
            mode: mode.clone(),
            microphone: text("microphone"),
            output: text("output"),
            mirror_path,
            live,
            started_at: params.get("startedAt").and_then(Value::as_u64).unwrap_or(now),
            owner: recorder::Owner::Meeting,
        };
        let root = recordings::root(self.data_dir());
        let reply = off(move || recorder::start(&root, request)).await?.map_err(failed)?;

        let mut meeting = json!({
            "id": id,
            "title": title,
            "mode": mode,
            "createdAt": now,
            "startedAt": now,
            "durationMs": 0,
            "audioPath": format!("meetings/{id}"),
            "mimeType": reply.mime_type,
            "transcriptionStatus": "not_started",
        });
        if let Some(agenda) = params.get("agenda").filter(|a| a.is_object()) {
            meeting["agenda"] = agenda.clone();
        }
        let dir = self.data_dir().to_path_buf();
        let record = meeting.clone();
        // Keep a record the client already wrote; create one otherwise.
        let put = move || -> Result<(), String> {
            let mut conn = db::open(&dir)?;
            let id = record["id"].as_str().unwrap_or_default();
            if db::get(&conn, "meetings", id)?.is_null() {
                db::put(&mut conn, "meetings", &record)?;
            }
            Ok(())
        };
        if let Err(e) = off(put).await?.map_err(failed) {
            // No record, no recording: never leave audio nobody can find.
            let _ = off(recorder::stop).await;
            let dir = self.data_dir().to_path_buf();
            let mid = id.clone();
            let _ = off(move || recordings::delete(&dir, &mid)).await;
            return Err(e);
        }
        self.emit("meeting.changed", json!({ "id": id, "change": "created" }));
        if live {
            crate::util::lock(&self.live_recordings).insert(id.clone());
            let settings = self.settings_map().await;
            let setting = |k: &str| settings[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
            let model = text("liveModel").or_else(|| setting("live-transcription-model")).unwrap_or_else(|| crate::live_session::RECOMMENDED_MODEL.into());
            let language = text("language").or_else(|| setting("asr-language-desktop")).or_else(|| setting("transcription.language"));
            self.start_live(id.clone(), model, language);
        }
        self.emit("recording.state", json!({ "meetingId": id, "state": "recording" }));
        self.host_recording_started().await;
        self.watch_recording(id.clone());
        Ok(json!({ "meetingId": id, "mimeType": reply.mime_type, "inputs": reply.inputs }))
    }

    /// Publish levels while `id` records; report state changes (e.g. a device lost).
    fn watch_recording(self: &Arc<Self>, id: String) {
        let core = self.clone();
        tokio::spawn(async move {
            let mut last = String::from("recording");
            loop {
                tokio::time::sleep(LEVELS_EVERY).await;
                let status = recorder::status(false);
                if status.meeting_id.as_deref() != Some(id.as_str()) {
                    break;
                }
                // Pause/resume are announced by their calls; errors come from here.
                if status.state != last && (status.state == "error" || last == "error") {
                    core.emit(
                        "recording.state",
                        json!({ "meetingId": id, "state": status.state, "error": status.error, "errorKind": status.error_kind }),
                    );
                }
                last = status.state.clone();
                core.emit(
                    "recording.levels",
                    json!({
                        "meetingId": id, "state": status.state, "elapsedMs": status.elapsed_ms, "levels": status.levels,
                        "chunks": status.chunks, "unsavedChunks": status.unsaved_chunks,
                    }),
                );
            }
        });
    }

    async fn stop_recording(self: &Arc<Self>) -> Result<Value, RpcError> {
        reject_if_notetaker_recording()?;
        let Some(id) = recorder::status(false).meeting_id else {
            return Err(failed("No recording is running."));
        };
        self.close_recording(id, off(recorder::stop)).await
    }

    /// Stop of the recording `id`; `stop` closes the recorder, which takes a
    /// while (the sound server's last audio, a slow meeting folder).
    async fn close_recording(self: &Arc<Self>, id: String, stop: impl Future<Output = Result<Result<recorder::StopReply, String>, RpcError>>) -> Result<Value, RpcError> {
        // Guarded from here until the end is written (also when `stop` fails).
        let _closing = Closing::begin(self, &id);
        // The live text becomes the transcript once its queue drained. Say so
        // before the session hears of Stop: it may finish while the recorder is
        // still closing, and its result has to be the later write.
        let marked = self.live_pending(&id);
        if marked {
            let (dir, mid) = (self.data_dir().to_path_buf(), id.clone());
            let processing = Map::from_iter([("transcriptionStatus".to_string(), json!("processing"))]);
            // A database that fails here must not keep the recorder running;
            // the patch below reports it.
            let _ = off(move || db::patch(&mut db::open(&dir)?, "meetings", &mid, processing)).await;
        }
        // Live transcription takes the last audio before the recorder stops.
        let live_running = self.final_live_feed(&id);
        let reply = stop.await?.map_err(failed)?;
        let mut patch = Map::new();
        if marked && !live_running {
            // Turned off or failed in between: nothing will follow.
            patch.insert("transcriptionStatus".into(), json!("not_started"));
        }
        if let Some(log) = self.host_recording_stopped().await {
            patch.insert("soundServerLog".into(), json!(log));
        }
        patch.insert("endedAt".into(), json!(now_ms()));
        patch.insert("durationMs".into(), json!(reply.duration_ms));
        patch.insert("chunkCount".into(), json!(reply.chunk_count));
        patch.insert("nativeDiagnostics".into(), json!(reply.diagnostics));
        if reply.unsaved_chunks > 0 {
            patch.insert("unsavedChunks".into(), json!(reply.unsaved_chunks));
        }
        let dir = self.data_dir().to_path_buf();
        let mid = id.clone();
        off(move || db::patch(&mut db::open(&dir)?, "meetings", &mid, patch)).await?.map_err(failed)?;
        self.emit("recording.state", json!({ "meetingId": id, "state": "stopped" }));
        // The meeting folder: transcript files, meeting.json, and the audio
        // when the recorder could not append it live.
        self.mirror_later(id.clone(), "if-missing");
        self.obsidian_later(&id, crate::obsidian::Trigger::Finished);
        let live = crate::util::lock(&self.live_recordings).remove(&id);
        self.auto_transcribe_later(id.clone(), live);
        self.emit("meeting.changed", json!({ "id": id, "change": "updated" }));
        Ok(json!({
            "meetingId": id, "mimeType": reply.mime_type, "durationMs": reply.duration_ms, "chunkCount": reply.chunk_count,
            "unsavedChunks": reply.unsaved_chunks, "mirrorOk": reply.mirror_ok, "diagnostics": reply.diagnostics,
        }))
    }

    /// Stop and save a running recording (the core is shutting down).
    pub async fn finish_recording(self: &Arc<Self>) {
        match recorder::owner() {
            Some(recorder::Owner::Notetaker) => {
                let _ = self.stop_notetaker().await;
            }
            Some(recorder::Owner::Meeting) => {
                let _ = self.stop_recording().await;
            }
            None => {}
        }
        let _ = off(recorder::monitor::stop).await;
    }
}

/// Meetings a crash left recording (no `endedAt`): mark them unfinished with
/// the duration their chunks hold. Run before any recording starts.
pub fn recover_unfinished(data_dir: &std::path::Path) -> Result<Vec<String>, String> {
    let mut conn = db::open(data_dir)?;
    let mut recovered = Vec::new();
    for m in db::get_all(&conn, "meetings")? {
        if m.get("endedAt").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let Some(id) = m.get("id").and_then(Value::as_str).map(String::from) else { continue };
        let chunks: usize = recordings::list(data_dir, &id).map(|t| t.iter().map(|t| t.chunks.len()).max().unwrap_or(0)).unwrap_or(0);
        let mut patch = Map::new();
        patch.insert("unfinished".into(), json!(true));
        patch.insert("durationMs".into(), json!(chunks as u64 * CHUNK_MS));
        patch.insert("durationEstimated".into(), json!(true));
        let started = m.get("startedAt").and_then(Value::as_u64).unwrap_or(0);
        patch.insert("endedAt".into(), json!(started + chunks as u64 * CHUNK_MS));
        db::patch(&mut conn, "meetings", &id, patch)?;
        recovered.push(id);
    }
    Ok(recovered)
}

fn rate_param(params: &Value) -> Result<u32, RpcError> {
    let rate = params.get("rate").and_then(Value::as_u64).unwrap_or(16_000) as u32;
    if ![8_000, 12_000, 16_000, 24_000, 48_000].contains(&rate) {
        return Err(RpcError::new(ltc_protocol::codes::INVALID_PARAMS, format!("Unsupported sample rate: {rate}")));
    }
    Ok(rate)
}

/// Device and disk work off the async runtime.
async fn off<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(work).await.map_err(|e| failed(format!("Background task failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for the recorder's meeting: tests have no sound devices.
    /// Each test uses its own meeting id, so they do not disturb each other.
    pub(super) static PRETEND_RECORDING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    /// A core with the meeting `m1` being recorded with live text (nothing said).
    fn recording_live(root: &std::path::Path) -> Arc<Core> {
        let core = Core::open(crate::core::CoreConfig {
            data_dir: root.join("data"),
            models_dir: Some(root.join("models")),
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.join("folders")),
            calendar_allowed_hosts: crate::core::all_hosts(),
        })
        .unwrap();
        let meeting = json!({ "id": "m1", "title": "t", "createdAt": 1, "startedAt": 1, "transcriptionStatus": "not_started" });
        db::put(&mut db::open(&root.join("data")).unwrap(), "meetings", &meeting).unwrap();
        core.start_live("m1".into(), "base".into(), None);
        core
    }

    fn stopped() -> recorder::StopReply {
        recorder::StopReply { mime_type: "audio/ogg".into(), duration_ms: 1000, chunk_count: 1, unsaved_chunks: 0, mirror_ok: true, diagnostics: Default::default() }
    }

    async fn live_ended(core: &Arc<Core>) {
        while !core.live_methods("live.status", json!({ "meetingId": "m1" })).await.unwrap().is_null() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn status_of_m1(root: &std::path::Path) -> Value {
        db::get(&db::open(&root.join("data")).unwrap(), "meetings", "m1").unwrap()["transcriptionStatus"].clone()
    }

    #[tokio::test]
    async fn live_text_done_before_the_recorder_closed_does_not_leave_processing() {
        let root = tempfile::tempdir().unwrap();
        let core = recording_live(root.path());
        let close = async {
            live_ended(&core).await;
            Ok(Ok(stopped()))
        };
        core.close_recording("m1".into(), close).await.unwrap();
        assert_eq!(status_of_m1(root.path()), "not_started");
    }

    #[tokio::test]
    async fn live_text_turned_off_does_not_leave_processing() {
        let root = tempfile::tempdir().unwrap();
        let core = recording_live(root.path());
        core.live_methods("live.stop", json!({})).await.unwrap();
        core.close_recording("m1".into(), async { Ok(Ok(stopped())) }).await.unwrap();
        live_ended(&core).await;
        assert_eq!(status_of_m1(root.path()), "not_started");
    }

    #[tokio::test]
    async fn a_recorder_that_fails_to_close_does_not_leave_processing() {
        let root = tempfile::tempdir().unwrap();
        let core = recording_live(root.path());
        let failing = async { Ok(Err("The recorder did not stop.".to_string())) };
        assert!(core.close_recording("m1".into(), failing).await.is_err());
        live_ended(&core).await;
        assert_eq!(status_of_m1(root.path()), "not_started");
    }

    async fn call_code(core: &Arc<Core>, method: &str, params: Value) -> Option<i64> {
        core.call(method, params, None).await.err().map(|e| e.code)
    }

    /// A finished-looking meeting `id` with one audio chunk, in `root`'s data folder.
    fn meeting_with_audio(core: &Arc<Core>, id: &str) -> std::path::PathBuf {
        let dir = core.data_dir().to_path_buf();
        db::put(&mut db::open(&dir).unwrap(), "meetings", &json!({ "id": id, "title": "t", "createdAt": 1 })).unwrap();
        let chunks = recordings::root(&dir).join(id);
        std::fs::create_dir_all(&chunks).unwrap();
        std::fs::write(chunks.join("000000.ogg"), b"OggS").unwrap();
        chunks
    }

    #[tokio::test]
    async fn a_meeting_that_is_recording_cannot_be_deleted_by_any_path() {
        let root = tempfile::tempdir().unwrap();
        let core = recording_live(root.path());
        let id = "rec-guard-1";
        let chunks = meeting_with_audio(&core, id);
        let other_chunks = meeting_with_audio(&core, "rec-guard-other");
        crate::util::lock(&PRETEND_RECORDING).push(id.into());
        let message = "This meeting is still recording. Stop it first.";
        for (method, params) in [
            ("meetings.delete", json!({ "id": id })),
            ("db.deleteMeeting", json!({ "id": id })),
            ("db.delete", json!({ "store": "meetings", "key": id })),
            ("recordings.delete", json!({ "meetingId": id })),
        ] {
            let e = core.call(method, params, None).await.unwrap_err();
            assert_eq!(e.code, ltc_protocol::codes::RECORDING_ACTIVE, "{method}");
            assert_eq!(e.message, message, "{method}");
        }
        let conn = db::open(core.data_dir()).unwrap();
        assert!(!db::get(&conn, "meetings", id).unwrap().is_null(), "the meeting is intact");
        assert!(chunks.join("000000.ogg").exists(), "the audio is intact");
        // Another meeting is not affected by the guard.
        core.call("meetings.delete", json!({ "id": "rec-guard-other" }), None).await.unwrap();
        assert!(!other_chunks.exists());
        // After Stop the same call works.
        crate::util::lock(&PRETEND_RECORDING).retain(|m| m != id);
        assert_eq!(call_code(&core, "meetings.delete", json!({ "id": id })).await, None);
        assert!(!chunks.exists());
        assert!(db::get(&db::open(core.data_dir()).unwrap(), "meetings", id).unwrap().is_null());
    }

    #[tokio::test]
    async fn a_meeting_that_stop_is_still_saving_cannot_be_deleted() {
        let root = tempfile::tempdir().unwrap();
        let core = recording_live(root.path());
        let id = "rec-closing-1";
        let chunks = meeting_with_audio(&core, id);
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let stop = async move {
            let _ = held.await;
            Ok(Ok(stopped()))
        };
        let spawned = core.clone();
        let closing = tokio::spawn(async move { spawned.close_recording(id.into(), stop).await });
        for _ in 0..1000 {
            if recording_now(id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(recording_now(id), "Stop guards the meeting while it saves");
        // The recorder is idle, the end is not written: every delete is refused.
        assert!(recorder::status(false).meeting_id.is_none());
        // Other tests may be stopping a meeting at the same time: `status` names one of them.
        let status = status_with_closing(false);
        assert_eq!(status.state, "stopping");
        assert!(status.meeting_id.is_some());
        assert!(crate::util::lock(&CLOSING).iter().any(|m| m == id), "this meeting is in the closing list");
        for (method, params) in [
            ("meetings.delete", json!({ "id": id })),
            ("db.deleteMeeting", json!({ "id": id })),
            ("db.delete", json!({ "store": "meetings", "key": id })),
            ("recordings.delete", json!({ "meetingId": id })),
        ] {
            assert_eq!(call_code(&core, method, params).await, Some(ltc_protocol::codes::RECORDING_ACTIVE), "{method}");
        }
        assert!(chunks.join("000000.ogg").exists());
        // An update takeover (`core.shutdown { whenIdle }`) waits: the core is busy.
        assert!(core.is_busy(), "a Stop that is still saving makes the core busy");
        // The save finishes: the end is written and the guard is gone.
        release.send(()).unwrap();
        closing.await.unwrap().unwrap();
        assert!(!recording_now(id));
        let meeting = db::get(&db::open(core.data_dir()).unwrap(), "meetings", id).unwrap();
        assert!(meeting["endedAt"].is_number());
        assert!(!core.is_busy(), "idle again once the end is written");
        assert_eq!(call_code(&core, "meetings.delete", json!({ "id": id })).await, None);
        assert!(!chunks.exists());
    }

    #[tokio::test]
    async fn a_stop_that_fails_does_not_keep_the_meeting_guarded() {
        let root = tempfile::tempdir().unwrap();
        let core = recording_live(root.path());
        let id = "rec-closing-2";
        meeting_with_audio(&core, id);
        let failing = async { Ok(Err("The recorder did not stop.".to_string())) };
        assert!(core.close_recording(id.into(), failing).await.is_err());
        assert!(!recording_now(id));
        assert!(!core.is_busy(), "a failed Stop does not keep the core busy");
    }

    #[tokio::test]
    async fn the_keep_audio_rule_leaves_the_meeting_that_is_recording() {
        let root = tempfile::tempdir().unwrap();
        let core = recording_live(root.path());
        let id = "rec-guard-2";
        let chunks = meeting_with_audio(&core, id);
        db::patch(&mut db::open(core.data_dir()).unwrap(), "meetings", id, serde_json::from_value(json!({ "createdAt": 1, "transcriptionStatus": "completed" })).unwrap()).unwrap();
        core.call("settings.set", json!({ "key": "keep-audio", "value": "30d" }), None).await.unwrap();
        crate::util::lock(&PRETEND_RECORDING).push(id.into());
        assert!(core.apply_retention(false).await.unwrap().is_empty(), "nothing is removed while it records");
        assert!(chunks.join("000000.ogg").exists());
        crate::util::lock(&PRETEND_RECORDING).retain(|m| m != id);
        assert_eq!(core.apply_retention(false).await.unwrap(), vec![id.to_string()]);
    }

    #[test]
    fn ids_are_uuid_v4() {
        let id = new_id();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(recordings::valid_segment(&id));
        assert_ne!(id, new_id());
    }

    #[test]
    fn a_crash_leaves_an_unfinished_meeting_with_its_audio() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db::open(dir.path()).unwrap();
        db::put(&mut conn, "meetings", &json!({ "id": "m1", "title": "a", "createdAt": 1 })).unwrap();
        db::put(&mut conn, "meetings", &json!({ "id": "m2", "title": "b", "createdAt": 2, "endedAt": 3, "durationMs": 7 })).unwrap();
        let chunks = recordings::root(dir.path()).join("m1");
        std::fs::create_dir_all(&chunks).unwrap();
        for name in ["000000.ogg", "000001.ogg", "000002.ogg"] {
            std::fs::write(chunks.join(name), b"OggS").unwrap();
        }
        assert_eq!(recover_unfinished(dir.path()).unwrap(), vec!["m1".to_string()]);
        let m1 = db::get(&conn, "meetings", "m1").unwrap();
        assert_eq!(m1["unfinished"], true);
        assert_eq!(m1["durationMs"], 15_000);
        assert_eq!(m1["durationEstimated"], true);
        assert_eq!(db::get(&conn, "meetings", "m2").unwrap()["durationMs"], 7, "finished meetings are untouched");
        assert!(recover_unfinished(dir.path()).unwrap().is_empty(), "only once");
    }
}
