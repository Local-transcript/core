# local-transcript-core

The engine of **Local Transcript**: a per-user background service that records,
stores and transcribes meetings on this computer. It runs with no window open.
The desktop app, the `ltc` command line and your scripts are all clients of the
same API.

```
ltcd   the service (local socket, no network port)
ltc    the command line: ltc ls · ltc show <id> · ltc search … · ltc api …
```

Supported: Linux and Windows. **macOS is not supported for now** (no CI); its
code paths (launchd, CoreAudio tap) are kept for later.

## Install

**Packages** (core only, no desktop app): [Releases](https://github.com/Local-transcript/core/releases)
have `local-transcript-core-<version>-linux-{amd64,arm64}.tar.gz` / `.deb` and
`…-windows-{x64,arm64}.zip`, each with `ltcd`, `ltc`, the whisper.cpp engine (`lt-whisper`) and
speaker detection (`diarize/`). Keep the files together; the `.deb` puts them in
`/usr/lib/local-transcript-core` with `ltc`/`ltcd` in `/usr/bin`. The desktop app bundles the same
core (`local-transcribe --cli …`).

### From source

```sh
cargo build --release
cp target/release/{ltcd,ltc} ~/.local/bin/
ltc service install      # start at login (systemd --user / launchd / logon task)
ltc status
```

Without the service, any `ltc` command starts `ltcd` in the background.

## Use

```sh
ltc ls                              # meetings, newest first
ltc show <id>                       # one meeting + transcript
ltc search "release date"           # full-text search
ltc export <id> --format md -o notes.md
ltc models download large-v3-turbo-q5_0
ltc events                          # follow changes live
ltc api                             # every API method
ltc api meetings.rename --id <id> --title "Weekly sync"
ltc gitlab upload --meeting-id <id> --what summary   # every method: ltc <namespace> <method>
ltc gitlab                          # a namespace's methods
ltc tui                             # interactive: meetings, recording room, transcripts, models
ltc models use large-v3-turbo
ltc --skill                         # the manual for agents and scripts
```

Output is JSON when piped (or with `--json`). Exit codes: 0 ok, 1 failed,
2 usage, 3 no core running.

## API

JSON-RPC 2.0 messages, one per line, over a local socket only this user can
open:
- Linux: `$XDG_RUNTIME_DIR/local-transcript/core.sock`
- macOS: `~/Library/Application Support/Local Transcribe/core.sock`
- Windows: the named pipe `\\.\pipe\local-transcript-core-<user>`

A message with `"binary": N` is followed by N raw bytes (audio).
`events.subscribe` turns a connection into an event stream. `ltc schema` prints
every method, parameter and event; that table (`crates/ltc-protocol/src/catalogue.rs`)
is the contract for every client.

## Data

| What | Where (Linux) |
|---|---|
| meetings, transcripts, settings (encrypted), recordings | `~/.local/share/local-transcript-core/` (0700) |
| transcription models (shared with the desktop app) | `~/.local/share/local-transcribe/models/` |

Override with `LTC_DATA_DIR`, `LTC_MODELS_DIR`, `LTC_SOCKET`, `WHISPER_CLI_PATH`, `LT_DIARIZE_DIR`.

## Privacy

Nothing leaves the computer unless you set it up: model downloads (Hugging Face)
and the calendar server you configure. No telemetry, no accounts.

Calendar, GitLab, Google (OAuth, Google Calendar, Gmail) and summary requests
are noted in the network log before they go out, and refused if the entry cannot
be written (a server on this computer is used either way). Google integration is
off until you configure an OAuth desktop client and sign in (`google.authStart`):
sign-in uses a temporary loopback listener on `127.0.0.1` with PKCE, exchanges
and refreshes tokens at `oauth2.googleapis.com` (and optionally reads your email
address from `openidconnect.googleapis.com`), and stores tokens encrypted in
`settings.enc` without ever exposing them over IPC. Google Calendar
(`www.googleapis.com`) and Gmail (`gmail.googleapis.com`) requests only run when
you trigger them (test, list, create event, create draft, or send). Summary and
Fill in notes presets can also run a local CLI
agent you already signed in to: OpenCode (provider chosen by OpenCode), Claude
Code (`api.anthropic.com`), Antigravity (`antigravity.google`), or Codex
(`api.openai.com`). Listing Antigravity models (`summary.agents` for
`antigravity`, or `summary.test`) runs `agy models`, which contacts
`antigravity.google` and is noted in the network log. Model downloads carry
nothing of yours and are not held up; `ltc models download` leaves no entry.

**Agent chat** (`agent.*`) is off until you connect your own Claude Code
(`ltc agent connect`). Then each message you send goes to Anthropic through your
own Claude account, and only when you send one. The core gives the agent the
chat and a built-in instruction text; it has no tools of its own and cannot read
your meetings. An app that can show it may also offer one group of actions, the
look: once you allow it (`agent.setSwitch`), the agent can read the look, change
it, use a ready-made or saved one and save it under a new name. Then the current
look and the names of your saved looks go to Anthropic too, when it asks for
them. Each change is a line in the chat with Undo. Without that app, such as with
`ltc`, the reply is text only. Claude Code adds basic details to each request, such as the chat
folder's full path (it normally contains your computer user name), the system
version, the date, a device id and a note identifying your account. If a company
manages Claude Code, its rules still apply and it can see messages. A proxy that
your traffic goes through (for example a company one) can also read them. Signing in
with an API key, another server or a cloud provider is not supported: Claude Code
only gets a short list of environment variables (home, path, temporary files,
language, proxy, certificates, the Windows system ones and `CLAUDE_CONFIG_DIR`).
Each message is noted in the network log (time and destination, not the text); if
it cannot be noted, it is not sent. Chats are stored on this computer;
`ltc agent delete` removes one, and Claude Code's own copy of it where possible.

**When chat is refused.** Claude Code applies an `env` block (a list of settings
it reads as environment variables) from some of its own files to every run, past
all the restrictions above: it could add web search or send your messages to
another server. While such a block is there and not empty, `agent connect` and
sending are refused, and the message names the file. The same happens when one
of the files cannot be read or understood. The files are `~/.claude.json`,
`.claude/.config.json` and their `CLAUDE_CONFIG_DIR` versions (yours to edit),
and the company rules: `managed-settings.json` and `managed-settings.d/*.json`
in `/etc/claude-code` (macOS `/Library/Application Support/ClaudeCode`, Windows
`C:\Program Files\ClaudeCode`), and the stored copies `remote-settings.json` and
`state/hybrid-settings.json` in Claude Code's folder (for whoever manages those
rules). Company rules are also refused when they name a helper program
(`policyHelper` or `policyHelpers`), which could supply such a block; the core
never runs or reads it. Only these keys are checked, and nothing inside them is
shown or logged. There is no way to continue anyway. Company rules that a server
sends while Claude Code is starting, or that sit in the Windows registry or a
macOS management profile, cannot be checked, and neither can a block written in
the moment between the check and the start. A reply that uses anything besides
text is stopped and marked as failed.

**More than one Claude account (Omarchy).** When Omarchy's switcher
(`omarchy-agent-account-home`) is on the core's `PATH`, the core asks it which
account is active, checks that account's folder and starts Claude Code with
exactly that one. This holds whatever `claude` is: Omarchy's launcher, the real
program, your own script or `CLAUDE_BIN`. From Omarchy's account list it uses
only the name of the active account. If the switcher gives no usable answer,
chat is refused. A `CLAUDE_CONFIG_DIR` that you set yourself wins over the
switcher. A script of yours that itself sets another folder or another server
is your own program, and the core cannot see that.

A chat belongs to the account it was started with. Sending in it while another
account is active is refused; switch back, or start a new chat. Deleting it
removes Claude Code's copy from that account's folder. Chats made before this
was added count as the main folder's (or your `CLAUDE_CONFIG_DIR`'s). Accounts
are told apart by folder or by their name in Omarchy's switcher, not by who is
signed in: signing in as someone else in the same folder, or giving a new
account the name of a removed one, is not noticed.

## Layout

| Crate | Role |
|---|---|
| `ltc-protocol` | framing, method/event catalogue, the socket client |
| `ltc-core` | all the work (storage, recordings, ASR, live, speakers, calendar) |
| `ltcd` | the service |
| `ltc` | the CLI |

Status: milestone 1 of the core/UI split. The recorder, the Rust port of the
transcription pipeline, summaries and integrations follow (see `AGENTS.md`).
