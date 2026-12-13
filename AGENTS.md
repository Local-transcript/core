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

## Next milestones (plan: core/UI split)
1. ✅ Skeleton: protocol, `ltcd`, `ltc`, service install, schema.
2. Recording (move `local-transcript/src-tauri/src/recorder` with cpal + opus;
   `recording.*` methods and `recording.state|levels` events), the Rust port of
   `preprocess`/`vad`/`chunking`/`transcription-service` (parity checked with
   `bench:native`), `transcription.start|cancel` on a meeting id, and the
   migration import from the desktop app.
2b. CLI mode: `ltc record start|pause|resume|stop` (attached with level meter),
   `ltc transcribe <id> --wait`, core-only packages, then `ltc tui` (ratatui).
3. Summaries (LLM presets, claude/opencode), GitLab, calendar builders + ICS,
   export/disk mirror, live, auto-transcribe, retention, network log, `agent.*`
   (the UI chat's agent runs here).

## Commands
- `cargo test --workspace` (unit + `ltcd/tests/daemon.rs`, which drives a real
  daemon over a temp socket)
- `cargo clippy --workspace --all-targets -- -D warnings`
- Try it: `LTC_SOCKET=/tmp/x.sock LTC_DATA_DIR=/tmp/x cargo run -p ltc -- ls`
