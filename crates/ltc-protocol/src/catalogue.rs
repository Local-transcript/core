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
    m("core.shutdown", "Stop the core. With whenIdle it refuses while recording (also while Stop saves it) or transcribing.", &[o("whenIdle", "boolean", "refuse while busy (default true)")], "null"),
    m("events.subscribe", "Turn this connection into an event stream (see `events`).", &[o("types", "array", "only these event types (prefixes like `meeting.` match a group)")], "null, then events"),
    // --- settings -----------------------------------------------------------
    m("settings.get", "Every stored setting, or one.", &[o("key", "string", "one setting"), o("withState", "boolean", "without key: {values, readable, message}, readable false while a save would be refused")], "object | value"),
    m("settings.set", "Store one setting; null deletes it.", &[p("key", "string", "setting name"), p("value", "any", "JSON value; null = delete")], "null"),
    // --- meetings -----------------------------------------------------------
    m("meetings.list", "Meetings, newest first.", &[o("limit", "integer", "at most this many"), o("query", "string", "title contains (case-insensitive)")], "Meeting[]"),
    m("meetings.get", "One meeting with its transcript segments.", &[p("id", "string", "meeting id")], "{meeting, segments}"),
    m("meetings.search", "Full-text search over transcript segments.", &[p("query", "string", "words to find"), o("limit", "integer", "at most this many hits")], "{meetingId, title, startMs, text}[]"),
    m("meetings.rename", "Rename a meeting.", &[p("id", "string", "meeting id"), p("title", "string", "new title")], "null"),
    m("meetings.delete", "Delete a meeting: record, transcript and every recording file. Refused (RECORDING_ACTIVE) while the meeting is being recorded.", &[p("id", "string", "meeting id")], "null"),
    // --- raw store (the UI's storage contract while screens move to the core) -
    m("db.get", "One record.", &[STORE, KEY], "record | null"),
    m("db.getAll", "Every record of a store.", &[STORE], "record[]"),
    m("db.getByIndex", "Records by an index (segments: meetingId).", &[STORE, p("index", "string", "index name (segments: meetingId)"), p("key", "string", "index value")], "record[]"),
    m("db.put", "Insert or replace a record.", &[STORE, p("value", "object", "the record")], "null"),
    m("db.delete", "Delete a record. A meeting that is being recorded is refused (RECORDING_ACTIVE).", &[STORE, KEY], "null"),
    m("db.putIfExists", "Replace a record only if it still exists.", &[STORE, p("value", "object", "the record")], "boolean"),
    m("db.patch", "Merge fields into a record (no-op if it is gone).", &[STORE, KEY, p("patch", "object", "fields to set")], "boolean"),
    m("db.putIfUnchanged", "Compare-and-swap a record.", &[STORE, p("value", "object", "new record"), p("expected", "any", "record as last read")], "boolean"),
    m("db.commitTranscript", "Replace a meeting's segments and patch the meeting, atomically.", &[p("meetingId", "string", "meeting id"), p("segments", "array", "TranscriptSegment[]"), p("patch", "object", "meeting fields")], "boolean"),
    m("db.setSegmentSpeakers", "Set the speaker of segments by index.", &[p("meetingId", "string", "meeting id"), p("speakers", "object", "{index: speaker}")], "boolean"),
    m("db.deleteMeeting", "Delete a meeting record and its segments (not its audio). Refused (RECORDING_ACTIVE) while the meeting is being recorded.", &[p("id", "string", "meeting id")], "null"),
    // --- recordings ---------------------------------------------------------
    m("recordings.writeChunk", "Store one recorded chunk.", &[p("request", "object", "{meetingId, track, name, dataBase64}")], "null"),
    m("recordings.writeMeta", "Store a recording's meta.json.", &[p("meetingId", "string", "meeting id"), p("meta", "string", "JSON text")], "null"),
    m("recordings.readMeta", "A recording's meta.json.", &[p("meetingId", "string", "meeting id")], "string | null"),
    m("recordings.list", "Tracks and chunk names of a recording.", &[p("meetingId", "string", "meeting id")], "{track, chunks}[]"),
    Method { binary_out: true, ..m("recordings.read", "A track's audio: every chunk, concatenated.", &[p("meetingId", "string", "meeting id"), o("track", "string", "track ('' = the single track)")], "{bytes}") },
    m("recordings.delete", "Delete a recording's files. Refused (RECORDING_ACTIVE) while the meeting is being recorded.", &[p("meetingId", "string", "meeting id")], "null"),
    // --- recording (native capture in the core) -----------------------------
    m("recording.devices", "Microphones and outputs the recorder can use.", &[], "{host, inputs, outputs, systemAudio}"),
    m(
        "recording.start",
        "Create a meeting and start recording it. One recording at a time.",
        &[
            p("mode", "string", "speaker (microphone) | device (system sound) | dual (both, mixed)"),
            o("title", "string", "meeting title (default: Meeting <date time>)"),
            o("microphone", "string", "microphone id or name (default: the system's)"),
            o("output", "string", "output to record system sound from (default: the system's)"),
            o("live", "boolean", "transcribe while recording; at Stop the live text becomes the transcript (`live.status`, events live.segment/live.state)"),
            o("liveModel", "string", "live model (default: setting live-transcription-model, else base)"),
            o("language", "string", "live language (default: the transcription language)"),
            o("agenda", "object", "MeetingAgenda {items, updatedAt}"),
            o("mirrorPath", "string", "also append the audio to this file while recording"),
            o("meetingId", "string", "record into this meeting (a client that keeps its own record); default: a new one"),
            o("startedAt", "integer", "start time in ms (default: now)"),
        ],
        "{meetingId, mimeType, inputs}",
    ),
    m("recording.pause", "Pause the running recording.", &[], "null"),
    m("recording.resume", "Resume the paused recording.", &[], "null"),
    m("recording.status", "State, elapsed time, levels and errors of the recording. State is stopping (with the meeting id) while Stop saves it.", &[o("diagnostics", "boolean", "include audio diagnostics")], "RecorderStatus"),
    m("recording.retry", "Write chunks held after a storage error again.", &[], "boolean (true = nothing held)"),
    Method { binary_out: true, ..m("recording.liveTake", "Audio recorded since the last call: 16 kHz mono s16le.", &[], "{bytes}") },
    m("recording.stop", "Stop and save the recording; the meeting gets its duration and diagnostics.", &[], "{meetingId, mimeType, durationMs, chunkCount, unsavedChunks, mirrorOk, diagnostics}"),
    m("recording.monitorStart", "Show input levels without recording (replaces a running monitor).", &[p("inputs", "array", "[{role: microphone|device, device?}]")], "integer (inputs opened)"),
    m("recording.monitorPoll", "Peak level (0..1) of each monitored input since the last poll.", &[], "number[]"),
    m("recording.monitorStop", "Release the monitored inputs.", &[], "null"),
    Method { binary_in: true, binary_out: true, ..m("audio.decode", "Decode Ogg Opus (binary part) to mono s16le PCM.", &[o("rate", "integer", "8000 | 12000 | 16000 (default) | 24000 | 48000")], "{bytes}") },
    Method { binary_out: true, ..m("audio.pcm", "A meeting's recording decoded to mono s16le PCM (Ogg Opus recordings).", &[p("meetingId", "string", "meeting id"), o("rate", "integer", "8000 | 12000 | 16000 (default) | 24000 | 48000")], "{bytes, sampleRate}") },
    // --- notetaker (Mind Flow: dedicated voice capture & comprehensive transcript)
    m("notetaker.status", "Active Mind Flow capture (if any) and session ids currently transcribing or preparing.", &[], "{active: {id, title, phase, mode, startedAt, elapsedMs, levels} | null, processingIds: string[]}"),
    m(
        "notetaker.start",
        "Start a Mind Flow recording. Refused with BUSY while a meeting or another Mind Flow is recording.",
        &[
            o("mode", "string", "speaker (default, microphone) | device | dual"),
            o("title", "string", "session title (default: Mind Flow YYYY-MM-DD HH:MM)"),
            o("microphone", "string", "microphone id or name"),
            o("output", "string", "output to record system sound from"),
        ],
        "{id, title, phase, inputs}",
    ),
    m("notetaker.stop", "Stop the active Mind Flow recording and transcribe + prepare it in the background.", &[], "{id, phase, durationMs}"),
    m(
        "notetaker.toggle",
        "Atomically start Mind Flow when idle, or stop it when recording/paused. Refused with BUSY while a meeting is recording.",
        &[
            o("mode", "string", "speaker (default) | device | dual"),
            o("title", "string", "session title when starting"),
            o("microphone", "string", "microphone id or name"),
            o("output", "string", "output to record system sound from"),
        ],
        "{action: started|stopped, id, phase, title?, inputs?, durationMs?}",
    ),
    m("notetaker.pause", "Pause the running Mind Flow recording.", &[], "null"),
    m("notetaker.resume", "Resume the paused Mind Flow recording.", &[], "null"),
    m("notetaker.list", "Mind Flow sessions, newest first.", &[o("limit", "integer", "at most this many"), o("query", "string", "match title, transcript markdown or segments (case-insensitive)")], "NotetakerNote[]"),
    m("notetaker.get", "One Mind Flow session with its raw transcript segments.", &[p("id", "string", "session id")], "{note, segments}"),
    m("notetaker.rename", "Rename a Mind Flow session.", &[p("id", "string", "session id"), p("title", "string", "new title")], "null"),
    m("notetaker.prepare", "Re-run transcription (if needed) and comprehensive transcript preparation in the background.", &[p("id", "string", "session id"), o("fallback", "boolean", "skip LLM and use clean paragraph formatting")], "{id, phase}"),
    m("notetaker.exportObsidian", "Export a Mind Flow session to the configured Obsidian vault.", &[p("id", "string", "session id")], "{path: string | null, status: written|side-copy|unchanged|off}"),
    m("notetaker.delete", "Delete a Mind Flow session, its segments and its audio. Refused (RECORDING_ACTIVE) while active or processing.", &[p("id", "string", "session id")], "null"),
    // --- transcription (whole meetings, in the core) -------------------------
    m(
        "transcription.start",
        "Transcribe a finished meeting: decode, preprocess, chunk, run the CLI, commit. Runs are queued one at a time.",
        &[
            p("meetingId", "string", "meeting id"),
            o("model", "string", "model name (default: setting transcription.model, else the best installed)"),
            o("language", "string", "auto | en | … (default: setting transcription.language)"),
            o("wait", "boolean", "answer when done instead of at once (watch `job.progress` otherwise)"),
        ],
        "{meetingId, started} | {meetingId, segments} with wait",
    ),
    m("transcription.cancel", "Cancel a meeting's transcription; the previous status comes back.", &[p("meetingId", "string", "meeting id")], "null"),
    // --- summaries ----------------------------------------------------------
    m(
        "summary.run",
        "Summarize a transcribed meeting with the AI assistant from settings `llm-config` (sends the transcript to that endpoint; logged as `network.request`). Saves it as the meeting's summary.",
        &[p("meetingId", "string", "meeting id"), o("config", "object", "use this LlmConfig instead of the saved one")],
        "{text, keyPoints, actionItems, decisions?, openQuestions?, model, createdAt, sessionId?, sessionProvider?}",
    ),
    m(
        "summary.text",
        "Summarize a given transcript without saving anything (previews).",
        &[p("transcript", "string", "transcript Markdown"), o("title", "string", "meeting title"), o("config", "object", "LlmConfig (default: the saved one)")],
        "{summary, keyPoints, actionItems, decisions?, openQuestions?, sessionId?, sessionProvider?}",
    ),
    m("summary.test", "Check the AI assistant connection (a one-word prompt for HTTP presets, or version and model list for local CLI agents).", &[o("config", "object", "LlmConfig to test (default: the saved one)")], "{models}"),
    m(
        "summary.agents",
        "Whether local CLI agents (OpenCode, Claude Code, Antigravity, Codex) are installed (versions, models).",
        &[o("agent", "string", "probe only this agent: opencode | claude | antigravity | codex")],
        "{opencode?, claude?, antigravity?, codex?}",
    ),
    // --- export + meeting folders ------------------------------------------
    Method {
        name: "export.meeting",
        summary: "A meeting as a file: txt | md | json (transcript, agenda, speaker names) | agenda (Markdown) | audio (the recording's bytes).",
        params: &[p("meetingId", "string", "meeting id"), o("format", "string", "txt | md | json | agenda | audio (default md)")],
        result: "{bytes} + the file as the binary part",
        binary_in: false,
        binary_out: true,
    },
    m("mirror.dir", "The meeting-folders root (setting `storage-dir`, else Documents/Local Transcribe) and whether copying is on (`desktop-save-to-disk`).", &[], "{path, enabled}"),
    m(
        "mirror.meeting",
        "Copy a meeting to its folder now (the core also does it after Stop and after each transcription).",
        &[p("meetingId", "string", "meeting id"), o("audio", "string", "if-missing (default) | copy | skip"), o("force", "boolean", "even when copying is off")],
        "{written: [paths]}",
    ),
    m(
        "mirror.writeFile",
        "Write (or append to) a file inside the meeting folders.",
        &[p("relativePath", "string", "path under the meeting-folders root (no .., not absolute)"), p("dataBase64", "string", "file bytes"), o("append", "boolean", "append instead of replacing")],
        "absolute path written",
    ),
    m("mirror.fileSize", "Size of a file inside the meeting folders (null when missing).", &[p("relativePath", "string", "path under the root")], "integer | null"),
    m(
        "mirror.setDir",
        "Use another folder for the meeting folders (empty = the default); with moveFiles the existing ones move there (never overwriting).",
        &[p("path", "string", "absolute folder, or empty"), o("moveFiles", "boolean", "move the existing meeting folders")],
        "{path}",
    ),
    // --- GitLab team sharing (setting `gitlab-config`: url, project, token, target, branch, labels, …)
    m("gitlab.config", "The saved GitLab settings (the token masked) and what is missing.", &[], "GitlabConfig & {problem}"),
    m("gitlab.test", "Check the token and that the project is reachable.", &[o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")], "{username, project}"),
    m(
        "gitlab.upload",
        "Upload a meeting's transcript, summary or agenda (wiki page / issue / repository file per `target`); recorded on the meeting.",
        &[p("meetingId", "string", "meeting id"), o("what", "string", "transcript (default) | summary | agenda | wikiSummary"), o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")],
        "{url, target}",
    ),
    m(
        "gitlab.issues",
        "One issue per summary action item (owner assigned when one member matches, due date when it is a date); recorded on the meeting.",
        &[
            p("meetingId", "string", "meeting id"),
            o("items", "string[]", "action item lines (default: those without an issue)"),
            o("project", "string", "another project path"),
            o("overrides", "object", "per item line: {title?, assigneeId?, labels?}"),
            o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`"),
        ],
        "{created: [{item, url, iid?, assignee?, project}], error: string | null}",
    ),
    m("gitlab.projects", "Projects for the pickers.", &[o("search", "string", "filter"), o("groupId", "integer", "only this group's"), o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")], "[{id, path, name, webUrl}]"),
    m("gitlab.groups", "Groups for the pickers.", &[o("search", "string", "filter"), o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")], "[{id, path, name}]"),
    m("gitlab.people", "Members of a project or group, with public e-mails.", &[o("project", "string", "project path"), o("groupId", "integer", "group id"), o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")], "[{id, username, name, email?}]"),
    m("gitlab.members", "Project members (assignee picker).", &[o("project", "string", "project path"), o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")], "[{id, username, name}]"),
    m("gitlab.labels", "Project labels.", &[o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")], "string[]"),
    m("gitlab.issueStates", "Open/closed state of issues.", &[p("iids", "integer[]", "issue numbers"), o("project", "string", "project path"), o("config", "object", "GitlabConfig fields over the saved setting `gitlab-config`")], "{iid: opened | closed}"),
    // --- host --------------------------------------------------------------
    m("audio.soundLogStart", "Start the sound-server log (Linux; also automatic while the core records).", &[], "AudioSnapshot | null"),
    m("audio.soundLogPeek", "The sound-server log so far (or of the recording that just stopped).", &[], "AudioDiagLog | null"),
    m("audio.soundLogStop", "Stop the sound-server log and return it.", &[], "AudioDiagLog | null"),
    m("power.keepAwake", "Keep the computer awake (also automatic while recording with recording-prefs keepAwake).", &[p("on", "boolean", "on or off")], "boolean"),
    m("storage.usage", "Bytes used by audio, models and the meeting folders, and free space.", &[], "{audioBytes, modelBytes, textBytes, freeBytes, folder, dataFolder}"),
    m("calendar.thunderbird", "Thunderbird profiles' calendar and mail-server lines (calendar auto-detection; no passwords).", &[], "[{profile, lines}]"),
    m(
        "retention.apply",
        "Apply the keep-audio setting (30d | exported | always) now: remove audio of transcribed meetings, keep transcripts. The core also runs it at start and daily.",
        &[o("dryRun", "boolean", "only list the meetings it would touch")],
        "{meetingIds}",
    ),
    // --- agent chat (the user's own AI agent; no meetings, no tools) ---------
    m("agent.status", "The agents found on this computer and which one is connected. Sends nothing.", &[], "{connected: agentId | null, agents: [{id, name, found, version, usable, problem: null | not-found | too-old | error, help, helpUrl, destination, notice}], actions: [group], switches: {look: true | false | null (not yet allowed)}}"),
    m("agent.connect", "Connect an agent (off by default). Messages sent afterwards go where its `notice` says.", &[o("agent", "string", "agent id (default claude-code)")], "as agent.status"),
    m("agent.disconnect", "Disconnect the agent: a running reply stops, the chats stay.", &[], "as agent.status"),
    m("agent.chats", "Chats with the agent, newest first.", &[], "[{id, title, createdAt, updatedAt, running}]"),
    m("agent.chat", "One chat, with the reply text received so far.", &[p("chatId", "string", "chat id")], "{id, title, createdAt, updatedAt, running, messages: [{id, role: user | agent, text, at, state: streaming | done | stopped | failed, error, actions?: [Action]}]} with Action = {id, at, group: look, name: set | use | save | get | list | unavailable, status: done | refused | off | failed | undone, text, undoable, change?}"),
    m(
        "agent.send",
        "Send a message to the connected agent (logged as `network.request`, without the text). Answers at once; the reply arrives in `agent.delta` events and `agent.chat`. One reply at a time.",
        &[p("text", "string", "the message"), o("chatId", "string", "continue this chat (none = a new chat)"), o("can", "array", "action groups this app can show, e.g. [\"look\"]; without it the reply is text only")],
        "{chatId, messageId, replyId}",
    ),
    m("agent.setSwitch", "Allow or forbid a group of actions. The first `on` also records that the notice for it was accepted.", &[p("group", "string", "look"), p("on", "boolean", "allow")], "as agent.status"),
    m("agent.stop", "Stop a chat's running reply.", &[p("chatId", "string", "chat id")], "{stopped}"),
    m("agent.delete", "Delete a chat, and the agent's own copy of it if it can.", &[p("chatId", "string", "chat id")], "{deleted, agentCopyDeleted, note}"),
    // --- the look of the app (data only; one check, one history) -------------
    m("notes.get", "The owner's notes of a meeting. `version` is 0 until the first save. `view` is the notes as shown: your lines, with the AI's points placed after the line they belong to (an AI point whose line is gone goes to the end); `index` points into `enhanced.blocks`.", &[p("meetingId", "string", "meeting id")], "{text, version, updatedAt, enhanced?, view: [{kind: owner|ai, text, removed?, index?, orphan?}]}"),
    m("notes.save", "Save the notes text (at most 120000 characters). `baseVersion` must be the version you last read, else the save is refused with code 4 (NOTES_CONFLICT) and the error's `data` holds the current `{text, version}`. Of two saves on the same version exactly one wins. Works while recording; a deleted meeting is not brought back (`{version: 0, deleted: true}`).", &[p("meetingId", "string", "meeting id"), p("text", "string", "the notes"), p("baseVersion", "integer", "the version you last read (0 for none)")], "{version} or {version: 0, deleted: true}"),
    m("notes.enhance", "Fill in notes: the AI assistant (setting `llm-config`, as for summary.run) reads your notes and the transcript and adds points you missed. Your own lines are never changed: the AI only says which of your lines each addition follows, and the core places them. Nothing to add: saved with `nothing: true`. Refused with code 5 (NOTES_CHANGED) when the reply cannot be used (nothing saved), with code 4 (NOTES_CONFLICT) when your notes changed meanwhile, with BUSY when one is already running for the meeting. FAILED when no AI is set up, there is no transcript, the meeting is too long (notes + transcript over 120000 characters; nothing is sent) or it was deleted. Counts as busy. An outside AI is noted in Network activity once per call (\"Your notes and full transcript (N lines)\"). Does not change `version`.", &[p("meetingId", "string", "meeting id"), o("config", "object", "AI settings to use instead of `llm-config`")], "{blocks, model, createdAt, basedOnVersion, destination, version, nothing?, view}"),
    m("notes.setBlock", "Remove or restore one AI point (`enhanced.blocks[index]`, never an owner line). `createdAt` must be the `enhanced.createdAt` you read, else code 4 (NOTES_CONFLICT) and you reload. Does not change the notes `version`; emits `meeting.notes` with the same version.", &[p("meetingId", "string", "meeting id"), p("index", "integer", "index into enhanced.blocks"), p("removed", "boolean", "true to remove, false to restore"), p("createdAt", "integer", "enhanced.createdAt you read")], "{blocks, model, createdAt, basedOnVersion, destination, version, view}"),
    m("obsidian.setVault", "Pick the Obsidian vault folder (setting `obsidian-config` `vaultDir`). It must exist and be writable; it is never created. `isVault` is true when it has a `.obsidian` folder.", &[p("path", "string", "absolute folder path")], "{path, writable, isVault}"),
    m("obsidian.write", "Write the meeting's note into the vault now (`<vaultDir>/<subfolder>/<date time> <title>.md`). `unchanged`: nothing to write; `side-copy`: the note was edited by hand, so the new text went to `<name> (app copy).md`; `off`: the setting is off or no folder is set.", &[p("meetingId", "string", "meeting id")], "{path, status: written|side-copy|off|unchanged}"),
    m("look.get", "The look in use. `rev` only goes up. `name`/`id` when it is a ready-made or saved look; `fallback` when a newer version's look cannot be shown and the standard one is. `unread` (true) while the stored look, or the older settings it comes from, cannot be read: `look` is then the standard one, nothing is stored and changes are refused.", &[], "{look: Look, name?, id?, rev, fallback?, unread?}"),
    m("look.set", "Change the look. `changes` is shaped like a look ({corners, colors: {page}, shadow: {depth}, fonts: {text}, base, …}); all or nothing. Refused when a value is out of range or text would be hard to read.", &[p("changes", "object", "the fields to change"), o("partial", "boolean", "keep the other fields (default true); false: the others become standard")], "{look, rev, changed: [dark|light|colours|corners|frames|shadow|spacing|capitals|dots|motion|fonts]}"),
    m("look.undo", "Back to the look before the newest change (20 kept).", &[o("change", "integer", "refuse unless this is still the newest change (an action's `change`)")], "{look, name?, id?, rev}"),
    m("look.list", "The ready-made looks (standard first) and your own.", &[], "[{id, name, readyMade, look: Look}]"),
    m("look.use", "Use a ready-made or saved look (`standard` = the original).", &[p("id", "string", "from look.list")], "{look, name, id, rev, changed}"),
    m("look.save", "Save the look in use under a name (at most 50).", &[p("name", "string", "1 to 40 characters"), o("replace", "boolean", "overwrite your own look of that name")], "{id, name, rev}"),
    m("look.rename", "Rename one of your looks.", &[p("id", "string", "look id"), p("name", "string", "new name")], "{id, name, rev}"),
    m("look.delete", "Delete one of your looks; the screen stays as it is.", &[p("id", "string", "look id")], "{rev}"),
    // --- migration from the desktop app -------------------------------------
    m("migrate.scan", "What the desktop app (io.localtranscribe.app) left that the core can import: native recordings, settings.", &[], "{found, dataDir, configDir, recordings, settingsKeys, importedAt}"),
    m(
        "migrate.importFiles",
        "Copy the desktop app's native recordings and settings into the core (the old app is not changed). Meetings and transcripts come from its webview, pushed with db.*.",
        &[],
        "{recordingsCopied, recordingsSkipped, settingsImported, importedAt}",
    ),
    // --- models + ASR -------------------------------------------------------
    m("models.status", "Transcription backend, acceleration and the recommended model.", &[], "NativeAsrStatus"),
    m("models.list", "The model catalogue: every known model with `installed`, size and accuracy.", &[], "NativeModel[]"),
    m("models.download", "Download a model (blocks until done; watch `model.download` events).", &[p("name", "string", "model name, e.g. large-v3-turbo-q5_0")], "null"),
    m("models.progress", "Download progress of a model.", &[p("name", "string", "model name")], "{received, total, done}"),
    m("asr.transcribe", "Transcribe prepared 16 kHz mono WAV audio (base64).", &[p("request", "object", "TranscribeRequest {audio, model?, language?, …}")], "NativeSegment[]"),
    m("asr.cancel", "Cancel the running transcription.", &[], "null"),
    m(
        "live.status",
        "The live transcription of the running recording (or of `meetingId` while it drains after Stop); null when none.",
        &[o("meetingId", "string", "meeting id")],
        "{meetingId, model, status: listening|transcribing|finishing|stopped|failed, segments, pending, error} | null",
    ),
    m("live.stop", "Stop live transcription (the meeting stays untranscribed; the recording goes on).", &[o("meetingId", "string", "meeting id")], "{stopped}"),
    m("live.transcribe", "Transcribe one live utterance.", &[p("request", "object", "{audio, sampleRate, model, language?}")], "NativeSegment[]"),
    m("live.cancel", "Cancel live transcription.", &[], "null"),
    // --- speakers -----------------------------------------------------------
    m("diarize.status", "Whether speaker detection is installed.", &[], "{available, …}"),
    Method { binary_in: true, ..m("diarize.run", "Detect speakers in 16 kHz mono WAV (binary part).", &[o("speakers", "integer", "number of speakers if known")], "diarizer output text") },
    m("diarize.progress", "Speaker detection progress.", &[], "{…}"),
    m("diarize.cancel", "Cancel speaker detection.", &[], "null"),
    // --- calendar -----------------------------------------------------------
    m("calendar.config", "The active (or `provider`'s) calendar config, secrets masked, and what is missing.", &[o("provider", "string", "caldav | graph | ews | google")], "CalendarConfig & {problem}"),
    m(
        "calendar.draft",
        "The event draft for a summary action item (`item`, its line) or for the whole summary.",
        &[p("meetingId", "string", "meeting id"), o("item", "string", "action item line")],
        "{title, startIso, endIso, description, location, attendees?}",
    ),
    m(
        "calendar.createEvent",
        "Create an event on the configured calendar (the given draft, else the draft for `item` / the summary); recorded on the meeting.",
        &[
            p("meetingId", "string", "meeting id"),
            o("draft", "object", "{title, startIso, endIso, description, location, attendees?} (local times)"),
            o("item", "string", "the action item line it schedules"),
            o("calendarUrl", "string", "CalDAV: another calendar of the account"),
            o("timeZone", "string", "IANA zone for Graph or Google (default: the system's)"),
            o("config", "object", "CalendarConfig fields over the saved one (setting `calendar-config`)"),
        ],
        "{provider, record}",
    ),
    m(
        "calendar.list",
        "The calendar server's events in [start, end), as the server sent them (CalDAV multistatus / Graph JSON / EWS XML / Google JSON).",
        &[p("start", "integer", "ms since the epoch"), p("end", "integer", "ms since the epoch"), o("config", "object", "CalendarConfig fields over the saved one (setting `calendar-config`)")],
        "{provider, raw}",
    ),
    m("calendar.test", "Check calendar credentials (creates nothing).", &[p("request", "object", "CalendarTestRequest")], "{ok, message} | {ok, summary}"),
    m("calendar.send", "Send one calendar request (create an event or list a range).", &[p("request", "object", "CalendarCreateRequest")], "{status, body}"),
    m("calendar.probe", "One discovery request against a calendar server.", &[p("request", "object", "ProbeRequest")], "ProbeResponse"),
    // --- Google OAuth + Gmail -----------------------------------------------
    m("google.status", "Google account connection state (tokens are never returned).", &[], "GoogleStatus"),
    m("google.setClient", "Save the Google OAuth desktop client ID and optional client secret.", &[p("clientId", "string", "OAuth 2.0 client ID"), o("clientSecret", "string", "optional OAuth 2.0 client secret")], "GoogleStatus"),
    m("google.authStart", "Start a loopback OAuth 2.0 + PKCE sign-in flow with Google.", &[o("scopes", "array", "calendar | gmail (default: both)")], "{authUrl, state}"),
    m("google.authCancel", "Cancel an in-progress Google sign-in flow.", &[], "{cancelled}"),
    m("google.disconnect", "Disconnect the Google account and optionally revoke its token.", &[o("revoke", "boolean", "revoke the token at Google (default true)")], "GoogleStatus"),
    m("gmail.draft", "Build a default plain-text email draft for a meeting.", &[p("meetingId", "string", "meeting id")], "{to, cc, subject, body}"),
    m(
        "gmail.createDraft",
        "Create a draft in Gmail for a meeting and record it on the meeting.",
        &[
            p("meetingId", "string", "meeting id"),
            o("draft", "object", "{to, cc?, subject, body}"),
            o("to", "array", "recipient emails"),
            o("cc", "array", "CC emails"),
            o("subject", "string", "email subject"),
            o("body", "string", "plain-text body"),
        ],
        "{record: GmailMessageRecord}",
    ),
    m(
        "gmail.send",
        "Send an email via Gmail for a meeting and record it on the meeting.",
        &[
            p("meetingId", "string", "meeting id"),
            o("draft", "object", "{to, cc?, subject, body}"),
            o("to", "array", "recipient emails (required here or in draft)"),
            o("cc", "array", "CC emails"),
            o("subject", "string", "email subject (required here or in draft)"),
            o("body", "string", "plain-text body (required here or in draft)"),
        ],
        "{record: GmailMessageRecord}",
    ),
];

/// Events a subscriber can receive. Each has `type` plus the fields listed.
pub static EVENTS: &[(&str, &str)] = &[
    ("agent.action", "{chatId, messageId, action}: a line was added or changed (also when `undoable` changes)"),
    ("agent.changed", "{chatId, change: created|updated|deleted}"),
    ("agent.delta", "{chatId, messageId, text, offset}: a piece of a reply; offset = where it starts in that message's text, in UTF-16 code units (JavaScript string indexes)"),
    ("agent.state", "the agent.status result, after connect, disconnect and setSwitch"),
    ("network.request", "{at, host, why, sent}: the core went online for something the user asked (also kept in setting `network-log`)"),
    ("core.started", "{version}: sent first on every subscription"),
    ("core.stopping", "{}: the core is shutting down"),
    ("look.changed", "{rev}: the look, or the list of saved looks, changed (read look.get)"),
    ("meeting.changed", "{id, change: created|updated|deleted|transcript|notes}"),
    ("notetaker.state", "{id, phase: recording|paused|stopping|transcribing|preparing|ready|failed, error?}"),
    ("notetaker.changed", "{id, change: created|updated|deleted}"),
    ("obsidian.written", "{meetingId, path, status: written|side-copy|failed, error?}: an automatic Obsidian write finished"),
    ("meeting.notes", "{meetingId, version}: the notes of a meeting were saved"),
    ("settings.changed", "{key}"),
    ("model.download", "{name, received, total, done}"),
    ("recording.state", "{meetingId, state: recording|paused|error|stopped, error?, errorKind?}"),
    ("recording.levels", "{meetingId, state, elapsedMs, levels (dBFS per input), chunks, unsavedChunks}: 4 times a second while recording"),
    ("live.segment", "{id, meetingId, sequence, startMs, endMs, text}: one transcribed utterance while recording"),
    ("live.state", "the live.status snapshot, on every change"),
    ("google.changed", "the google.status result after authStart, callback completion/failure/timeout, authCancel, setClient, or disconnect"),
    ("job.progress", "{job: transcription|diarize|live|summary, meetingId?, stage: queued|loading-model|decoding-audio|transcribing|saving|done|failed|cancelled, percent?, error?}"),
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
