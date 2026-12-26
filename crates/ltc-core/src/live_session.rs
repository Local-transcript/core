//! Live transcription run by the core while it records (`recording.start
//! {live: true}`): it pulls the recorder's 16 kHz mix, cuts finished
//! utterances (`Segmenter`), transcribes them one at a time on the live slot
//! with the live model, and publishes `live.segment` / `live.state` events
//! (`live.status` for polling clients). At Stop it takes the rest, drains the
//! queue and commits the text as the meeting's transcript (`transcriptSource
//! {kind:"live"}`); a failed or cancelled run leaves the meeting untranscribed.
//! The recording itself is never touched.
// Ported from local-transcript-ui src/asr/live-segmenter.ts + live.ts.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ltc_protocol::RpcError;
use serde_json::{json, Map, Value};

use crate::core::Core;
use crate::db;
use crate::pipeline::{self, ChunkPlan};
use crate::util::lock;

pub const RATE: u32 = 16_000;
pub const RECOMMENDED_MODEL: &str = "base";
/// Consecutive engine failures before live transcription gives up.
const MAX_FAILURES: u32 = 3;

pub struct Utterance {
    /// Recording-timeline span (samples since capture started, pauses excluded).
    pub start: usize,
    pub end: usize,
    pub audio: Vec<f32>,
}

/// A growing 16 kHz stream → utterances as soon as each one ends.
pub struct Segmenter {
    pending: Vec<f32>,
    /// Timeline index of the first pending sample.
    base: usize,
    hold: usize,
    keep_silence: usize,
    max_pending: usize,
    plan: ChunkPlan,
}

impl Default for Segmenter {
    fn default() -> Self {
        let ms = |v: usize| v * RATE as usize / 1000;
        Self {
            pending: Vec::new(),
            base: 0,
            hold: ms(1000),
            keep_silence: ms(2000),
            max_pending: ms(15_000),
            plan: ChunkPlan { max_span_ms: 10_000.0, max_chunk_ms: 10_000.0, ..ChunkPlan::default() },
        }
    }
}

impl Segmenter {
    pub fn push(&mut self, samples: &[f32]) {
        self.pending.extend_from_slice(samples);
    }

    /// Finished utterances; `final` (at Stop) also emits the one still spoken.
    pub fn take(&mut self, final_: bool) -> Vec<Utterance> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let audio = &self.pending;
        let chunks = pipeline::plan_speech_chunks(audio, RATE, &self.plan);
        let limit = if final_ { audio.len() } else { audio.len().saturating_sub(self.hold) };
        let mut out = Vec::new();
        let mut consumed = 0;
        for chunk in &chunks {
            if chunk.end > limit {
                break;
            }
            out.push(Utterance { start: self.base + chunk.start, end: self.base + chunk.end, audio: pipeline::assemble_chunk(audio, chunk, RATE, self.plan.bridge_ms) });
            consumed = chunk.end;
        }
        // Wall-to-wall speech plans as one chunk that never ends: cap the lag.
        if !final_ && out.is_empty() && audio.len() > self.max_pending {
            return self.take(true);
        }
        if final_ {
            consumed = audio.len();
        } else if chunks.is_empty() || (out.len() == chunks.len() && consumed < audio.len()) {
            // Nothing (more) to say yet: drop silence, keeping a short lead-in.
            consumed = consumed.max(audio.len().saturating_sub(self.keep_silence));
        }
        self.pending.drain(..consumed);
        self.base += consumed;
        out
    }
}

#[derive(Default)]
struct State {
    segmenter: Segmenter,
    queue: VecDeque<Utterance>,
    segments: Vec<Value>,
    /// listening | transcribing | finishing | stopped | failed
    status: &'static str,
    error: Option<String>,
    failures: u32,
    working: bool,
    /// Utterances to drain when Stop came (for progress).
    drain_total: usize,
}

pub struct Session {
    pub meeting_id: String,
    pub model: String,
    language: Option<String>,
    state: Mutex<State>,
    /// Stop took the last audio: no more pulling.
    feed_done: AtomicBool,
    cancelled: AtomicBool,
}

impl Session {
    fn snapshot(&self) -> Value {
        let s = lock(&self.state);
        json!({
            "meetingId": self.meeting_id,
            "model": self.model,
            "status": s.status,
            "segments": s.segments,
            "pending": s.queue.len() + usize::from(s.working),
            "error": s.error,
        })
    }

    fn feed(&self, bytes: &[u8], final_: bool) {
        let samples: Vec<f32> = bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect();
        let mut s = lock(&self.state);
        if matches!(s.status, "failed" | "stopped") {
            return;
        }
        s.segmenter.push(&samples);
        let found = s.segmenter.take(final_);
        s.queue.extend(found);
    }
}

fn now_ms() -> u64 {
    crate::recording::now_ms()
}

impl Core {
    /// Start the live session of a recording that was started with `live`.
    pub(crate) fn start_live(self: &Arc<Self>, meeting_id: String, model: String, language: Option<String>) {
        let session = Arc::new(Session {
            meeting_id: meeting_id.clone(),
            model,
            language,
            state: Mutex::new(State { status: "listening", ..Default::default() }),
            feed_done: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        });
        lock(&self.live_sessions).insert(meeting_id, session.clone());
        let core = self.clone();
        tokio::spawn(async move { core.run_live(session).await });
    }

    /// Whether a live session of `id` still has a transcript to deliver.
    pub(crate) fn live_pending(&self, id: &str) -> bool {
        lock(&self.live_sessions).get(id).is_some_and(|s| !s.cancelled.load(Ordering::SeqCst) && lock(&s.state).status != "failed")
    }

    /// Before the recorder stops: take its last audio, including the utterance
    /// still being spoken. Returns whether a transcript will follow.
    pub(crate) fn final_live_feed(&self, id: &str) -> bool {
        let Some(session) = lock(&self.live_sessions).get(id).cloned() else { return false };
        session.feed(&crate::recorder::live_take(), true);
        session.feed_done.store(true, Ordering::SeqCst);
        let mut s = lock(&session.state);
        if s.status != "failed" {
            s.drain_total = s.queue.len() + usize::from(s.working);
            s.status = if s.drain_total > 0 { "finishing" } else { "stopped" };
        }
        let follows = s.status != "failed" && !session.cancelled.load(Ordering::SeqCst);
        drop(s);
        self.emit("live.state", session.snapshot());
        follows
    }

    async fn run_live(self: Arc<Self>, session: Arc<Session>) {
        loop {
            if session.cancelled.load(Ordering::SeqCst) {
                break;
            }
            if !session.feed_done.load(Ordering::SeqCst) {
                // While paused the recorder keeps no live audio.
                session.feed(&crate::recorder::live_take(), false);
            }
            let next = {
                let mut s = lock(&session.state);
                let next = if s.status == "failed" { None } else { s.queue.pop_front() };
                s.working = next.is_some();
                if next.is_some() && s.status == "listening" {
                    s.status = "transcribing";
                }
                next
            };
            match next {
                Some(u) => self.transcribe_utterance(&session, u).await,
                None => {
                    let finished = session.feed_done.load(Ordering::SeqCst) || lock(&session.state).status == "failed";
                    if finished {
                        break;
                    }
                    {
                        let mut s = lock(&session.state);
                        if s.status == "transcribing" {
                            s.status = "listening";
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        self.finish_live(session).await;
    }

    async fn transcribe_utterance(&self, session: &Session, u: Utterance) {
        let pre = pipeline::preprocess(&u.audio);
        let result = if pre.empty {
            Ok(Vec::new())
        } else {
            crate::live::transcribe_samples(&self.engine, &self.ctx.user_id, pre.audio, session.model.clone(), session.language.clone()).await
        };
        if session.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let mut s = lock(&session.state);
        s.working = false;
        match result {
            Ok(segs) => {
                s.failures = 0;
                s.error = None;
                let text = segs.iter().map(|x| x.text.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ");
                if !text.is_empty() {
                    let i = s.segments.len();
                    let seg = json!({
                        "id": format!("{}-seg-{i}", session.meeting_id),
                        "meetingId": session.meeting_id,
                        "sequence": i,
                        "startMs": (u.start as f64 / RATE as f64 * 1000.0).round() as i64,
                        "endMs": (u.end as f64 / RATE as f64 * 1000.0).round() as i64,
                        "text": text,
                    });
                    s.segments.push(seg.clone());
                    drop(s);
                    self.emit("live.segment", seg);
                    return self.live_progress(session);
                }
            }
            Err(e) => {
                s.failures += 1;
                s.error = Some(e);
                if s.failures >= MAX_FAILURES {
                    s.status = "failed";
                    s.queue.clear();
                }
            }
        }
        drop(s);
        self.live_progress(session);
    }

    fn live_progress(&self, session: &Session) {
        let snap = session.snapshot();
        let (total, left) = {
            let s = lock(&session.state);
            (s.drain_total, s.queue.len() + usize::from(s.working))
        };
        if session.feed_done.load(Ordering::SeqCst) && total > 0 {
            let ratio = 1.0 - left as f64 / total as f64;
            self.emit("job.progress", json!({ "job": "live", "meetingId": session.meeting_id, "stage": "transcribing", "percent": (ratio * 100.0).round() }));
        }
        self.emit("live.state", snap);
    }

    /// Commit the live text, or leave the meeting untranscribed.
    async fn finish_live(self: &Arc<Self>, session: Arc<Session>) {
        let id = session.meeting_id.clone();
        let (segments, keep) = {
            let mut s = lock(&session.state);
            let keep = !session.cancelled.load(Ordering::SeqCst) && s.status != "failed" && !s.segments.is_empty();
            if s.status != "failed" {
                s.status = "stopped";
            }
            (s.segments.clone(), keep)
        };
        // Only once the recording stopped (a cancelled session can end earlier).
        while !session.feed_done.load(Ordering::SeqCst) && !session.cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let dir = self.ctx.user_dir.clone();
        let (mid, model) = (id.clone(), session.model.clone());
        let stopped = session.feed_done.load(Ordering::SeqCst);
        let _ = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut conn = db::open(&dir)?;
            if keep {
                let mut patch = Map::new();
                patch.insert("transcriptSource".into(), json!({ "kind": "live", "model": model, "createdAt": now_ms() }));
                patch.insert("transcriptionError".into(), Value::Null);
                db::commit_transcript(&mut conn, &mid, &segments, &Value::Object(patch)).map(|_| ())
            } else if stopped {
                let mut patch = Map::new();
                patch.insert("transcriptionStatus".into(), json!("not_started"));
                db::patch(&mut conn, "meetings", &mid, patch).map(|_| ())
            } else {
                Ok(())
            }
        })
        .await;
        lock(&self.live_sessions).remove(&id);
        self.emit("live.state", session.snapshot());
        if stopped {
            self.emit("job.progress", json!({ "job": "live", "meetingId": id, "stage": "done", "percent": 100 }));
            self.emit("meeting.changed", json!({ "id": id, "change": "updated" }));
            if keep {
                self.obsidian_later(&id, crate::obsidian::Trigger::Finished);
                self.mirror_later(id, "if-missing");
            }
        }
    }

    pub(crate) async fn live_methods(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = params["meetingId"].as_str().map(String::from);
        let session = {
            let sessions = lock(&self.live_sessions);
            match &id {
                Some(i) => sessions.get(i).cloned(),
                None => sessions.values().next().cloned(),
            }
        };
        match method {
            "live.status" => Ok(session.map(|s| s.snapshot()).unwrap_or(Value::Null)),
            "live.stop" => {
                // Stop transcribing; what was transcribed is dropped (the meeting stays untranscribed).
                if let Some(s) = session {
                    s.cancelled.store(true, Ordering::SeqCst);
                    {
                        let mut st = lock(&s.state);
                        st.queue.clear();
                        if st.status != "failed" {
                            st.status = "stopped";
                        }
                    }
                    crate::live::cancel(&self.engine, &self.ctx.user_id);
                    self.emit("live.state", s.snapshot());
                    return Ok(json!({ "stopped": true }));
                }
                Ok(json!({ "stopped": false }))
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f64) -> Vec<f32> {
        (0..(secs * RATE as f64) as usize)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                // Speech-like: a carrier with a syllable-rate envelope.
                (2.0 * std::f32::consts::PI * 220.0 * t).sin() * 0.3 * (0.5 + 0.5 * (2.0 * std::f32::consts::PI * 4.0 * t).sin())
            })
            .collect()
    }

    #[test]
    fn segments_after_a_pause_and_flushes_at_stop() {
        let mut seg = Segmenter::default();
        let mut audio = vec![0.0f32; RATE as usize];
        audio.extend(tone(2.0));
        audio.extend(vec![0.0f32; 2 * RATE as usize]);
        seg.push(&audio);
        let first = seg.take(false);
        assert_eq!(first.len(), 1, "an utterance followed by a pause is final");
        let u = &first[0];
        assert!(u.start <= RATE as usize + RATE as usize / 4 && u.end >= 3 * RATE as usize - RATE as usize / 4, "{}..{}", u.start, u.end);
        // Speech still going at Stop comes out with `final`.
        seg.push(&tone(1.5));
        assert!(seg.take(false).is_empty());
        let last = seg.take(true);
        assert_eq!(last.len(), 1);
        assert!(last[0].start >= 3 * RATE as usize);
        // Silence alone never builds up.
        seg.push(&vec![0.0f32; 20 * RATE as usize]);
        assert!(seg.take(false).is_empty());
        assert!(seg.pending.len() <= 2 * RATE as usize);
    }
}
