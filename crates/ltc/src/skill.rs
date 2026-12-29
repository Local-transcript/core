//! `ltc --skill`: the manual for agents and scripts (herdr's `hc --skill`).
pub const MANUAL: &str = r#"# local-transcript-core (`ltc`)

local-transcript-core is the background service that does all the work of
Local Transcript: it records (microphone, system sound or both), stores
meetings, recordings and settings, runs transcription (whisper.cpp or
voxtype), speaker detection and calendar requests. It runs
without any window. The desktop app, `ltc` and scripts are all clients of the
same API: anything the app can do, you can do here.

## Is it running?
- `ltc status` (exit 3 = no core). Any other command starts it when needed
  (`--no-start` to refuse). `ltc service install` makes it start at login.
- `ltc stop` stops it (refused while transcribing/downloading; `--force`).

## Record and transcribe
- `ltc devices`: microphones and outputs (ids for `--mic` / `--output`).
- `ltc record start [--mode speaker|device|dual] [--title T] [--mic ID] [--output ID]`:
  in a terminal it shows a level meter; Ctrl+C stops and saves. `--detach` returns
  the meeting id at once and the core keeps recording; then
  `ltc record pause|resume|status|stop`. One recording at a time.
- `ltc transcribe <id> [--model NAME] [--language auto|en|…]`: follows progress,
  Ctrl+C cancels; `--json` waits and prints `{meetingId, segments}`; `--detach`
  returns at once (`ltc events --type job.` to follow). Runs are queued.
- Default model/language: settings `transcription.model` / `transcription.language`.
- `ltc notes get <id>` / `ltc notes save <id> --text T` (or `--file`, or standard input): the owner's own notes of a meeting; a save is refused (exit 1) when the notes changed since `--base`.
- `ltc api notes.enhance --meetingId <id>`: Fill in notes. The AI assistant of `llm-config` adds
  points the notes miss, each after one of the owner's own lines (those never change). It sends
  the notes and the full transcript to that endpoint and is logged like `ltc summarize`; ask
  before sending. Exit 1 with code 4 when the notes changed meanwhile, code 5 when the reply
  could not be used (nothing saved). `ltc api notes.setBlock --meetingId <id> --index N --removed
  true --createdAt T` removes or restores one AI point (`T` is `enhanced.createdAt`).
- Obsidian (setting `obsidian-config` `{enabled, vaultDir, subfolder}`, off by default):
  `ltc obsidian set-vault --path DIR` picks an existing vault folder (never created);
  `ltc obsidian write --meeting-id <id>` writes the meeting's note now. Notes are written
  automatically after Stop/transcription and after notes change (event `obsidian.written`). A
  note edited by hand is never overwritten: the new text goes to `<name> (app copy).md`.
- `ltc summarize <id>`: TL;DR, key points, action items with the AI assistant in
  setting `llm-config` (`{preset: ollama|openai|openwebui|anthropic|custom|opencode|claude|antigravity|codex,
  baseUrl, completionsPath, apiKey, model, extract?, language?, instructions?}`). It sends
  the transcript to that endpoint (local Ollama stays on the machine); every request is
  logged in setting `network-log` and as a `network.request` event. Ask before sending.

## Everyday commands
- `ltc ls [--limit N] [--query TEXT]`: meetings, newest first.
- `ltc show <id>`: one meeting with its transcript.
- `ltc search <words>`: full-text search over transcripts.
- `ltc rename <id> <title>`, `ltc rm <id> --yes` (deletes audio too).
- `ltc export <id> --format txt|md|json|agenda|audio [-o FILE]` (the same files the app writes).
- GitLab (setting `gitlab-config`): `ltc call gitlab.upload '{"meetingId":"…","what":"transcript"}'`
  (summary | agenda | wikiSummary), `gitlab.issues` (summary action items → issues). The core
  records the results on the meeting and in the network log.
- Calendar (setting `calendar-config`): `calendar.draft {meetingId, item?}` shows the event an
  action item (or the summary) becomes; `calendar.createEvent` creates it (recorded on the
  meeting); `calendar.list {start, end}` returns the server's raw reply for a range.
- Live transcription: `recording.start {…, "live": true}` transcribes while recording (model:
  setting `live-transcription-model`, default `base`); `live.status` shows the text so far;
  at Stop it becomes the transcript (`transcriptSource.kind = "live"`). `live.stop` drops it.
- Meeting folders: after Stop and after each transcription the core copies the meeting to
  `<Documents>/Local Transcribe/<title>-<id8>/` (setting `storage-dir` moves it, setting
  `desktop-save-to-disk` = "false" turns it off). `ltc call mirror.dir`, `mirror.meeting`.
- `ltc models ls|status|download <name>` (recommended: large-v3-turbo-q5_0).
- `ltc settings get [key]`, `ltc settings set <key> <json>`.
- `ltc events [--type meeting.]`: follow changes live (one JSON per line when piped).

## Output
JSON when piped or with `--json`; tables otherwise. Exit codes: 0 ok,
1 the operation failed (message on stderr), 2 usage error, 3 no core.

## The whole API
- `ltc tui` is the interactive terminal UI (for people; scripts use the commands).
- Every method is also `ltc <namespace> <method> --param value` (kebab-case works:
  `ltc gitlab upload --meeting-id m1 --what summary`; `ltc gitlab` lists the namespace;
  `ltc models use <name>` picks the transcription model).
- `ltc api` lists every method with its parameters; `ltc api <method> --param value`
  calls one (values are JSON when they parse). `ltc schema` prints the API as JSON.
- `ltc call <method> '<json params>' [--in FILE] [--out FILE]` for scripts, with
  binary parts (audio) read from / written to files.
- Wire protocol (for client builders): JSON-RPC 2.0 objects, one per line, on
  a local socket (`ltc status --json` → see `socket` in `ltc schema`). A message
  with `"binary": N` is followed by N raw bytes. `events.subscribe` turns a
  connection into an event stream.

## Rules
- Recording is authoritative; transcripts are derived. Never delete a meeting
  to "fix" a transcript: re-transcribe it.
- Nothing goes online unless the user configured it (calendar, models download).
- Prefer `--json` and `jq` over parsing tables.
"#;
