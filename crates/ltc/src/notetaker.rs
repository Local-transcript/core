//! `ltc notetaker …` — CLI commands for Notetaker (Mind Flow).
use std::io::IsTerminal;

use clap::Subcommand;
use ltc_protocol::client::Client;
use serde_json::{json, Value};

use crate::{output, CliError};

#[derive(Subcommand)]
pub enum NotetakerCmd {
    /// Atomically start Mind Flow when idle, or stop it when recording/paused.
    Toggle {
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        mic: Option<String>,
        #[arg(long)]
        output: Option<String>,
    },
    /// Start a Mind Flow recording.
    Start {
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        mic: Option<String>,
        #[arg(long)]
        output: Option<String>,
    },
    /// Stop the running Mind Flow recording and transcribe + prepare it in the background.
    Stop,
    /// Pause the running Mind Flow recording.
    Pause,
    /// Resume a paused Mind Flow recording.
    Resume,
    /// Active Mind Flow capture and processing sessions.
    Status,
    /// List Mind Flow sessions, newest first.
    Ls {
        #[arg(long)]
        limit: Option<u64>,
        #[arg(long)]
        query: Option<String>,
    },
    /// Show a Mind Flow session's comprehensive transcript (or raw segments with --raw).
    Show {
        id: String,
        /// Show timestamped raw transcript segments instead of the comprehensive transcript.
        #[arg(long)]
        raw: bool,
    },
    /// Re-run transcription (if needed) and comprehensive transcript preparation.
    Prepare {
        id: String,
        /// Skip the LLM and format clean paragraphs deterministically.
        #[arg(long)]
        fallback: bool,
    },
    /// Export a Mind Flow session as Markdown (or to the configured Obsidian vault with --obsidian).
    Export {
        id: String,
        /// Export directly to the configured Obsidian vault.
        #[arg(long)]
        obsidian: bool,
    },
    /// Delete a Mind Flow session, its segments and its audio.
    Rm {
        id: String,
        /// Do not ask for confirmation.
        #[arg(long, short)]
        yes: bool,
    },
    /// Any other `notetaker.*` method (`ltc api` lists them).
    #[command(external_subcommand)]
    Other(Vec<String>),
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub async fn run(client: &Client, command: NotetakerCmd, json_out: bool) -> Result<(), CliError> {
    match command {
        NotetakerCmd::Toggle { mode, title, mic, output: out } => {
            let v = client
                .call("notetaker.toggle", json!({ "mode": mode, "title": title, "microphone": mic, "output": out }))
                .await?;
            if json_out {
                output::print_json(&v);
            } else if v["action"] == "started" {
                println!("Started Mind Flow {} ({})", s(&v, "id"), s(&v, "title"));
            } else {
                println!(
                    "Stopped Mind Flow {} ({}) — transcribing in background.",
                    s(&v, "id"),
                    output::clock(v["durationMs"].as_f64().unwrap_or(0.0))
                );
            }
            Ok(())
        }
        NotetakerCmd::Start { mode, title, mic, output: out } => {
            let v = client
                .call("notetaker.start", json!({ "mode": mode, "title": title, "microphone": mic, "output": out }))
                .await?;
            if json_out {
                output::print_json(&v);
            } else {
                println!("Started Mind Flow {} ({})", s(&v, "id"), s(&v, "title"));
            }
            Ok(())
        }
        NotetakerCmd::Stop => {
            let v = client.call("notetaker.stop", json!({})).await?;
            if json_out {
                output::print_json(&v);
            } else {
                println!(
                    "Stopped Mind Flow {} ({}) — transcribing in background.",
                    s(&v, "id"),
                    output::clock(v["durationMs"].as_f64().unwrap_or(0.0))
                );
            }
            Ok(())
        }
        NotetakerCmd::Pause => {
            client.call("notetaker.pause", json!({})).await?;
            Ok(())
        }
        NotetakerCmd::Resume => {
            client.call("notetaker.resume", json!({})).await?;
            Ok(())
        }
        NotetakerCmd::Status => {
            let v = client.call("notetaker.status", json!({})).await?;
            if json_out {
                output::print_json(&v);
            } else {
                if let Some(active) = v.get("active").filter(|a| a.is_object()) {
                    println!(
                        "{} {}  {}  {}",
                        s(active, "phase"),
                        s(active, "id"),
                        output::clock(active["elapsedMs"].as_f64().unwrap_or(0.0)),
                        s(active, "title")
                    );
                } else {
                    println!("Not recording Mind Flow.");
                }
                let proc: Vec<&str> = v["processingIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                if !proc.is_empty() {
                    println!("processing: {}", proc.join(", "));
                }
            }
            Ok(())
        }
        NotetakerCmd::Ls { limit, query } => {
            let list = client.call("notetaker.list", json!({ "limit": limit, "query": query })).await?;
            if json_out {
                output::print_json(&list);
            } else {
                let rows = list.as_array().cloned().unwrap_or_default();
                if rows.is_empty() {
                    println!("No Mind Flow sessions yet.");
                } else {
                    println!("{:<38} {:<20} {:>9}  {:<12} TITLE", "ID", "CREATED", "LENGTH", "PHASE");
                    for n in rows {
                        println!(
                            "{:<38} {:<20} {:>9}  {:<12} {}",
                            s(&n, "id"),
                            n["createdAt"].as_i64().map(output::date).unwrap_or_default(),
                            n["durationMs"].as_f64().map(output::clock).unwrap_or_default(),
                            s(&n, "phase"),
                            s(&n, "title"),
                        );
                    }
                }
            }
            Ok(())
        }
        NotetakerCmd::Show { id, raw } => {
            let v = client.call("notetaker.get", json!({ "id": id })).await?;
            if json_out {
                output::print_json(&v);
            } else {
                let note = &v["note"];
                println!("{}", s(note, "title"));
                println!(
                    "{} · {} · phase: {}",
                    note["createdAt"].as_i64().map(output::date).unwrap_or_default(),
                    note["durationMs"].as_f64().map(output::clock).unwrap_or_default(),
                    s(note, "phase"),
                );
                if let Some(err) = note["error"].as_str() {
                    println!("error: {err}");
                }
                if raw {
                    let segs = v["segments"].as_array().cloned().unwrap_or_default();
                    if !segs.is_empty() {
                        println!();
                        for seg in segs {
                            println!(
                                "[{}] {}",
                                output::clock(seg["startMs"].as_f64().unwrap_or(0.0)),
                                s(&seg, "text").trim()
                            );
                        }
                    }
                } else if let Some(md) = note["transcript"]["markdown"].as_str() {
                    if !md.is_empty() {
                        println!("\n{md}");
                    }
                }
            }
            Ok(())
        }
        NotetakerCmd::Prepare { id, fallback } => {
            let v = client.call("notetaker.prepare", json!({ "id": id, "fallback": fallback })).await?;
            if json_out {
                output::print_json(&v);
            } else {
                println!("Preparing {} (phase: {}).", s(&v, "id"), s(&v, "phase"));
            }
            Ok(())
        }
        NotetakerCmd::Export { id, obsidian } => {
            if obsidian {
                let v = client.call("notetaker.exportObsidian", json!({ "id": id })).await?;
                if json_out {
                    output::print_json(&v);
                } else if let Some(path) = v["path"].as_str().filter(|p| !p.is_empty()) {
                    println!("{path} ({})", s(&v, "status"));
                } else {
                    println!("status: {}", s(&v, "status"));
                }
            } else {
                let v = client.call("notetaker.get", json!({ "id": id })).await?;
                let note = &v["note"];
                let title = s(note, "title");
                if !title.is_empty() {
                    println!("# {title}\n");
                }
                if let Some(md) = note["transcript"]["markdown"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
                    println!("{md}\n");
                }
                let mut segs = v["segments"].as_array().cloned().unwrap_or_default();
                segs.sort_by_key(|seg| seg["sequence"].as_u64().unwrap_or(0));
                let mut raw_lines = Vec::new();
                for seg in segs {
                    let text = s(&seg, "text").trim();
                    if text.is_empty() {
                        continue;
                    }
                    let ms = seg["startMs"].as_i64().unwrap_or(0).max(0);
                    raw_lines.push(format!("[{:02}:{:02}] {}", ms / 60_000, (ms % 60_000) / 1_000, text));
                }
                if !raw_lines.is_empty() {
                    println!("## Raw transcript\n");
                    for line in raw_lines {
                        println!("{line}");
                    }
                }
            }
            Ok(())
        }
        NotetakerCmd::Rm { id, yes } => {
            if !yes {
                if !std::io::stdin().is_terminal() {
                    return Err(CliError::Usage("Refusing to delete without --yes when not interactive.".into()));
                }
                eprint!("Delete Mind Flow session {id} and all its audio? [y/N] ");
                let mut answer = String::new();
                let _ = std::io::stdin().read_line(&mut answer);
                if !answer.trim().eq_ignore_ascii_case("y") {
                    return Err(CliError::Failed("Cancelled.".into()));
                }
            }
            client.call("notetaker.delete", json!({ "id": id })).await?;
            Ok(())
        }
        NotetakerCmd::Other(words) => crate::generated_call(client, "notetaker", words, json_out).await,
    }
}
