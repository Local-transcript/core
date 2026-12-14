//! Human output for the terminal (`--json` / piped output skips all of this).
use ltc_protocol::client::Client;
use serde_json::{json, Value};

use crate::CliError;

pub fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()));
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// h:mm:ss / m:ss.
pub fn clock(ms: f64) -> String {
    let total = (ms / 1000.0).max(0.0) as u64;
    let (h, m, sec) = (total / 3600, (total / 60) % 60, total % 60);
    if h > 0 { format!("{h}:{m:02}:{sec:02}") } else { format!("{m}:{sec:02}") }
}

/// Local date + time of a millisecond timestamp (the time zone of this computer,
/// like the default meeting titles).
pub fn date(ms: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => t.format("%Y-%m-%d %H:%M").to_string(),
        chrono::LocalResult::None => String::new(),
    }
}

pub fn status(v: &Value) {
    println!("core: running (version {}, pid {})", s(v, "version"), v["pid"]);
    println!("up:   {}", clock(v["uptimeSecs"].as_f64().unwrap_or(0.0) * 1000.0));
    println!("data: {}", s(v, "dataDir"));
    println!("models: {}", s(v, "modelsDir"));
    println!("busy: {}", if v["busy"] == true { "yes" } else { "no" });
}

pub fn meetings(list: &Value) {
    let rows = list.as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        println!("No meetings yet.");
        return;
    }
    println!("{:<38} {:<20} {:>9}  {:<12} TITLE", "ID", "CREATED", "LENGTH", "TRANSCRIPT");
    for m in rows {
        println!(
            "{:<38} {:<20} {:>9}  {:<12} {}",
            s(&m, "id"),
            m["createdAt"].as_i64().map(date).unwrap_or_default(),
            m["durationMs"].as_f64().map(clock).unwrap_or_default(),
            s(&m, "transcriptionStatus"),
            s(&m, "title"),
        );
    }
}

pub fn meeting(v: &Value) {
    let m = &v["meeting"];
    println!("{}", s(m, "title"));
    println!(
        "{} · {} · transcript: {}",
        m["createdAt"].as_i64().map(date).unwrap_or_default(),
        m["durationMs"].as_f64().map(clock).unwrap_or_default(),
        s(m, "transcriptionStatus")
    );
    if let Some(summary) = m.get("summary").filter(|x| x.is_object()) {
        println!("\nTL;DR: {}", s(summary, "text"));
    }
    let segments = v["segments"].as_array().cloned().unwrap_or_default();
    if !segments.is_empty() {
        println!();
        print!("{}", transcript_text(&segments));
    }
}

pub fn hits(v: &Value) {
    for h in v.as_array().cloned().unwrap_or_default() {
        println!("{}  [{}] {}  {}", s(&h, "meetingId"), clock(h["startMs"].as_f64().unwrap_or(0.0)), s(&h, "title"), s(&h, "text"));
    }
}

pub fn models(v: &Value) {
    // Installed first, then what can be downloaded.
    let rows = v.as_array().cloned().unwrap_or_default();
    for installed in [true, false] {
        for m in rows.iter().filter(|m| (m["installed"] == true) == installed) {
            let name = m.get("name").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| m.to_string());
            let mark = if installed { "installed" } else if m["recommended"] == true { "download (recommended)" } else { "download" };
            println!("{name:<28} {mark}");
        }
    }
}

pub fn event(e: &Value) {
    let kind = s(e, "type");
    let mut rest = e.clone();
    if let Value::Object(map) = &mut rest {
        map.remove("type");
    }
    println!("{kind:<18} {rest}");
}

fn transcript_text(segments: &[Value]) -> String {
    let mut out = String::new();
    for seg in segments {
        let speaker = s(seg, "speaker");
        let who = if speaker.is_empty() { String::new() } else { format!("{speaker}: ") };
        out.push_str(&format!("[{}] {who}{}\n", clock(seg["startMs"].as_f64().unwrap_or(0.0)), s(seg, "text").trim()));
    }
    out
}

/// Transcript exports built from `meetings.get`; audio from `recordings.read`.
pub async fn export(client: &Client, id: &str, format: &str) -> Result<Vec<u8>, CliError> {
    if !matches!(format, "txt" | "md" | "json" | "agenda" | "audio") {
        return Err(CliError::Usage(format!("Unknown format {format}: use txt, md, json, agenda or audio.")));
    }
    // The same files the app exports and writes to the meeting folder.
    let (_, bytes) = client.call_raw("export.meeting", json!({ "meetingId": id, "format": format }), None).await?;
    Ok(bytes.unwrap_or_default())
}

/// Download with a progress line (events on a second connection).
pub async fn download(client: &Client, name: &str, json_out: bool) -> Result<(), CliError> {
    let watcher = crate::connect(false).await.ok();
    let mut rx = match &watcher {
        Some(w) => w.subscribe(&["model.download"]).await.ok(),
        None => None,
    };
    let call = client.call("models.download", json!({ "name": name }));
    tokio::pin!(call);
    loop {
        tokio::select! {
            r = &mut call => {
                if !json_out { eprintln!(); }
                r?;
                if json_out { print_json(&json!({ "name": name, "done": true })); } else { println!("{name}: installed"); }
                return Ok(());
            }
            Some(e) = async { match rx.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => {
                if !json_out && e["name"] == name {
                    let (got, total) = (e["received"].as_f64().unwrap_or(0.0), e["total"].as_f64().unwrap_or(0.0));
                    if total > 0.0 {
                        eprint!("\r{name}: {:>5.1}% of {:.0} MB", got * 100.0 / total, total / 1_048_576.0);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks_and_dates() {
        assert_eq!(clock(65_000.0), "1:05");
        assert_eq!(clock(3_725_000.0), "1:02:05");
        // Local time: the format, whatever this machine's zone.
        let d = date(1_765_620_000_000);
        assert_eq!(d.len(), 16);
        assert!(d.starts_with("2025-12-1") && d.as_bytes()[13] == b':', "{d}");
    }
}
