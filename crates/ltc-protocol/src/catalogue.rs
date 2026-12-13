//! Every method and event of the core API. The daemon refuses methods missing
//! here, `ltc` builds one subcommand per entry and `ltc schema` prints the lot,
//! so this table is the single contract for every client.
use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Param {
    pub name: &'static str,
    /// JSON type: `string`, `integer`, `number`, `boolean`, `object`, `array`, `any`.
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub required: bool,
    pub help: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Method {
    pub name: &'static str,
    pub summary: &'static str,
    pub params: &'static [Param],
    /// What `result` holds.
    pub result: &'static str,
    /// The request carries a binary part (e.g. audio).
    pub binary_in: bool,
    /// The response carries a binary part.
    pub binary_out: bool,
}

const fn p(name: &'static str, ty: &'static str, help: &'static str) -> Param {
    Param { name, ty, required: true, help }
}
const fn o(name: &'static str, ty: &'static str, help: &'static str) -> Param {
    Param { name, ty, required: false, help }
}
const fn m(name: &'static str, summary: &'static str, params: &'static [Param], result: &'static str) -> Method {
    Method { name, summary, params, result, binary_in: false, binary_out: false }
}

const STORE: Param = p("store", "string", "meetings | segments | kv");
const KEY: Param = p("key", "string", "the record's key (meeting id, segment id, kv name)");

pub static METHODS: &[Method] = &[
    // --- core ---------------------------------------------------------------
    m("core.hello", "Handshake: the core's name, version and protocol version.", &[], "{name, version, protocol}"),
    m("core.status", "What the core is doing: pid, uptime, data folder, busy work.", &[], "{version, pid, uptimeSecs, dataDir, modelsDir, busy}"),
    m("core.shutdown", "Stop the core. With whenIdle it refuses while recording or transcribing.", &[o("whenIdle", "boolean", "refuse while busy (default true)")], "null"),
    m("events.subscribe", "Turn this connection into an event stream (see `events`).", &[o("types", "array", "only these event types (prefixes like `meeting.` match a group)")], "null, then events"),
    // --- settings -----------------------------------------------------------
    m("settings.get", "Every stored setting, or one.", &[o("key", "string", "one setting")], "object | value"),
    m("settings.set", "Store one setting; null deletes it.", &[p("key", "string", "setting name"), p("value", "any", "JSON value; null = delete")], "null"),
    // --- meetings -----------------------------------------------------------
    m("meetings.list", "Meetings, newest first.", &[o("limit", "integer", "at most this many"), o("query", "string", "title contains (case-insensitive)")], "Meeting[]"),
    m("meetings.get", "One meeting with its transcript segments.", &[p("id", "string", "meeting id")], "{meeting, segments}"),
    m("meetings.search", "Full-text search over transcript segments.", &[p("query", "string", "words to find"), o("limit", "integer", "at most this many hits")], "{meetingId, title, startMs, text}[]"),
    m("meetings.rename", "Rename a meeting.", &[p("id", "string", "meeting id"), p("title", "string", "new title")], "null"),
    m("meetings.delete", "Delete a meeting: record, transcript and every recording file.", &[p("id", "string", "meeting id")], "null"),
    // --- raw store (the UI's storage contract while screens move to the core) -
    m("db.get", "One record.", &[STORE, KEY], "record | null"),
    m("db.getAll", "Every record of a store.", &[STORE], "record[]"),
    m("db.getByIndex", "Records by an index (segments: meetingId).", &[STORE, p("index", "string", "index name (segments: meetingId)"), p("key", "string", "index value")], "record[]"),
    m("db.put", "Insert or replace a record.", &[STORE, p("value", "object", "the record")], "null"),
    m("db.delete", "Delete a record.", &[STORE, KEY], "null"),
    m("db.putIfExists", "Replace a record only if it still exists.", &[STORE, p("value", "object", "the record")], "boolean"),
    m("db.patch", "Merge fields into a record (no-op if it is gone).", &[STORE, KEY, p("patch", "object", "fields to set")], "boolean"),
    m("db.putIfUnchanged", "Compare-and-swap a record.", &[STORE, p("value", "object", "new record"), p("expected", "any", "record as last read")], "boolean"),
    m("db.commitTranscript", "Replace a meeting's segments and patch the meeting, atomically.", &[p("meetingId", "string", "meeting id"), p("segments", "array", "TranscriptSegment[]"), p("patch", "object", "meeting fields")], "boolean"),
    m("db.setSegmentSpeakers", "Set the speaker of segments by index.", &[p("meetingId", "string", "meeting id"), p("speakers", "object", "{index: speaker}")], "boolean"),
    m("db.deleteMeeting", "Delete a meeting record and its segments (not its audio).", &[p("id", "string", "meeting id")], "null"),
    // --- recordings ---------------------------------------------------------
    m("recordings.writeChunk", "Store one recorded chunk.", &[p("request", "object", "{meetingId, track, name, dataBase64}")], "null"),
    m("recordings.writeMeta", "Store a recording's meta.json.", &[p("meetingId", "string", "meeting id"), p("meta", "string", "JSON text")], "null"),
    m("recordings.readMeta", "A recording's meta.json.", &[p("meetingId", "string", "meeting id")], "string | null"),
    m("recordings.list", "Tracks and chunk names of a recording.", &[p("meetingId", "string", "meeting id")], "{track, chunks}[]"),
    Method { binary_out: true, ..m("recordings.read", "A track's audio: every chunk, concatenated.", &[p("meetingId", "string", "meeting id"), o("track", "string", "track ('' = the single track)")], "{bytes}") },
    m("recordings.delete", "Delete a recording's files.", &[p("meetingId", "string", "meeting id")], "null"),
    // --- models + ASR -------------------------------------------------------
    m("models.status", "Transcription backend, acceleration and the recommended model.", &[], "NativeAsrStatus"),
    m("models.list", "Installed models.", &[], "NativeModel[]"),
    m("models.download", "Download a model (blocks until done; watch `model.download` events).", &[p("name", "string", "model name, e.g. large-v3-turbo-q5_0")], "null"),
    m("models.progress", "Download progress of a model.", &[p("name", "string", "model name")], "{received, total, done}"),
    m("asr.transcribe", "Transcribe prepared 16 kHz mono WAV audio (base64).", &[p("request", "object", "TranscribeRequest {audio, model?, language?, …}")], "NativeSegment[]"),
    m("asr.cancel", "Cancel the running transcription.", &[], "null"),
    m("live.transcribe", "Transcribe one live utterance.", &[p("request", "object", "{audio, sampleRate, model, language?}")], "NativeSegment[]"),
    m("live.cancel", "Cancel live transcription.", &[], "null"),
    // --- speakers -----------------------------------------------------------
    m("diarize.status", "Whether speaker detection is installed.", &[], "{available, …}"),
    Method { binary_in: true, ..m("diarize.run", "Detect speakers in 16 kHz mono WAV (binary part).", &[o("speakers", "integer", "number of speakers if known")], "diarizer output text") },
    m("diarize.progress", "Speaker detection progress.", &[], "{…}"),
    m("diarize.cancel", "Cancel speaker detection.", &[], "null"),
    // --- calendar -----------------------------------------------------------
    m("calendar.test", "Check calendar credentials (creates nothing).", &[p("request", "object", "CalendarTestRequest")], "{ok, message}"),
    m("calendar.send", "Send one calendar request (create an event or list a range).", &[p("request", "object", "CalendarCreateRequest")], "{status, body}"),
    m("calendar.probe", "One discovery request against a calendar server.", &[p("request", "object", "ProbeRequest")], "ProbeResponse"),
];

/// Events a subscriber can receive. Each has `type` plus the fields listed.
pub static EVENTS: &[(&str, &str)] = &[
    ("core.started", "{version}: sent first on every subscription"),
    ("core.stopping", "{}: the core is shutting down"),
    ("meeting.changed", "{id, change: created|updated|deleted|transcript}"),
    ("settings.changed", "{key}"),
    ("model.download", "{name, received, total, done}"),
    ("job.progress", "{job: transcription|diarize|live, meetingId?, stage, percent?}"),
];

pub fn method(name: &str) -> Option<&'static Method> {
    METHODS.iter().find(|m| m.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_namespaced() {
        let mut seen = std::collections::HashSet::new();
        for m in METHODS {
            assert!(seen.insert(m.name), "duplicate {}", m.name);
            assert!(m.name.contains('.'), "{} needs a namespace", m.name);
            let mut params = std::collections::HashSet::new();
            for p in m.params {
                assert!(params.insert(p.name), "{} repeats {}", m.name, p.name);
            }
        }
    }
}
