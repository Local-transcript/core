# AGENTS.md — local-transcript-core

The core of Local Transcript: **all the work, no UI**. Clients (the desktop app
in `local-transcript/ui`, `ltc`, scripts) reach it only through the API in
`crates/ltc-protocol`. The model is herdr's `hc` / herdr-core: the service keeps
running when every window is closed.

## Response style
Be concise. State what changed and the command that verified it.

## Rules
- **One contract.** Every method and event is in `ltc-protocol/src/catalogue.rs`.
  Adding a method means: a catalogue entry, a handler in `ltc-core/src/core.rs`
  (or an `engine_command` mapping), and nothing in `ltc`. `ltc api` and
  `ltc schema` pick it up. Tests fail when a method has no handler
  (`every_catalogue_method_is_handled`) or no CLI form (`every_method_has_a_cli_form`).
  Bump `PROTOCOL_VERSION` on any breaking change.
- **A changed core gets a new version** (`Cargo.toml`, the app release that
  first ships it). The app replaces a running core only when it is older.
- **The UI does not do work.** Recording, transcription, storage, summaries and
  integrations live here. If a client needs logic, add a method; don't port the
  logic into the client.
- **Recording is authoritative, the transcript is derived.** Transcription
  failure never touches audio. Deleting a meeting removes its record, its
  segments and every recording file (`meetings.delete`). Long work never does
  read → modify → write of a meeting: use `db.patch` / `db.commitTranscript`
  (atomic, no-op when deleted).
- **Local only.** The socket is 0600 in a 0700 folder (named pipe with remote
  clients rejected on Windows); there is no TCP port. The data folder is 0700;
  settings are encrypted with `secret.key`. Nothing goes online without a user
  action. Every new network path must be listed in README "Privacy".
- **Spawn programs only via `ltc_core::proc::command()`**, never `Command::new`
  (AppImage environment leaks, see `proc.rs`).
- Long blocking work goes through `spawn_blocking`; calls run concurrently per
  connection.
- Methods that make the core busy are listed in `LONG_METHODS`;
  `core.shutdown {whenIdle}` refuses while one runs.

## Origin
`ltc-core`'s engine (`asr`, `calendar`, `db`, `diarize`, `jobs`, `live`, `models`,
`queue`, `recordings`, `settings`, `util`, `proc`) is ported from
`local-transcript-server@34ca176:server/commands` (the server edition's Tauri-free
handlers), reduced to one local user (`UserCtx` "local", no quota). Internal
command names (`native_*`, `server_db_*`) are kept inside `dispatch` and mapped to the
namespaced API in `core.rs`.

From the desktop app (`local-transcript@af59ac3`): `recorder/` (cpal + libopus,
Ogg chunk files, timeline mixing — see that repo's AGENTS.md "Native recording"),
`models.rs` (voxtype + whisper-cli discovery, GPU status, every model folder), and
`pipeline.rs`, a line-for-line port of `highpassInPlace`, `preprocess.ts`, `vad.ts`,
`chunking.ts` and `planWindows`. **Pipeline changes must keep parity with the
measured TS pipeline** until it is retired: `pipeline::parity_dump` (ignored test,
`LT_PARITY_IN` raw f32le 16 kHz → `LT_PARITY_OUT` JSON) produces the plan to diff
against the TS output; do not raise the 24 s chunk budget (measured WER loss).

## Recording and transcription
- `recording.rs`: `recording.start` creates the meeting record (UUID, `Meeting
  <date time>` title) before audio flows; `recording.stop` writes `endedAt`,
  `durationMs`, `chunkCount`, `nativeDiagnostics`, `unsavedChunks`. A running
  recording is saved when the core stops; at startup meetings without `endedAt`
  become `unfinished` with the duration their 5 s chunks hold.
- `transcription.rs`: one run at a time (`queued` stage), progress on
  `job.progress`, atomic `commitTranscript` (no-op on a deleted meeting), cancel
  restores `completed`/`not_started`, failures keep `transcriptionError`, runs a
  crash interrupted are repaired at startup. Text-only backends (voxtype) get
  speech chunks; whisper-cli gets 10-minute windows with its own timestamps.
- `decode.rs`: Ogg Opus via libopus; WebM/MP4 Opus (the webview recorder) via
  symphonia + libopus (WebKitGTK writes the EBML header twice: skipped; MP4's
  `dOps` pre-skip is big-endian); AAC/MP3/WAV/FLAC via symphonia with a
  windowed-sinc low-pass before resampling.
- `migrate.rs`: `migrate.scan` / `migrate.importFiles` copy the desktop app's
  native recordings and `settings.json` (never changing the old app). Meetings and
  transcripts live in its WebKit IndexedDB, which only a webview can read: the UI
  pushes them with `db.put` / `db.commitTranscript` / `recordings.writeChunk`.

- `summary/`: `summary.run|test|agents`. OpenAI-compatible HTTP presets
  (reqwest) and the user's own `opencode run` / `claude -p` CLIs (ported from the
  desktop shell); prompt + reply parsing match the UI's `llm.ts`. Saves
  `Meeting.summary`. `netlog.rs` appends every outbound request to setting
  `network-log` (JSON text, the UI's format) and emits `network.request`;
  `privacy.rs` pins every source file that can open a connection.

- `export.rs` / `mirror.rs`: the UI's transcript/agenda formatters
  (`export.meeting`, `ltc export`) and the meeting folders (`mirror.*`), written
  by the core after Stop and after each transcription; a new recording's audio
  is appended there live (`recording.start` computes `mirrorPath`). Folder names
  match the UI's `folderName` (JS `\w` is ASCII). **Tests must never write to the
  real Documents folder:** test cores pass `mirror_dir`, the daemon tests set
  `LTC_MIRROR_DIR`, and `mirror::root` refuses Documents in test builds.

- `ltc tui` (`crates/ltc/src/tui/`): `app.rs` is pure state (keys/events in, `Action`s out),
  `view.rs` draws (ratatui `TestBackend` tests), `mod.rs` runs actions on the core.
- `ltc` checks command names/params before connecting (`check_offline`): a typo must never
  autostart a core on the default socket (that creates the real data folder).
- Dispatch order in `core.rs` matters: exact names go before prefix arms
  (`every_method_reaches_a_handler` checks it).

- **macOS is not supported for now** (user decision, 2026-12-14): CI runs Linux and Windows
  only. Keep `cfg(target_os = "macos")` code, but add no macOS-only work.

## Next milestones (plan: core/UI split)
1. ✅ Skeleton: protocol, `ltcd`, `ltc`, service install, schema.
2. ✅ Recording (`recording.*`, `audio.*`), pipeline port (bit-exact plans),
   `transcription.start|cancel`, voxtype, `migrate.*` (files), WebM/MP4/AAC
   decoding. ✅ The `ui` repo (Local-transcript/ui) imports the old webview data.
2b. CLI mode: ✅ `ltc record start|pause|resume|stop|status` (attached level meter,
   Ctrl+C saves), ✅ `ltc transcribe <id>` (progress, Ctrl+C cancels), ✅ `ltc devices`,
   ✅ generated `ltc <namespace> <method>`, ✅ `ltc tui`, ✅ `local-transcribe --cli|tui` (ui repo),
   ✅ core-only packages (`.github/workflows/release.yml` + `scripts/package.sh`: tar.gz/.deb/zip,
   smoke-tested; tag `v<version>` → draft release).
3. ✅ Summaries (LLM presets, claude/opencode, `ltc summarize`), ✅ network log,
   ✅ export + meeting folders, ✅ GitLab (`gitlab.rs`, `actions.rs`), ✅ calendar
   create/draft/list (`calendar_events.rs`; reading ICS/RRULE with time zones stays in the
   UI until the core has a tz database). Calendar hosts: every address by default (one
   local user; `LTC_CALENDAR_ALLOWED_HOSTS` restricts). ✅ auto-transcribe + retention (`housekeeping.rs`). ✅ live transcription
   (`live_session.rs`: segmenter + one-at-a-time queue on the live slot, committed at Stop;
   checked with a PipeWire null sink + fake whisper). ✅ host work (`host.rs`: sound-server
   log per recording → `meeting.soundServerLog`, keep-awake while recording, storage usage,
   Thunderbird calendar scan). ✅ `agent.*`
   (`agent/service.rs`: chats, events, one reply at a time; `agent/<name>.rs` adapters
   behind the `Agent` trait, nothing else assumes Claude; instruction texts in
   `agent/skills/*.md`). The agent gets no tools and no meetings; only `agent.send`
   starts a conversation; message text never goes into arguments or logs.
   `agent.delta.offset` counts UTF-16 code units. Tests use a fake agent only
   (`CLAUDE_BIN`), never the real one.

## Commands
- `cargo test --workspace` (unit + `ltcd/tests/daemon.rs`, which drives a real
  daemon over a temp socket)
- `cargo clippy --workspace --all-targets -- -D warnings`
- Try it: `LTC_SOCKET=/tmp/x.sock LTC_DATA_DIR=/tmp/x cargo run -p ltc -- ls`
