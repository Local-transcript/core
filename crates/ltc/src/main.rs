//! `ltc` — the local-transcript-core command line. A client of the core like the
//! desktop app: everything the app can do goes through the same API.
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ltc_protocol::client::{Client, ConnectError};
use serde_json::{json, Value};

mod api;
mod autostart;
mod notetaker;
mod output;
mod record;
mod service;
mod skill;
mod tui;

#[derive(Parser)]
#[command(
    name = "ltc",
    version,
    about = "local-transcript-core: record, transcribe and manage meetings from the terminal",
    after_help = "Every API method is also a command: `ltc <namespace> <method> --param value`,\n\
                  e.g. `ltc gitlab upload --meeting-id m1 --what summary`. `ltc gitlab` lists a\n\
                  namespace's methods; `ltc api` lists them all."
)]
struct Cli {
    /// Print JSON (the default when output is piped).
    #[arg(long, global = true)]
    json: bool,
    /// Never start the core when it is not running.
    #[arg(long, global = true)]
    no_start: bool,
    /// Print the manual for agents and scripts.
    #[arg(long)]
    skill: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Is the core running, and what is it doing.
    Status,
    /// Interactive terminal UI: meetings, recording room, transcripts, models.
    Tui,
    /// List meetings, newest first.
    Ls {
        #[arg(long)]
        limit: Option<u64>,
        /// Title contains.
        #[arg(long)]
        query: Option<String>,
    },
    /// Show one meeting and its transcript.
    Show { id: String },
    /// Search transcripts.
    Search {
        query: String,
        #[arg(long)]
        limit: Option<u64>,
    },
    /// Rename a meeting.
    Rename { id: String, title: String },
    /// Delete a meeting and all its audio.
    Rm {
        id: String,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
    /// Export a meeting's transcript (txt, md or json) or audio.
    Export {
        id: String,
        #[arg(long, default_value = "txt")]
        format: String,
        /// Write here instead of standard output.
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Record a meeting: `ltc record start --mode dual`, then Ctrl+C (or `ltc record stop`).
    Record {
        #[command(subcommand)]
        command: record::RecordCmd,
    },
    /// Notetaker (Mind Flow): quick voice capture and comprehensive transcripts.
    Notetaker {
        #[command(subcommand)]
        command: notetaker::NotetakerCmd,
    },
    /// Transcribe a meeting in the core; in a terminal, follow the progress.
    Transcribe {
        id: String,
        #[arg(long)]
        model: Option<String>,
        /// auto | en | …
        #[arg(long)]
        language: Option<String>,
        /// Return at once; the core keeps transcribing.
        #[arg(long, short)]
        detach: bool,
    },
    /// Summarize a transcribed meeting with the AI assistant from settings `llm-config`
    /// (sends the transcript to that endpoint unless it is local).
    Summarize { id: String },
    /// Microphones and outputs the recorder can use.
    Devices,
    /// A meeting's own notes.
    Notes {
        #[command(subcommand)]
        command: NotesCmd,
    },
    /// Transcription models.
    Models {
        #[command(subcommand)]
        command: ModelsCmd,
    },
    /// Read or change settings.
    Settings {
        #[command(subcommand)]
        command: SettingsCmd,
    },
    /// Follow core events live.
    Events {
        /// Only these types (a trailing dot matches a group: `meeting.`).
        #[arg(long = "type")]
        types: Vec<String>,
    },
    /// Call any API method: `ltc api meetings.get --id m1`. Without a method, lists them.
    Api {
        method: Option<String>,
        /// `--name value` pairs (values are JSON when they parse, text otherwise).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Call a method with a JSON params object (scripts).
    Call {
        method: String,
        #[arg(default_value = "{}")]
        params: String,
        /// Send this file as the binary part.
        #[arg(long = "in")]
        input: Option<PathBuf>,
        /// Write the binary part of the reply here.
        #[arg(long = "out")]
        output: Option<PathBuf>,
    },
    /// The whole API as JSON (methods, params, events) for client builders.
    Schema,
    /// Install, start or remove the per-user background service.
    Service {
        #[command(subcommand)]
        command: service::ServiceCmd,
    },
    /// Stop the core (refuses while it is busy unless --force).
    Stop {
        #[arg(long)]
        force: bool,
    },
    /// `ltc <namespace> <method> …` for every other API method.
    #[command(external_subcommand)]
    Generated(Vec<String>),
}

#[derive(Subcommand)]
enum NotesCmd {
    /// Show the notes (`--json`: text, version, view).
    Get { id: String },
    /// Save the notes from `--text`, `--file` or standard input. Refused (exit 1) when the notes
    /// changed since `--base` (default: the version now); the newest text is then in the message.
    Save {
        id: String,
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        /// The version you last read (`ltc notes get`).
        #[arg(long)]
        base: Option<i64>,
    },
}

#[derive(Subcommand)]
enum ModelsCmd {
    /// Every model, installed ones first.
    Ls,
    /// Backend, acceleration and the recommended model.
    Status,
    /// Download a model, with progress.
    Download { name: String },
    /// Transcribe with this installed model from now on.
    Use { name: String },
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand)]
enum SettingsCmd {
    /// Every setting, or one.
    Get { key: Option<String> },
    /// Set one (VALUE is JSON when it parses, text otherwise; `null` deletes).
    Set { key: String, value: String },
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[tokio::main]
async fn main() -> ExitCode {
    // `ltc ls | head`: end quietly when the reader goes away, like other CLIs.
    #[cfg(unix)]
    // SAFETY: restoring the default action of one signal before any thread starts printing.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let json_out = cli.json || !std::io::stdout().is_terminal();
    if cli.skill {
        print!("{}", skill::MANUAL);
        return ExitCode::SUCCESS;
    }
    let Some(command) = cli.command else {
        use clap::CommandFactory;
        let _ = Cli::command().print_help();
        return ExitCode::SUCCESS;
    };
    match run(command, json_out, !cli.no_start).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ltc: {e}");
            ExitCode::from(e.exit_code())
        }
    }
}

/// Errors with meaningful exit codes: 1 = the method failed, 2 = usage, 3 = no core.
#[derive(Debug)]
pub enum CliError {
    Failed(String),
    Usage(String),
    NoCore(String),
}

impl CliError {
    fn exit_code(&self) -> u8 {
        match self {
            Self::Failed(_) => 1,
            Self::Usage(_) => 2,
            Self::NoCore(_) => 3,
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(m) | Self::Usage(m) | Self::NoCore(m) => f.write_str(m),
        }
    }
}

impl From<ltc_protocol::RpcError> for CliError {
    fn from(e: ltc_protocol::RpcError) -> Self {
        if e.code == ltc_protocol::codes::INVALID_PARAMS || e.code == ltc_protocol::codes::METHOD_NOT_FOUND {
            Self::Usage(e.message)
        } else if e.code == ltc_protocol::codes::NOTES_CONFLICT {
            let data = e.data.unwrap_or_default();
            Self::Failed(format!(
                "{} The newest version is {} and its text is:\n{}",
                e.message,
                data["version"],
                data["text"].as_str().unwrap_or("")
            ))
        } else {
            Self::Failed(e.message)
        }
    }
}

pub async fn connect(start: bool) -> Result<Client, CliError> {
    let path = ltc_protocol::socket_path();
    match Client::connect(&path).await {
        Ok(c) => Ok(c),
        Err(ConnectError::NotRunning(_)) if start => {
            autostart::start_core().await.map_err(CliError::NoCore)?;
            Client::connect(&path).await.map_err(|e| CliError::NoCore(e.to_string()))
        }
        Err(e) => Err(CliError::NoCore(format!("{e}. Start it with `ltc service install` (or run `ltcd`)."))),
    }
}

async fn run(command: Cmd, json_out: bool, start: bool) -> Result<(), CliError> {
    match command {
        Cmd::Schema => {
            output::print_json(&api::schema());
            Ok(())
        }
        Cmd::Service { command } => service::run(command, json_out),
        // `ltc gitlab`: list the namespace without needing the core.
        Cmd::Generated(words) if words.get(1).is_none_or(|w| w.starts_with('-')) => {
            if let api::Generated::List(ns) = api::generated(&words)? {
                api::print_namespace(&ns);
            }
            Ok(())
        }
        Cmd::Api { method: None, .. } => {
            if json_out {
                output::print_json(&api::schema()["methods"]);
            } else {
                api::print_methods();
            }
            Ok(())
        }
        Cmd::Status => {
            let client = match connect(false).await {
                Ok(c) => c,
                Err(CliError::NoCore(m)) => {
                    if json_out {
                        output::print_json(&json!({ "running": false }));
                    } else {
                        println!("core: not running ({m})");
                    }
                    return Err(CliError::NoCore("not running".into()));
                }
                Err(e) => return Err(e),
            };
            let status = client.call("core.status", json!({})).await?;
            if json_out {
                let mut s = status;
                s["running"] = Value::Bool(true);
                output::print_json(&s);
            } else {
                output::status(&status);
            }
            Ok(())
        }
        other => {
            // Usage errors never reach (or start) the core.
            check_offline(&other)?;
            let client = connect(start).await?;
            run_with(&client, other, json_out).await
        }
    }
}

/// What can be checked without the core: method names and their parameters.
fn check_offline(command: &Cmd) -> Result<(), CliError> {
    let generated = |ns: &str, words: &[String]| -> Result<(), CliError> {
        let mut all = vec![ns.to_string()];
        all.extend(words.iter().cloned());
        if let api::Generated::Call(method, args) = api::generated(&all)? {
            api::params_from_args(&method, &args)?;
        }
        Ok(())
    };
    match command {
        Cmd::Generated(words) => generated(&words[0], &words[1..]),
        Cmd::Models { command: ModelsCmd::Other(w) } => generated("models", w),
        Cmd::Settings { command: SettingsCmd::Other(w) } => generated("settings", w),
        Cmd::Record { command: record::RecordCmd::Other(w) } => generated("record", w),
        Cmd::Notetaker { command: notetaker::NotetakerCmd::Other(w) } => generated("notetaker", w),
        Cmd::Api { method: Some(m), args } => api::params_from_args(m, args).map(|_| ()),
        _ => Ok(()),
    }
}

async fn run_with(client: &Client, command: Cmd, json_out: bool) -> Result<(), CliError> {
    match command {
        Cmd::Ls { limit, query } => {
            let list = client.call("meetings.list", json!({ "limit": limit, "query": query })).await?;
            if json_out { output::print_json(&list) } else { output::meetings(&list) }
        }
        Cmd::Show { id } => {
            let m = client.call("meetings.get", json!({ "id": id })).await?;
            if json_out { output::print_json(&m) } else { output::meeting(&m) }
        }
        Cmd::Search { query, limit } => {
            let hits = client.call("meetings.search", json!({ "query": query, "limit": limit })).await?;
            if json_out { output::print_json(&hits) } else { output::hits(&hits) }
        }
        Cmd::Notes { command } => match command {
            NotesCmd::Get { id } => {
                let n = client.call("notes.get", json!({ "meetingId": id })).await?;
                if json_out {
                    output::print_json(&n);
                } else {
                    for e in n["view"].as_array().into_iter().flatten().filter(|e| e["removed"] != true) {
                        let t = e["text"].as_str().unwrap_or("");
                        if e["kind"] == "ai" { println!("(AI) {t}") } else { println!("{t}") }
                    }
                }
            }
            NotesCmd::Save { id, text, file, base } => {
                let text = match (text, file) {
                    (Some(t), _) => t,
                    (None, Some(path)) => std::fs::read_to_string(&path)
                        .map_err(|e| CliError::Failed(format!("Could not read {}: {e}", path.display())))?,
                    (None, None) => {
                        let mut t = String::new();
                        std::io::Read::read_to_string(&mut std::io::stdin(), &mut t).map_err(|e| CliError::Failed(e.to_string()))?;
                        t
                    }
                };
                let base = match base {
                    Some(b) => b,
                    None => client.call("notes.get", json!({ "meetingId": id })).await?["version"].as_i64().unwrap_or(0),
                };
                let r = client.call("notes.save", json!({ "meetingId": id, "text": text, "baseVersion": base })).await?;
                if json_out {
                    output::print_json(&r);
                }
            }
        },
        Cmd::Rename { id, title } => {
            client.call("meetings.rename", json!({ "id": id, "title": title })).await?;
        }
        Cmd::Rm { id, yes } => {
            if !yes {
                if !std::io::stdin().is_terminal() {
                    return Err(CliError::Usage("Refusing to delete without --yes when not interactive.".into()));
                }
                eprint!("Delete meeting {id} and all its audio? [y/N] ");
                let mut answer = String::new();
                let _ = std::io::stdin().read_line(&mut answer);
                if !answer.trim().eq_ignore_ascii_case("y") {
                    return Err(CliError::Failed("Cancelled.".into()));
                }
            }
            client.call("meetings.delete", json!({ "id": id })).await?;
        }
        Cmd::Export { id, format, output: out } => {
            let bytes = output::export(client, &id, &format).await?;
            match out {
                Some(path) => std::fs::write(&path, bytes).map_err(|e| CliError::Failed(format!("Could not write {}: {e}", path.display())))?,
                None => {
                    use std::io::Write;
                    std::io::stdout().write_all(&bytes).map_err(|e| CliError::Failed(e.to_string()))?;
                }
            }
        }
        Cmd::Record { command } => record::record(client, command, json_out).await?,
        Cmd::Notetaker { command } => notetaker::run(client, command, json_out).await?,
        Cmd::Transcribe { id, model, language, detach } => record::transcribe(client, id, model, language, detach, json_out).await?,
        Cmd::Summarize { id } => {
            let v = client.call("summary.run", json!({ "meetingId": id })).await?;
            if json_out {
                output::print_json(&v);
            } else {
                println!("{}", v["text"].as_str().unwrap_or_default());
                for (title, key) in [("Key points", "keyPoints"), ("Decisions", "decisions"), ("Action items", "actionItems"), ("Open questions", "openQuestions")] {
                    let items: Vec<&str> = v[key].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
                    if !items.is_empty() {
                        println!("\n{title}:");
                        for i in items {
                            println!("  - {i}");
                        }
                    }
                }
            }
        }
        Cmd::Devices => {
            let v = client.call("recording.devices", json!({})).await?;
            if json_out {
                output::print_json(&v);
            } else {
                for (title, key) in [("Microphones", "inputs"), ("Outputs", "outputs")] {
                    println!("{title}:");
                    for d in v[key].as_array().into_iter().flatten() {
                        let star = if d["isDefault"] == true { "*" } else { " " };
                        println!(" {star} {}  ({})", d["name"].as_str().unwrap_or_default(), d["id"].as_str().unwrap_or_default());
                    }
                }
                println!("System sound: {}", if v["systemAudio"] == true { "available" } else { "not available" });
            }
        }
        Cmd::Models { command } => match command {
            ModelsCmd::Ls => {
                let v = client.call("models.list", json!({})).await?;
                if json_out { output::print_json(&v) } else { output::models(&v) }
            }
            ModelsCmd::Status => output::print_json(&client.call("models.status", json!({})).await?),
            ModelsCmd::Download { name } => output::download(client, &name, json_out).await?,
            ModelsCmd::Use { name } => {
                let installed = client.call("models.list", json!({})).await?;
                let known = installed.as_array().into_iter().flatten().any(|m| m["name"] == name.as_str() && m["installed"] == true);
                if !known {
                    return Err(CliError::Usage(format!("{name} is not installed. `ltc models ls` lists installed models; `ltc models download {name}` gets it.")));
                }
                client.call("settings.set", json!({ "key": "transcription.model", "value": name })).await?;
                if !json_out {
                    println!("Transcribing with {name} from now on.");
                }
            }
            ModelsCmd::Other(words) => generated_call(client, "models", words, json_out).await?,
        },
        Cmd::Settings { command } => match command {
            SettingsCmd::Get { key } => output::print_json(&client.call("settings.get", json!({ "key": key })).await?),
            SettingsCmd::Other(words) => generated_call(client, "settings", words, json_out).await?,
            SettingsCmd::Set { key, value } => {
                client.call("settings.set", json!({ "key": key, "value": api::loose_json(&value) })).await?;
            }
        },
        Cmd::Events { types } => {
            let refs: Vec<&str> = types.iter().map(String::as_str).collect();
            let mut rx = client.subscribe(&refs).await?;
            while let Some(event) = rx.recv().await {
                if json_out { println!("{event}") } else { output::event(&event) }
            }
        }
        Cmd::Api { method: Some(method), args } => {
            let params = api::params_from_args(&method, &args)?;
            let (result, binary) = client.call_raw(&method, params, None).await?;
            output::print_json(&result);
            if let Some(bytes) = binary {
                eprintln!("ltc: the reply has {} bytes of binary data; use `ltc call {method} … --out FILE` to save them", bytes.len());
            }
        }
        Cmd::Call { method, params, input, output: out } => {
            let params: Value = serde_json::from_str(&params).map_err(|e| CliError::Usage(format!("params must be a JSON object: {e}")))?;
            let binary = match input {
                Some(p) => Some(std::fs::read(&p).map_err(|e| CliError::Usage(format!("Could not read {}: {e}", p.display())))?),
                None => None,
            };
            let (result, bytes) = client.call_raw(&method, params, binary).await?;
            if let (Some(path), Some(bytes)) = (out, bytes) {
                std::fs::write(&path, bytes).map_err(|e| CliError::Failed(format!("Could not write {}: {e}", path.display())))?;
            }
            output::print_json(&result);
        }
        Cmd::Tui => {
            if json_out {
                return Err(CliError::Usage("ltc tui needs a terminal.".into()));
            }
            // run() takes its own connection for calls; this one was opened for us.
            return tui::run(connect(false).await?).await;
        }
        Cmd::Stop { force } => {
            client.call("core.shutdown", json!({ "whenIdle": !force })).await?;
        }
        Cmd::Generated(words) => {
            let ns = words[0].clone();
            generated_call(client, &ns, words[1..].to_vec(), json_out).await?
        }
        Cmd::Status | Cmd::Schema | Cmd::Service { .. } | Cmd::Api { method: None, .. } => unreachable!(),
    }
    Ok(())
}

/// `ltc <namespace> <method> --param value …` → the API method; JSON out.
pub async fn generated_call(client: &Client, ns: &str, words: Vec<String>, _json_out: bool) -> Result<(), CliError> {
    let mut all = vec![ns.to_string()];
    all.extend(words);
    match api::generated(&all)? {
        api::Generated::List(ns) => api::print_namespace(&ns),
        api::Generated::Call(method, args) => {
            let params = api::params_from_args(&method, &args)?;
            let (result, binary) = client.call_raw(&method, params, None).await?;
            output::print_json(&result);
            if let Some(bytes) = binary {
                eprintln!("ltc: the reply has {} bytes of binary data; use `ltc call {method} … --out FILE` to save them", bytes.len());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline(args: &[&str]) -> Result<(), CliError> {
        let cli = Cli::try_parse_from(std::iter::once("ltc").chain(args.iter().copied())).map_err(|e| CliError::Usage(e.to_string()))?;
        check_offline(&cli.command.unwrap())
    }

    /// Typos fail before `ltc` connects to (or starts) the core.
    #[test]
    fn usage_errors_are_caught_before_connecting() {
        assert!(offline(&["nope", "x"]).is_err());
        assert!(offline(&["gitlab", "nope"]).is_err());
        assert!(offline(&["gitlab", "upload"]).is_err()); // needs --meeting-id
        assert!(offline(&["gitlab", "upload", "--meeting-id", "m1", "--bogus", "1"]).is_err());
        assert!(offline(&["models", "nope"]).is_err());
        assert!(offline(&["record", "nope"]).is_err());
        assert!(offline(&["notetaker", "nope"]).is_err());
        assert!(offline(&["notetaker", "rename", "--id", "n1", "--title", "t"]).is_ok());
        assert!(offline(&["api", "nope.nope"]).is_err());
        assert!(offline(&["gitlab", "upload", "--meeting-id", "m1"]).is_ok());
        assert!(offline(&["models", "progress", "--name", "base"]).is_ok());
        assert!(offline(&["ls"]).is_ok());
    }
}
