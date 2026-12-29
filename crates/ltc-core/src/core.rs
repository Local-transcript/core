//! `Core`: the one entry point every client reaches through the daemon. It maps
//! the namespaced API (`ltc_protocol::METHODS`) onto the engine ported from the
//! server edition (`dispatch`), adds the meeting-level methods, and publishes
//! events.
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ltc_protocol::{RpcError, PROTOCOL_VERSION};
use serde_json::{json, Map, Value};
use tokio::sync::broadcast;

use crate::recording::refuse_while_recording;
use crate::{db, dispatch, recordings, Body, CommandError, Engine, EngineConfig, Reply, UserCtx};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug)]
pub struct CoreConfig {
    /// Meetings database, recordings, settings, scratch files.
    pub data_dir: PathBuf,
    /// ASR models; `None` = `<data_dir>/models`.
    pub models_dir: Option<PathBuf>,
    /// whisper-cli; `None` = discover (PATH, bundled `lt-whisper`).
    pub whisper_cli: Option<PathBuf>,
    pub diarize_dir: Option<PathBuf>,
    /// Meeting folders root, overriding setting `storage-dir` and Documents
    /// (`LTC_MIRROR_DIR`; tests and sandboxes).
    pub mirror_dir: Option<PathBuf>,
    /// Calendar hosts/networks the core may reach. One local user: everything
    /// (company calendars often live on intranet addresses).
    /// `LTC_CALENDAR_ALLOWED_HOSTS` (comma-separated) restricts it.
    pub calendar_allowed_hosts: Vec<String>,
}

/// Every address (the local, single-user default).
pub fn all_hosts() -> Vec<String> {
    vec!["0.0.0.0/0".into(), "::/0".into()]
}

impl CoreConfig {
    /// Defaults for this user, with `LTC_DATA_DIR`, `LTC_MODELS_DIR`,
    /// `WHISPER_CLI_PATH` and `LT_DIARIZE_DIR` overrides (the diarizer otherwise
    /// comes from `diarize/` next to `ltcd`).
    pub fn from_env() -> Self {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        Self {
            data_dir: env("LTC_DATA_DIR").unwrap_or_else(crate::paths::data_dir),
            models_dir: env("LTC_MODELS_DIR").or_else(crate::paths::desktop_models_dir),
            whisper_cli: env("WHISPER_CLI_PATH"),
            // Else `diarize/` beside ltcd: core-only packages and the app's staged core.
            diarize_dir: env("LT_DIARIZE_DIR").or_else(|| {
                let d = std::env::current_exe().ok()?.parent()?.join("diarize");
                d.is_dir().then_some(d)
            }),
            mirror_dir: env("LTC_MIRROR_DIR"),
            calendar_allowed_hosts: std::env::var("LTC_CALENDAR_ALLOWED_HOSTS")
                .ok()
                .map(|v| v.split(',').map(|h| h.trim().to_string()).filter(|h| !h.is_empty()).collect())
                .unwrap_or_else(all_hosts),
        }
    }
}

pub struct Core {
    pub(crate) engine: Arc<Engine>,
    pub(crate) ctx: UserCtx,
    pub(crate) transcriptions: crate::transcription::Transcriptions,
    events: broadcast::Sender<Value>,
    started: Instant,
    /// Long calls in flight (transcription, downloads, diarization).
    busy: AtomicUsize,
    /// Stops still saving their meeting (counted as busy until its end is written).
    pub(crate) saving: AtomicUsize,
    pub(crate) mirror_dir: Option<PathBuf>,
    /// Recordings started with live transcription (no auto-transcribe at Stop).
    pub(crate) live_recordings: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Calendar event UIDs stay distinct when created back to back.
    pub(crate) last_event_at: std::sync::Mutex<u64>,
    /// Live transcription sessions by meeting (the recording's, then its drain).
    pub(crate) live_sessions: std::sync::Mutex<std::collections::HashMap<String, Arc<crate::live_session::Session>>>,
    pub(crate) host: Arc<crate::host::HostState>,
    /// The agent connection (`agent.*`); never part of `is_busy`.
    pub(crate) agent: crate::agent::service::Agents,
    /// Notetaker (Mind Flow) active stop/pipeline state (included in `is_busy`).
    pub(crate) notetaker: crate::notetaker::NotetakerState,
    /// Google OAuth + API state (`google.*`, Google Calendar, Gmail).
    pub(crate) google: crate::google::GoogleState,
}

/// Methods that make the core "busy" (shutdown { whenIdle } refuses).
pub(crate) const LONG_METHODS: &[&str] = &["asr.transcribe", "live.transcribe", "diarize.run", "models.download", "notes.enhance"];

impl Core {
    pub fn open(config: CoreConfig) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&config.data_dir)
            .map_err(|e| format!("Could not create {}: {e}", config.data_dir.display()))?;
        // Meetings and tokens: this user only.
        crate::paths::restrict(&config.data_dir);
        let secret_key = crate::paths::secret_key(&config.data_dir)?;
        let engine = Engine::new(EngineConfig {
            data_dir: config.data_dir.clone(),
            models_dir: config.models_dir,
            whisper_cli: config.whisper_cli,
            diarize_dir: config.diarize_dir,
            calendar_allowed_hosts: config.calendar_allowed_hosts.clone(),
            secret_key,
        });
        // One local user: the data folder is the user folder, no quota, admin.
        let ctx = UserCtx { user_id: "local".into(), user_dir: config.data_dir, is_admin: true, quota_bytes: 0 };
        // Recordings a crash interrupted: unfinished, with what their chunks hold.
        crate::recording::recover_unfinished(&ctx.user_dir)?;
        // Transcriptions the last core did not finish.
        crate::transcription::recover_interrupted(&ctx.user_dir)?;
        // Notetaker (Mind Flow) sessions interrupted by a crash.
        crate::notetaker::recover_interrupted(&ctx.user_dir)?;
        // Agent replies the last core did not finish.
        crate::agent::service::recover(&ctx.user_dir);
        let (events, _) = broadcast::channel(1024);
        Ok(Arc::new(Self {
            engine,
            ctx,
            transcriptions: Default::default(),
            events,
            started: Instant::now(),
            busy: AtomicUsize::new(0),
            saving: AtomicUsize::new(0),
            mirror_dir: config.mirror_dir,
            live_recordings: Default::default(),
            last_event_at: Default::default(),
            live_sessions: Default::default(),
            host: Default::default(),
            agent: Default::default(),
            notetaker: Default::default(),
            google: Default::default(),
        }))
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.ctx.user_dir
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    pub fn emit(&self, kind: &str, fields: Value) {
        let mut event = match fields {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        event.insert("type".into(), Value::from(kind));
        let _ = self.events.send(Value::Object(event));
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst) > 0
            || self.saving.load(Ordering::SeqCst) > 0
            || crate::recorder::is_recording()
            || self.transcriptions.any_running()
            || self.notetaker.any_active()
    }

    /// Run one API method.
    pub async fn call(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        binary: Option<Vec<u8>>,
    ) -> Result<(Value, Option<Vec<u8>>), RpcError> {
        use ltc_protocol::codes;
        let Some(spec) = ltc_protocol::method(method) else {
            return Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("Unknown method: {method}")));
        };
        let params = match params {
            Value::Null => Value::Object(Map::new()),
            v @ Value::Object(_) => v,
            _ => return Err(RpcError::new(codes::INVALID_PARAMS, "params must be an object")),
        };
        for p in spec.params.iter().filter(|p| p.required) {
            if params.get(p.name).is_none() {
                return Err(RpcError::new(codes::INVALID_PARAMS, format!("Missing parameter: {}", p.name)));
            }
        }
        if spec.binary_in && binary.is_none() {
            return Err(RpcError::new(codes::INVALID_PARAMS, format!("{method} needs a binary part")));
        }

        let long = LONG_METHODS.contains(&method);
        if long {
            self.busy.fetch_add(1, Ordering::SeqCst);
        }
        let out = self.run(method, params, binary).await;
        if long {
            self.busy.fetch_sub(1, Ordering::SeqCst);
        }
        out
    }

    async fn run(self: &Arc<Self>, method: &str, params: Value, binary: Option<Vec<u8>>) -> Result<(Value, Option<Vec<u8>>), RpcError> {
        let ok = |v: Value| Ok((v, None));
        match method {
            "core.hello" => ok(json!({ "name": "local-transcript-core", "version": VERSION, "protocol": PROTOCOL_VERSION })),
            "core.status" => ok(json!({
                "version": VERSION,
                "pid": std::process::id(),
                "uptimeSecs": self.started.elapsed().as_secs(),
                "dataDir": self.ctx.user_dir,
                "modelsDir": self.engine.models_dir(),
                "busy": self.is_busy(),
            })),
            // The daemon owns the process; it handles core.shutdown before reaching here.
            "core.shutdown" | "events.subscribe" => Err(RpcError::failed(format!("{method} is handled by the daemon"))),

            "settings.get" if params["withState"] == json!(true) && params.get("key").and_then(Value::as_str).is_none() => {
                let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
                let (mut values, readable) = blocking(move || Ok(crate::settings::load_with_state(&dir, &key))).await?;
                values.remove(crate::google::GOOGLE_AUTH_KEY);
                ok(json!({ "values": values, "readable": readable, "message": (!readable).then_some(crate::settings::CANNOT_READ) }))
            }
            "settings.get" => {
                let mut all = self.engine_call("native_settings_load", json!({})).await?;
                if let Some(obj) = all.as_object_mut() {
                    obj.remove(crate::google::GOOGLE_AUTH_KEY);
                }
                match params.get("key").and_then(Value::as_str) {
                    Some(key) if key == crate::google::GOOGLE_AUTH_KEY => ok(Value::Null),
                    Some(key) => ok(all.get(key).cloned().unwrap_or(Value::Null)),
                    None => ok(all),
                }
            }
            "settings.set" => {
                if params.get("key").and_then(Value::as_str) == Some(crate::google::GOOGLE_AUTH_KEY) {
                    return Err(RpcError::failed("google-auth is managed by google.* methods and cannot be modified directly."));
                }
                let key = params["key"].clone();
                self.engine_call("native_settings_set", params).await?;
                self.emit("settings.changed", json!({ "key": key }));
                ok(Value::Null)
            }

            "meetings.list" => {
                let limit = params.get("limit").and_then(Value::as_u64).map(|n| n as usize);
                let query = params.get("query").and_then(Value::as_str).map(str::to_lowercase);
                let dir = self.ctx.user_dir.clone();
                let list = blocking(move || {
                    let conn = db::open(&dir)?;
                    let mut all = db::get_all(&conn, "meetings")?;
                    if let Some(q) = query {
                        all.retain(|m| m.get("title").and_then(Value::as_str).is_some_and(|t| t.to_lowercase().contains(&q)));
                    }
                    all.sort_by_key(|m| std::cmp::Reverse(m.get("createdAt").and_then(Value::as_i64).unwrap_or(0)));
                    if let Some(n) = limit {
                        all.truncate(n);
                    }
                    Ok(Value::Array(all))
                })
                .await?;
                ok(list)
            }
            "meetings.get" => {
                let id = str_param(&params, "id")?;
                let dir = self.ctx.user_dir.clone();
                ok(blocking(move || {
                    let conn = db::open(&dir)?;
                    let meeting = db::get(&conn, "meetings", &id)?;
                    if meeting.is_null() {
                        return Err(format!("No meeting with id {id}"));
                    }
                    let mut segments = db::get_by_index(&conn, "segments", "meetingId", &id)?;
                    segments.sort_by(|a, b| {
                        let k = |s: &Value| s.get("startMs").and_then(Value::as_f64).unwrap_or(0.0);
                        k(a).total_cmp(&k(b))
                    });
                    Ok(json!({ "meeting": meeting, "segments": segments }))
                })
                .await?)
            }
            "meetings.search" => {
                let query = str_param(&params, "query")?.to_lowercase();
                let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
                let dir = self.ctx.user_dir.clone();
                ok(blocking(move || {
                    let conn = db::open(&dir)?;
                    let titles: std::collections::HashMap<String, String> = db::get_all(&conn, "meetings")?
                        .into_iter()
                        .filter_map(|m| Some((m.get("id")?.as_str()?.to_string(), m.get("title")?.as_str()?.to_string())))
                        .collect();
                    let mut hits = Vec::new();
                    for s in db::get_all(&conn, "segments")? {
                        let text = s.get("text").and_then(Value::as_str).unwrap_or_default();
                        if !query.is_empty() && text.to_lowercase().contains(&query) {
                            let mid = s.get("meetingId").and_then(Value::as_str).unwrap_or_default().to_string();
                            hits.push(json!({ "meetingId": mid, "title": titles.get(&mid), "startMs": s.get("startMs"), "text": text }));
                            if hits.len() >= limit {
                                break;
                            }
                        }
                    }
                    Ok(Value::Array(hits))
                })
                .await?)
            }
            "meetings.rename" => {
                let (id, title) = (str_param(&params, "id")?, str_param(&params, "title")?);
                if title.trim().is_empty() {
                    return Err(RpcError::failed("The title cannot be empty."));
                }
                let found = self.engine_call("server_db_patch", json!({ "store": "meetings", "key": id, "patch": { "title": title.trim() } })).await?;
                if found == Value::Bool(false) {
                    return Err(RpcError::failed(format!("No meeting with id {id}")));
                }
                self.emit("meeting.changed", json!({ "id": id, "change": "updated" }));
                ok(Value::Null)
            }
            "meetings.delete" => {
                let id = str_param(&params, "id")?;
                refuse_while_recording(&id)?;
                // Stop work on it first, then remove audio and records: no orphans.
                crate::asr::cancel(&self.engine, &self.ctx.user_id);
                let dir = self.ctx.user_dir.clone();
                let mid = id.clone();
                blocking(move || {
                    recordings::delete(&dir, &mid)?;
                    db::delete_meeting(&mut db::open(&dir)?, &mid)
                })
                .await?;
                self.emit("meeting.changed", json!({ "id": id, "change": "deleted" }));
                ok(Value::Null)
            }

            "recordings.read" => {
                let reply = self.engine_dispatch("native_recording_read", Body::Json(params)).await?;
                let Reply::Recording(paths) = reply else { return Err(RpcError::failed("Unexpected reply")) };
                let bytes = blocking(move || {
                    let mut out = Vec::new();
                    for p in paths {
                        out.extend(std::fs::read(&p).map_err(|e| format!("Could not read {}: {e}", p.display()))?);
                    }
                    Ok(out)
                })
                .await?;
                Ok((json!({ "bytes": bytes.len() }), Some(bytes)))
            }

            "models.download" => {
                let name = str_param(&params, "name")?;
                let watcher = self.watch_download(name.clone());
                let out = self.engine_call("native_asr_download_model", params).await;
                watcher.abort();
                let progress = self.engine_call("native_asr_download_progress", json!({ "name": name })).await.unwrap_or(Value::Null);
                let mut fields = json!({ "name": name, "done": out.is_ok() });
                if let (Value::Object(f), Value::Object(p)) = (&mut fields, progress) {
                    for (k, v) in p {
                        f.entry(k).or_insert(v);
                    }
                }
                self.emit("model.download", fields);
                out.map(|_| (Value::Null, None))
            }

            "diarize.run" => {
                let mut headers = std::collections::HashMap::new();
                if let Some(n) = params.get("speakers").and_then(Value::as_i64) {
                    headers.insert("x-num-speakers".to_string(), n.to_string());
                }
                let bytes = binary.unwrap_or_default();
                self.emit("job.progress", json!({ "job": "diarize", "stage": "running" }));
                let reply = self.engine_dispatch("native_diarize_run", Body::Raw { bytes, headers }).await;
                self.emit("job.progress", json!({ "job": "diarize", "stage": if reply.is_ok() { "done" } else { "failed" } }));
                match reply? {
                    Reply::Json(v) => ok(v),
                    Reply::Recording(_) => Err(RpcError::failed("Unexpected reply")),
                }
            }

            "audio.soundLogStart" | "audio.soundLogPeek" | "audio.soundLogStop" | "power.keepAwake" | "storage.usage" | "calendar.thunderbird" => {
                ok(self.host_methods(method, params).await?)
            }
            m if m.starts_with("recording.") || m.starts_with("audio.") => self.recording(m, params, binary).await,
            m if m.starts_with("transcription.") => ok(self.transcription(m, params).await?),
            m if m.starts_with("summary.") => ok(self.summary(m, params).await?),
            m if m.starts_with("export.") || m.starts_with("mirror.") => self.export_methods(m, params).await,
            m if m.starts_with("gitlab.") => ok(self.gitlab(m, params).await?),
            m if m.starts_with("google.") => ok(self.google_methods(m, params).await?),
            m if m.starts_with("gmail.") => ok(self.gmail_methods(m, params).await?),
            m if m.starts_with("agent.") => ok(self.agent_methods(m, params).await?),
            m if m.starts_with("obsidian.") => ok(self.obsidian_methods(m, params).await?),
            m if m.starts_with("notes.") => ok(self.notes_methods(m, params).await?),
            m if m.starts_with("notetaker.") => ok(self.notetaker_methods(m, params).await?),
            m if m.starts_with("look.") => ok(self.look_methods(m, params).await?),
            "live.status" | "live.stop" => ok(self.live_methods(method, params).await?),
            "calendar.test" if params["request"]["provider"].as_str() == Some("google") => {
                ok(self.calendar_events("calendar.test", params).await?)
            }
            "calendar.test" | "calendar.probe" | "calendar.send" => {
                self.note_calendar_request(method, &params).await?;
                ok(self.engine_call(engine_command(method).unwrap_or_default(), params).await?)
            }
            "calendar.config" | "calendar.draft" | "calendar.createEvent" | "calendar.list" => ok(self.calendar_events(method, params).await?),
            m if m.starts_with("retention.") => ok(self.retention_methods(m, params).await?),
            "migrate.scan" | "migrate.importFiles" => {
                let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
                let scan = method == "migrate.scan";
                let out = blocking(move || if scan { Ok(crate::migrate::scan(&dir, &key)) } else { crate::migrate::import_files(&dir, &key) }).await?;
                if !scan {
                    self.emit("settings.changed", json!({ "key": crate::migrate::DONE_KEY }));
                }
                ok(out)
            }

            "asr.transcribe" => {
                self.emit("job.progress", json!({ "job": "transcription", "stage": "transcribing" }));
                let out = self.engine_call("native_asr_transcribe", params).await;
                self.emit("job.progress", json!({ "job": "transcription", "stage": if out.is_ok() { "done" } else { "failed" } }));
                out.map(|v| (v, None))
            }

            _ => {
                let Some(command) = engine_command(method) else {
                    return Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("{method} is not implemented yet")));
                };
                if let Some(id) = deleted_meeting_of(method, &params) {
                    refuse_while_recording(&id)?;
                }
                let changes_meeting = method.starts_with("db.") && !matches!(method, "db.get" | "db.getAll" | "db.getByIndex");
                let meeting = meeting_of(method, &params);
                let v = self.engine_call(command, params).await?;
                if changes_meeting {
                    if let Some(id) = meeting {
                        let change = match method {
                            "db.deleteMeeting" => "deleted",
                            "db.commitTranscript" | "db.setSegmentSpeakers" => "transcript",
                            _ => "updated",
                        };
                        self.emit("meeting.changed", json!({ "id": id, "change": change }));
                    }
                }
                ok(v)
            }
        }
    }

    async fn engine_dispatch(&self, command: &str, body: Body) -> Result<Reply, RpcError> {
        dispatch(&self.engine, &self.ctx, command, body).await.map_err(|e| match e {
            CommandError::NotFound(m) => RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, m),
            CommandError::Forbidden(m) | CommandError::Failed(m) => RpcError::failed(m),
        })
    }

    pub(crate) async fn engine_json(&self, command: &str, params: Value) -> Result<Value, RpcError> {
        self.engine_call(command, params).await
    }

    async fn engine_call(&self, command: &str, params: Value) -> Result<Value, RpcError> {
        match self.engine_dispatch(command, Body::Json(params)).await? {
            Reply::Json(v) => Ok(v),
            Reply::Recording(_) => Err(RpcError::failed("Unexpected reply")),
        }
    }

    /// Publish `model.download` progress while a download runs.
    fn watch_download(self: &Arc<Self>, name: String) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if let Ok(Value::Object(mut p)) = me.engine_call("native_asr_download_progress", json!({ "name": name })).await {
                    p.insert("name".into(), Value::from(name.clone()));
                    me.emit("model.download", Value::Object(p));
                }
            }
        })
    }
}

/// API method → engine command, for the methods that are a straight mapping.
fn engine_command(method: &str) -> Option<&'static str> {
    Some(match method {
        "db.get" => "server_db_get",
        "db.getAll" => "server_db_get_all",
        "db.getByIndex" => "server_db_get_by_index",
        "db.put" => "server_db_put",
        "db.delete" => "server_db_delete",
        "db.putIfExists" => "server_db_put_if_exists",
        "db.patch" => "server_db_patch",
        "db.putIfUnchanged" => "server_db_put_if_unchanged",
        "db.commitTranscript" => "server_db_commit_transcript",
        "db.setSegmentSpeakers" => "server_db_set_segment_speakers",
        "db.deleteMeeting" => "server_db_delete_meeting",
        "recordings.writeChunk" => "native_recording_write",
        "recordings.writeMeta" => "native_recording_write_meta",
        "recordings.readMeta" => "native_recording_read_meta",
        "recordings.list" => "native_recording_list",
        "recordings.delete" => "native_recording_delete",
        "models.status" => "native_asr_status",
        "models.list" => "native_asr_models",
        "models.progress" => "native_asr_download_progress",
        "asr.cancel" => "native_asr_cancel",
        "live.transcribe" => "native_live_transcribe",
        "live.cancel" => "native_live_cancel",
        "diarize.status" => "native_diarize_status",
        "diarize.progress" => "native_diarize_progress",
        "diarize.cancel" => "native_diarize_cancel",
        "calendar.test" => "native_calendar_test",
        "calendar.send" => "native_calendar_create",
        "calendar.probe" => "native_calendar_probe",
        _ => return None,
    })
}

/// The meeting a db write touches, for `meeting.changed`.
fn meeting_of(method: &str, params: &Value) -> Option<String> {
    let s = |v: &Value| v.as_str().map(str::to_string);
    match method {
        "db.commitTranscript" | "db.setSegmentSpeakers" => s(&params["meetingId"]),
        "db.deleteMeeting" => s(&params["id"]),
        _ if params["store"] == "meetings" => s(&params["key"]).or_else(|| s(&params["value"]["id"])),
        _ if params["store"] == "segments" => s(&params["value"]["meetingId"]),
        _ => None,
    }
}

/// The meeting a call would delete or strip of its audio, if it is one of those calls.
fn deleted_meeting_of(method: &str, params: &Value) -> Option<String> {
    let s = |v: &Value| v.as_str().map(str::to_string);
    match method {
        "db.deleteMeeting" => s(&params["id"]),
        "recordings.delete" => s(&params["meetingId"]),
        "db.delete" if params["store"] == "meetings" => s(&params["key"]),
        _ => None,
    }
}

pub(crate) fn str_param(params: &Value, name: &str) -> Result<String, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| RpcError::new(ltc_protocol::codes::INVALID_PARAMS, format!("{name} must be a string")))
}

pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, RpcError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(r) => r.map_err(RpcError::failed),
        Err(e) => Err(RpcError::failed(format!("Background task failed: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dispatch order matters (a prefix arm can swallow a later exact name):
    /// every method that is safe to call bare on an empty core reaches its handler.
    #[tokio::test]
    async fn every_method_reaches_a_handler() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::open(CoreConfig {
            data_dir: root.path().join("data"),
            models_dir: Some(root.path().join("models")),
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.path().join("folders")),
            calendar_allowed_hosts: all_hosts(),
        })
        .unwrap();
        // Side effects on the machine (sound devices, processes, downloads, shutdown).
        let skip = ["core.shutdown", "events.subscribe", "audio.soundLogStart", "power.keepAwake", "migrate.importFiles", "recording.start", "recording.liveTake", "notetaker.start", "notetaker.toggle",
            // Would run the installed agent's version and help checks.
            "agent.status", "agent.connect", "agent.disconnect"];
        for m in ltc_protocol::METHODS.iter().filter(|m| !skip.contains(&m.name) && m.params.iter().all(|p| !p.required) && !m.binary_in) {
            if let Err(e) = core.call(m.name, json!({}), None).await {
                assert!(e.code != ltc_protocol::codes::METHOD_NOT_FOUND || e.message.contains("not implemented"), "{}: {}", m.name, e.message);
            }
        }
    }

    #[test]
    fn every_catalogue_method_is_handled() {
        let handled_here = [
            "core.hello", "core.status", "core.shutdown", "events.subscribe", "settings.get", "settings.set",
            "meetings.list", "meetings.get", "meetings.search", "meetings.rename", "meetings.delete",
            "recordings.read", "models.download", "diarize.run", "asr.transcribe", "migrate.scan", "migrate.importFiles",
        ];
        for m in ltc_protocol::METHODS {
            let in_recording = ["recording.", "audio.", "transcription.", "summary.", "export.", "mirror.", "retention.", "gitlab.", "google.", "gmail.", "calendar.", "live.", "power.", "storage.", "agent.", "look.", "notes.", "notetaker.", "obsidian."].iter().any(|p| m.name.starts_with(p));
            assert!(handled_here.contains(&m.name) || in_recording || engine_command(m.name).is_some(), "{} has no handler", m.name);
        }
    }
}
