//! Native recording, ported from the desktop shell
//! (local-transcript@af59ac3:src-tauri/src/recorder): capture with cpal,
//! mix Mic + Device, encode Opus into Ogg chunk files in the recording store.
//! One recording per core. Plain blocking functions; `Core` exposes them as
//! `recording.*` and runs them off the async runtime.

mod capture;
mod dsp;
mod engine;
pub mod monitor;
mod ogg;
mod stats;

use capture::{Capture, InputRequest, Role};
use engine::{ChunkStore, Diagnostics, Engine, Input, MIME_TYPE};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// An input this far (3 s, in 48 kHz samples) behind real time has stalled:
/// pad it. Generous: PulseAudio/PipeWire deliver in bursts of up to ~2 s.
const STALL: u64 = 48_000 * 3;
const TICK: Duration = Duration::from_millis(10);
const CAPTURE_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait at Stop for audio still in the sound server.
const DELIVERY_WAIT: Duration = Duration::from_millis(2500);
const ENGINE_STOP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Owner {
    #[default]
    Meeting,
    Notetaker,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRequest {
    pub meeting_id: String,
    /// 'speaker' (microphone), 'device' (system sound) or 'dual' (both, mixed).
    pub mode: String,
    #[serde(default)]
    pub microphone: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
    /// File to append the audio to while recording (the meeting folder).
    #[serde(default)]
    pub mirror_path: Option<std::path::PathBuf>,
    #[serde(default)]
    pub live: bool,
    pub started_at: u64,
    #[serde(default)]
    pub owner: Owner,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartReply {
    pub mime_type: String,
    pub inputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// 'idle' | 'recording' | 'paused' | 'error' (the core also says 'stopping' while Stop saves the meeting)
    pub state: String,
    pub meeting_id: Option<String>,
    pub elapsed_ms: u64,
    pub chunks: u32,
    pub unsaved_chunks: usize,
    pub error: Option<String>,
    /// 'source' (a device is gone) | 'storage' (chunks could not be written)
    pub error_kind: Option<String>,
    pub levels: Vec<f64>,
    pub mirror_ok: bool,
    pub owner: Owner,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Diagnostics>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopReply {
    pub mime_type: String,
    pub duration_ms: u64,
    pub chunk_count: u32,
    pub unsaved_chunks: usize,
    pub mirror_ok: bool,
    pub diagnostics: Diagnostics,
}

struct Shared {
    engine: Mutex<Engine>,
    paused: AtomicBool,
    stop: AtomicBool,
    /// Timeline position of Stop: audio up to it is kept.
    stop_pos: AtomicU64,
}

struct Session {
    meeting_id: String,
    owner: Owner,
    shared: Arc<Shared>,
    capture: Option<Capture>,
    done: mpsc::Receiver<()>,
}

fn session() -> &'static Mutex<Option<Session>> {
    static SESSION: OnceLock<Mutex<Option<Session>>> = OnceLock::new();
    SESSION.get_or_init(|| Mutex::new(None))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs the engine: a frame is mixed as soon as every input delivered its
/// audio; an input that is `STALL` behind real time gets silence there, so
/// the recording keeps growing. Paused stretches are skipped by position, so
/// audio a sound server delivers late still lands where it belongs.
fn run(shared: Arc<Shared>, done: mpsc::Sender<()>) {
    loop {
        std::thread::sleep(TICK);
        let mut engine = lock(&shared.engine);
        if shared.stop.load(Ordering::SeqCst) {
            // Everything up to Stop (or to the pause it was stopped in).
            engine.mix_until(shared.stop_pos.load(Ordering::SeqCst));
            engine.finish();
            break;
        }
        while engine.frame_ready() {
            engine.frame();
        }
        let now = engine.now_pos();
        engine.mix_until(now.saturating_sub(STALL));
        engine.discard_paused();
    }
    let _ = done.send(());
}

fn status_of(meeting_id: &str, owner: Owner, shared: &Shared, diagnostics: bool) -> Status {
    let engine = lock(&shared.engine);
    let (error, error_kind) = if let Some(lost) = &engine.source_lost {
        (Some(lost.clone()), Some("source".to_string()))
    } else if engine.store.unsaved() > 0 {
        (engine.store.last_error.clone().or(Some("Audio could not be saved.".into())), Some("storage".to_string()))
    } else {
        (None, None)
    };
    let state = if error.is_some() {
        "error"
    } else if shared.paused.load(Ordering::SeqCst) {
        "paused"
    } else {
        "recording"
    };
    Status {
        state: state.into(),
        meeting_id: Some(meeting_id.to_string()),
        elapsed_ms: engine.elapsed_ms(),
        chunks: engine.store.written(),
        unsaved_chunks: engine.store.unsaved(),
        error,
        error_kind,
        levels: engine.levels(),
        mirror_ok: engine.store.mirror_ok,
        owner,
        diagnostics: diagnostics.then(|| engine.diagnostics()),
    }
}

pub fn start(store_root: &std::path::Path, req: StartRequest) -> Result<StartReply, String> {
    if lock(session()).is_some() {
        return Err("A recording is already running.".into());
    }
    // The level monitor (Home, setup) holds the devices: release them first.
    monitor::shutdown();
    let roles: Vec<Role> = match req.mode.as_str() {
        "speaker" => vec![Role::Microphone],
        "device" => vec![Role::Device],
        "dual" => vec![Role::Microphone, Role::Device],
        other => return Err(format!("Unknown recording mode: {other}")),
    };
    let dir = crate::recordings::meeting_dir(store_root, &req.meeting_id)?;
    let mirror = req.mirror_path.clone();
    let requests = roles
        .iter()
        .map(|&role| InputRequest {
            role,
            device: match role {
                Role::Microphone => req.microphone.clone(),
                Role::Device => req.output.clone(),
            },
        })
        .collect();
    let (capture, opened) = capture::start(requests)?;
    let names: Vec<String> = opened.iter().map(|o| o.settings.label.clone().unwrap_or_default()).collect();
    let inputs = opened.into_iter().map(|o| (Input::new(o.role, o.buffer), o.settings)).collect();
    let serial = (req.started_at as u32) ^ std::process::id();
    let engine = match Engine::new(inputs, ChunkStore::new(dir.clone(), mirror), req.live, serial) {
        Ok(e) => e,
        Err(e) => {
            capture.stop(CAPTURE_STOP_TIMEOUT);
            return Err(e);
        }
    };
    let meta = serde_json::json!({ "mimeType": MIME_TYPE, "startedAt": req.started_at, "native": true });
    if let Err(e) = std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Could not create {}: {e}", dir.display()))
        .and_then(|_| crate::util::write_atomic(&dir.join("meta.json"), meta.to_string().as_bytes(), None)) {
        capture.stop(CAPTURE_STOP_TIMEOUT);
        return Err(e);
    }
    let shared = Arc::new(Shared {
        engine: Mutex::new(engine),
        paused: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        stop_pos: AtomicU64::new(0),
    });
    let (done_tx, done_rx) = mpsc::channel();
    let worker = shared.clone();
    std::thread::Builder::new()
        .name("lt-recorder".into())
        .spawn(move || run(worker, done_tx))
        .map_err(|e| format!("Could not start the recorder: {e}"))?;
    *lock(session()) = Some(Session { meeting_id: req.meeting_id, owner: req.owner, shared, capture: Some(capture), done: done_rx });
    Ok(StartReply { mime_type: MIME_TYPE.into(), inputs: names })
}

pub fn stop() -> Result<StopReply, String> {
    let Some(mut s) = lock(session()).take() else {
        return Err("No recording is running.".into());
    };
    // Audio captured before Stop may still sit in the sound server (PulseAudio
    // delivers record streams in fragments of up to ~2 s): wait for it,
    // bounded. Then release the devices (bounded) and let the engine mix up
    // to the Stop position and write the last chunk.
    let (stop_pos, buffers) = {
        let mut engine = lock(&s.shared.engine);
        let stop_pos = engine.record_end(engine.now_pos());
        engine.stop_at(stop_pos);
        (stop_pos, engine.buffers())
    };
    s.shared.stop_pos.store(stop_pos, Ordering::SeqCst);
    let deadline = Instant::now() + DELIVERY_WAIT;
    while Instant::now() < deadline && buffers.iter().any(|b| !b.delivered_until(stop_pos)) {
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(capture) = s.capture.take() {
        capture.stop(CAPTURE_STOP_TIMEOUT);
    }
    s.shared.stop.store(true, Ordering::SeqCst);
    let _ = s.done.recv_timeout(ENGINE_STOP_TIMEOUT);
    let engine = lock(&s.shared.engine);
    Ok(StopReply {
        mime_type: MIME_TYPE.into(),
        duration_ms: engine.elapsed_ms(),
        chunk_count: engine.store.written(),
        unsaved_chunks: engine.store.unsaved(),
        mirror_ok: engine.store.mirror_ok,
        diagnostics: engine.diagnostics(),
    })
}

/// A recording is running (the level monitor stays off meanwhile).
pub fn is_recording() -> bool {
    lock(session()).is_some()
}

/// Which subsystem owns the active recording, if any.
pub fn owner() -> Option<Owner> {
    lock(session()).as_ref().map(|s| s.owner)
}

/// Stop and save a running recording when the app quits.
pub fn shutdown() {
    let _ = stop();
}

pub fn devices() -> capture::Devices {
    capture::devices()
}

pub fn set_paused(paused: bool) -> Result<(), String> {
    let shared = lock(session()).as_ref().map(|s| s.shared.clone()).ok_or("No recording is running.")?;
    let mut engine = lock(&shared.engine);
    let now = engine.now_pos();
    if paused {
        engine.pause_at(now);
    } else {
        engine.resume_at(now);
    }
    shared.paused.store(paused, Ordering::SeqCst);
    Ok(())
}

/// Write held chunks again (after a storage error). True when nothing is held.
pub fn retry() -> bool {
    let shared = lock(session()).as_ref().map(|s| s.shared.clone());
    shared.is_none_or(|shared| lock(&shared.engine).store.retry())
}

pub fn status(diagnostics: bool) -> Status {
    let current = lock(session()).as_ref().map(|s| (s.meeting_id.clone(), s.owner, s.shared.clone()));
    match current {
        Some((id, owner, shared)) => status_of(&id, owner, &shared, diagnostics),
        None => Status { state: "idle".into(), ..Default::default() },
    }
}

/// Audio recorded since the last call, for live transcription: 16 kHz mono
/// 16-bit little-endian PCM.
pub fn live_take() -> Vec<u8> {
    let shared = lock(session()).as_ref().map(|s| s.shared.clone());
    let mut bytes = Vec::new();
    if let Some(shared) = shared {
        let mut engine = lock(&shared.engine);
        if let Some(live) = engine.live.as_mut() {
            bytes.reserve(live.len() * 2);
            for s in live.drain(..) {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
        }
    }
    bytes
}

/// Encode 48 kHz mono samples as the recorder's chunk files in `dir`
/// (imports, tests). Returns the number of chunks.
pub fn write_chunks(dir: &std::path::Path, pcm48: &[f32]) -> Result<u32, String> {
    let buffer = Arc::new(capture::InputBuffer::unpaced());
    let input = (Input::new(Role::Microphone, buffer.clone()), stats::InputSettings::default());
    let mut engine = Engine::new(vec![input], ChunkStore::new(dir.to_path_buf(), None), false, 1)?;
    for block in pcm48.chunks(480) {
        buffer.push(block, None);
        while engine.frame_ready() {
            engine.frame();
        }
    }
    engine.mix_until(buffer.lock().cursor());
    engine.finish();
    Ok(engine.store.written())
}

/// Decode an Ogg Opus file to mono 16-bit little-endian PCM at `rate`.
pub fn decode_pcm(data: &[u8], rate: u32) -> Result<Vec<u8>, String> {
    if ![8_000, 12_000, 16_000, 24_000, 48_000].contains(&rate) {
        return Err(format!("Unsupported sample rate: {rate}"));
    }
    let pcm = engine::decode(data, rate)?;
    let mut bytes = Vec::with_capacity(pcm.len() * 2);
    for s in pcm {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    Ok(bytes)
}

/// Ogg Opus samples at 16 kHz, for the transcription pipeline.
pub fn decode(data: &[u8], rate: u32) -> Result<Vec<i16>, String> {
    engine::decode(data, rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real capture through the machine's sound devices (skipped by default:
    /// CI has none). E.g. with a PulseAudio server whose default source is a
    /// tone and something playing on the default output:
    /// `cargo test --lib -- --ignored records_from_the_sound_devices`
    #[test]
    #[ignore]
    fn records_from_the_sound_devices() {
        let root = std::env::temp_dir().join(format!("lt-native-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mode = std::env::var("LT_REC_MODE").unwrap_or_else(|_| "dual".into());
        let reply = start(
            &root.join("rec"),
            StartRequest {
                meeting_id: "m1".into(),
                mode: mode.clone(),
                microphone: None,
                output: None,
                mirror_path: Some(root.join("docs/Meeting-m1/audio.ogg")),
                live: true,
                started_at: 1,
                owner: Owner::Meeting,
            },
        )
        .unwrap();
        eprintln!("inputs: {:?}", reply.inputs);
        assert!(start(&root.join("rec"), StartRequest {
            meeting_id: "m2".into(), mode: "speaker".into(), microphone: None, output: None,
            mirror_path: None, live: false, started_at: 2, owner: Owner::Meeting,
        }).is_err(), "one recording at a time");
        std::thread::sleep(Duration::from_millis(1500));
        let current = lock(session()).as_ref().map(|s| s.shared.clone()).unwrap();
        set_paused(true).unwrap();
        std::thread::sleep(Duration::from_millis(1000));
        set_paused(false).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        let status = status_of("m1", Owner::Meeting, &current, true);
        eprintln!("status: {} {} ms, levels {:?}", status.state, status.elapsed_ms, status.levels);
        eprintln!("delivered/gap-filled: {:?}", lock(&current.engine).input_counts());
        let t0 = Instant::now();
        let stop = stop().unwrap();
        eprintln!("stop took {:?}: {} ms, {} chunks", t0.elapsed(), stop.duration_ms, stop.chunk_count);
        assert!(t0.elapsed() < Duration::from_secs(4));
        // ~3 s recorded: the 1 s pause is not part of the recording.
        assert!((2600..=3600).contains(&stop.duration_ms), "{}", stop.duration_ms);
        assert_eq!(stop.unsaved_chunks, 0);
        assert!(stop.mirror_ok);
        let mut names: Vec<_> = std::fs::read_dir(root.join("rec/m1")).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "ogg")).collect();
        names.sort();
        let file: Vec<u8> = names.iter().flat_map(|p| std::fs::read(p).unwrap()).collect();
        assert_eq!(std::fs::read(root.join("docs/Meeting-m1/audio.ogg")).unwrap(), file);
        if let Ok(out) = std::env::var("LT_OGG_SAMPLE") {
            std::fs::write(out, &file).unwrap();
        }
        let pcm = engine::decode(&file, 16_000).unwrap();
        let seconds = pcm.len() as f64 / 16_000.0;
        assert!((seconds - stop.duration_ms as f64 / 1000.0).abs() < 0.1, "{seconds}");
        let rms = (pcm.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
        eprintln!("decoded {seconds:.2} s, rms {rms:.3}");
        for input in &stop.diagnostics.inputs {
            eprintln!(
                "{}: {:?} polls {} active {} wideband4k {} peak {:.1}",
                input.role, input.settings.label, input.polls, input.active_polls, input.wideband_4k_polls, input.peak_db
            );
        }
        assert_eq!(stop.diagnostics.inputs.len(), if mode == "dual" { 2 } else { 1 });
        assert!(stop.diagnostics.inputs[0].active_polls > 0, "the first input had signal");
        let _ = std::fs::remove_dir_all(&root);
    }
}
