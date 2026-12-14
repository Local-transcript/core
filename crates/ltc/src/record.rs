//! `ltc record …` and `ltc transcribe …`: the core does the work; these
//! commands start it and, in a terminal, follow it live (level meter + timer,
//! progress). Ctrl+C stops the recording (saved) or cancels the transcription.
//! Leaving with `--detach` lets the core carry on alone.
use clap::Subcommand;
use ltc_protocol::client::Client;
use serde_json::json;

use crate::{output, CliError};

#[derive(Subcommand)]
pub enum RecordCmd {
    /// Start recording a meeting; in a terminal, show levels until Ctrl+C stops it.
    Start {
        /// speaker (microphone) | device (system sound) | dual (both, mixed)
        #[arg(long, default_value = "speaker")]
        mode: String,
        #[arg(long)]
        title: Option<String>,
        /// Microphone id or name (see `ltc devices`).
        #[arg(long)]
        mic: Option<String>,
        /// Output to record system sound from.
        #[arg(long)]
        output: Option<String>,
        /// Keep 16 kHz audio for live transcription.
        #[arg(long)]
        live: bool,
        /// Return at once; the core keeps recording (`ltc record stop` later).
        #[arg(long, short)]
        detach: bool,
    },
    /// Pause the running recording (paused time is not recorded).
    Pause,
    /// Resume a paused recording.
    Resume,
    /// Stop and save the running recording.
    Stop,
    /// State, time and levels of the running recording.
    Status,
    /// Any other `recording.*` method (`ltc api` lists them).
    #[command(external_subcommand)]
    Other(Vec<String>),
}

/// A level bar for one input (dBFS → 0..20 cells).
fn bar(db: f64) -> String {
    let cells = (((db + 60.0) / 60.0).clamp(0.0, 1.0) * 20.0).round() as usize;
    format!("{}{}", "█".repeat(cells), "·".repeat(20 - cells))
}

pub async fn record(client: &Client, command: RecordCmd, json_out: bool) -> Result<(), CliError> {
    match command {
        RecordCmd::Start { mode, title, mic, output: out, live, detach } => {
            let follow = !detach && !json_out;
            // Subscribe first so no level is missed.
            let watcher = if follow { Some(crate::connect(false).await?) } else { None };
            let mut rx = match &watcher {
                Some(w) => Some(w.subscribe(&["recording."]).await?),
                None => None,
            };
            let started = client
                .call("recording.start", json!({ "mode": mode, "title": title, "microphone": mic, "output": out, "live": live }))
                .await?;
            let id = started["meetingId"].as_str().unwrap_or_default().to_string();
            let Some(rx) = rx.as_mut() else {
                if json_out { output::print_json(&started) } else { println!("{id}") }
                return Ok(());
            };
            let inputs: Vec<String> = started["inputs"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
            eprintln!("Recording {id} from {} — Ctrl+C stops and saves.", inputs.join(" + "));
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    e = rx.recv() => {
                        let Some(e) = e else { break };
                        if e["meetingId"] != id.as_str() { continue; }
                        match e["type"].as_str() {
                            Some("recording.levels") => {
                                let bars: Vec<String> = e["levels"].as_array().into_iter().flatten().map(|l| bar(l.as_f64().unwrap_or(-120.0))).collect();
                                let state = if e["state"] == "paused" { " paused" } else { "" };
                                eprint!("\r● {}  {}{state}   ", output::clock(e["elapsedMs"].as_f64().unwrap_or(0.0)), bars.join("  "));
                            }
                            Some("recording.state") if e["state"] == "stopped" => { eprintln!(); println!("Stopped elsewhere: {id}"); return Ok(()); }
                            Some("recording.state") if e["state"] == "error" => {
                                eprintln!("\n{}", e["error"].as_str().unwrap_or("Recording error"));
                            }
                            _ => {}
                        }
                    }
                }
            }
            eprintln!();
            let stopped = client.call("recording.stop", json!({})).await?;
            println!("Saved {id}: {}", output::clock(stopped["durationMs"].as_f64().unwrap_or(0.0)));
            if stopped["unsavedChunks"].as_u64().unwrap_or(0) > 0 {
                eprintln!("Warning: {} chunks could not be saved; the recording has gaps.", stopped["unsavedChunks"]);
            }
            Ok(())
        }
        RecordCmd::Other(words) => crate::generated_call(client, "record", words, json_out).await,
        RecordCmd::Pause => client.call("recording.pause", json!({})).await.map(|_| ()).map_err(Into::into),
        RecordCmd::Resume => client.call("recording.resume", json!({})).await.map(|_| ()).map_err(Into::into),
        RecordCmd::Stop => {
            let v = client.call("recording.stop", json!({})).await?;
            if json_out {
                output::print_json(&v);
            } else {
                println!("Saved {}: {}", v["meetingId"].as_str().unwrap_or_default(), output::clock(v["durationMs"].as_f64().unwrap_or(0.0)));
            }
            Ok(())
        }
        RecordCmd::Status => {
            let v = client.call("recording.status", json!({})).await?;
            if json_out {
                output::print_json(&v);
            } else if v["state"] == "idle" {
                println!("Not recording.");
            } else {
                let bars: Vec<String> = v["levels"].as_array().into_iter().flatten().map(|l| bar(l.as_f64().unwrap_or(-120.0))).collect();
                println!("{} {}  {}  {}", v["state"].as_str().unwrap_or_default(), v["meetingId"].as_str().unwrap_or_default(), output::clock(v["elapsedMs"].as_f64().unwrap_or(0.0)), bars.join("  "));
                if let Some(e) = v["error"].as_str() {
                    println!("error: {e}");
                }
            }
            Ok(())
        }
    }
}

pub async fn transcribe(client: &Client, id: String, model: Option<String>, language: Option<String>, detach: bool, json_out: bool) -> Result<(), CliError> {
    let params = |wait: bool| json!({ "meetingId": id, "model": model, "language": language, "wait": wait });
    if json_out && !detach {
        output::print_json(&client.call("transcription.start", params(true)).await?);
        return Ok(());
    }
    if detach {
        let v = client.call("transcription.start", params(false)).await?;
        if json_out { output::print_json(&v) } else { println!("Transcribing {id} in the core (`ltc events --type job.` to follow).") }
        return Ok(());
    }
    let watcher = crate::connect(false).await?;
    let mut rx = watcher.subscribe(&["job.progress"]).await?;
    let v = client.call("transcription.start", params(false)).await?;
    if v["alreadyRunning"] == true {
        eprintln!("Already transcribing; following it.");
    }
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                client.call("transcription.cancel", json!({ "meetingId": id })).await?;
                eprintln!("\nCancelling…");
            }
            e = rx.recv() => {
                let Some(e) = e else { return Err(CliError::Failed("The core went away.".into())) };
                if e["meetingId"] != id.as_str() || e["job"] != "transcription" { continue; }
                match e["stage"].as_str().unwrap_or_default() {
                    "done" => {
                        eprintln!();
                        let m = client.call("meetings.get", json!({ "id": id })).await?;
                        output::meeting(&m);
                        return Ok(());
                    }
                    "failed" => { eprintln!(); return Err(CliError::Failed(e["error"].as_str().unwrap_or("Transcription failed").to_string())); }
                    "cancelled" => { eprintln!(); return Err(CliError::Failed("Cancelled.".into())); }
                    stage => eprint!("\r{stage:<16} {:>3}%   ", e["percent"].as_f64().unwrap_or(0.0)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bars_scale_from_silence_to_full() {
        assert_eq!(super::bar(-120.0), "·".repeat(20));
        assert_eq!(super::bar(0.0), "█".repeat(20));
        assert_eq!(super::bar(-30.0).chars().filter(|&c| c == '█').count(), 10);
    }
}
