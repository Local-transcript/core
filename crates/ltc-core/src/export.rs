//! Transcript and agenda files: the same text the UI's exports and the
//! meeting-folder copy write.
// Ported from local-transcript-ui src/domain/transcript.ts and agenda.ts.
use serde_json::{json, Map, Value};

use crate::summary::speaker_name;

fn sorted(segments: &[Value]) -> Vec<&Value> {
    let mut v: Vec<&Value> = segments.iter().collect();
    v.sort_by_key(|s| s["sequence"].as_i64().unwrap_or(0));
    v
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").to_string()
}

/// Segments with display names (`speaker_0` → the name the user gave, or "Speaker 1").
pub fn named(segments: &[Value], names: &Value) -> Vec<Value> {
    segments
        .iter()
        .map(|s| {
            let mut s = s.clone();
            if let Some(id) = s["speaker"].as_str().map(String::from) {
                s["speaker"] = json!(speaker_name(&id, names));
            }
            s
        })
        .collect()
}

fn item_suffix(i: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(o) = i["owner"].as_str().filter(|o| !o.is_empty()) {
        parts.push(format!("@{o}"));
    }
    if let Some(m) = i["minutes"].as_f64().filter(|m| *m > 0.0) {
        parts.push(format!("{} min", fmt_num(m)));
    }
    if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) }
}

fn fmt_num(n: f64) -> String {
    if n.fract() == 0.0 { format!("{}", n as i64) } else { format!("{n}") }
}

fn total_minutes(items: &[Value]) -> f64 {
    items.iter().map(|i| i["minutes"].as_f64().unwrap_or(0.0)).sum()
}

fn note_lines(i: &Value) -> Vec<String> {
    i["notes"].as_str().filter(|n| !n.is_empty()).map(|n| n.lines().map(|l| format!("   {l}")).collect()).unwrap_or_default()
}

pub fn agenda_markdown(items: &[Value], level: usize) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut lines = vec![format!("{} Agenda", "#".repeat(level)), String::new()];
    for (n, i) in items.iter().enumerate() {
        lines.push(format!("{}. **{}**{}", n + 1, text(i, "title"), item_suffix(i)));
        lines.extend(note_lines(i));
    }
    let total = total_minutes(items);
    if total > 0.0 {
        lines.push(String::new());
        lines.push(format!("_Planned: {} min_", fmt_num(total)));
    }
    lines.join("\n") + "\n"
}

pub fn agenda_text(items: &[Value]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut lines = vec!["Agenda:".to_string()];
    for (n, i) in items.iter().enumerate() {
        lines.push(format!("{}. {}{}", n + 1, text(i, "title"), item_suffix(i)));
        lines.extend(note_lines(i));
    }
    let total = total_minutes(items);
    if total > 0.0 {
        lines.push(format!("Planned: {} min", fmt_num(total)));
    }
    lines.join("\n") + "\n"
}

pub fn agenda_document(title: &str, started_at: i64, items: &[Value]) -> String {
    let date = chrono::DateTime::from_timestamp_millis(started_at).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
    let body = agenda_markdown(items, 2);
    let body = body.strip_prefix("## Agenda\n\n").unwrap_or(&body);
    format!("# Agenda: {} ({date})\n\n{body}", if title.is_empty() { "Untitled" } else { title })
}

/// Agenda items without internal ids or recording marks.
pub fn agenda_json(items: &[Value]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|i| {
                let mut m = i.as_object().cloned().unwrap_or_default();
                m.remove("id");
                Value::Object(m)
            })
            .collect(),
    )
}

pub fn transcript_text(segments: &[Value], agenda: &[Value]) -> String {
    let prefix = if agenda.is_empty() { String::new() } else { format!("{}\nTranscript:\n", agenda_text(agenda)) };
    let lines: Vec<String> = sorted(segments)
        .into_iter()
        .map(|s| {
            let t = s["text"].as_str().unwrap_or("").trim();
            match s["speaker"].as_str() {
                Some(sp) => format!("{sp}: {t}"),
                None => t.to_string(),
            }
        })
        .filter(|l| !l.is_empty())
        .collect();
    prefix + &lines.join("\n")
}

pub fn transcript_markdown(title: &str, recorded_at: i64, segments: &[Value], agenda: &[Value]) -> String {
    let when = chrono::DateTime::from_timestamp_millis(recorded_at)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let agenda_md = if agenda.is_empty() { String::new() } else { format!("{}\n## Transcript\n\n", agenda_markdown(agenda, 2)) };
    let body: Vec<String> = sorted(segments)
        .into_iter()
        .map(|s| {
            let ms = s["startMs"].as_i64().unwrap_or(0).max(0);
            let who = s["speaker"].as_str().map(|sp| format!(" {sp}:")).unwrap_or_default();
            format!("**[{:02}:{:02}]{who}** {}", ms / 60000, (ms % 60000) / 1000, s["text"].as_str().unwrap_or("").trim())
        })
        .collect();
    format!("# {title}\n\nRecorded: {when}\n\n{agenda_md}{}\n", body.join("\n\n"))
}

pub fn transcript_json(meeting_id: &str, title: &str, segments: &[Value], agenda: &[Value]) -> String {
    let mut out = Map::new();
    out.insert("meetingId".into(), json!(meeting_id));
    out.insert("title".into(), json!(title));
    if !agenda.is_empty() {
        out.insert("agenda".into(), agenda_json(agenda));
    }
    let segs: Vec<Value> = sorted(segments)
        .into_iter()
        .map(|s| {
            let mut m = Map::new();
            m.insert("startMs".into(), s["startMs"].clone());
            m.insert("endMs".into(), s["endMs"].clone());
            m.insert("text".into(), s["text"].clone());
            if let Some(sp) = s.get("speaker").filter(|v| v.is_string()) {
                m.insert("speaker".into(), sp.clone());
            }
            Value::Object(m)
        })
        .collect();
    out.insert("segments".into(), Value::Array(segs));
    serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default()
}

/// A meeting's export in one format (`txt`, `md`, `json`).
pub fn render(format: &str, meeting: &Value, segments: &[Value]) -> Result<String, String> {
    let segs = named(segments, &meeting["speakerNames"]);
    let agenda: Vec<Value> = meeting["agenda"]["items"].as_array().cloned().unwrap_or_default();
    let title = meeting["title"].as_str().unwrap_or("Untitled");
    let at = meeting["startedAt"].as_i64().or_else(|| meeting["createdAt"].as_i64()).unwrap_or(0);
    Ok(match format {
        "txt" => transcript_text(&segs, &agenda),
        "md" => transcript_markdown(title, at, &segs, &agenda),
        "json" => transcript_json(meeting["id"].as_str().unwrap_or(""), title, &segs, &agenda),
        "agenda" => agenda_document(title, at, &agenda),
        other => return Err(format!("Unknown format {other}: use txt, md, json, agenda or audio.")),
    })
}

/// File extension for a recording's MIME type (the UI's `fileExtensionForMimeType`).
pub fn audio_extension(mime: &str) -> &'static str {
    let m = mime.to_ascii_lowercase();
    if m.contains("wav") || m.contains("wave") {
        "wav"
    } else if m.contains("flac") {
        "flac"
    } else if m.contains("mpeg") || m.contains("mp3") {
        "mp3"
    } else if m.contains("x-m4a") || m.contains("aac") {
        "m4a"
    } else if m.contains("mp4") {
        "mp4"
    } else if m.contains("ogg") {
        "ogg"
    } else {
        "webm"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_match_the_ui() {
        let agenda = vec![
            json!({ "id": "a", "title": "Budget", "owner": "Ana", "minutes": 10, "notes": "Q4\nQ1" }),
            json!({ "id": "b", "title": "Hiring" }),
        ];
        assert_eq!(agenda_text(&agenda), "Agenda:\n1. Budget (@Ana, 10 min)\n   Q4\n   Q1\n2. Hiring\nPlanned: 10 min\n");
        assert_eq!(
            agenda_markdown(&agenda, 2),
            "## Agenda\n\n1. **Budget** (@Ana, 10 min)\n   Q4\n   Q1\n2. **Hiring**\n\n_Planned: 10 min_\n"
        );
        assert!(agenda_document("Sync", 0, &agenda).starts_with("# Agenda: Sync (1970-01-01)\n\n1. **Budget**"));
        let segs = vec![
            json!({ "sequence": 1, "startMs": 1000, "endMs": 2000, "text": " two ", "speaker": "Bo" }),
            json!({ "sequence": 0, "startMs": 0, "endMs": 1000, "text": "one" }),
        ];
        assert_eq!(transcript_text(&segs, &[]), "one\nBo: two");
        assert!(transcript_text(&segs, &agenda).contains("Planned: 10 min\n\nTranscript:\none\nBo: two"));
        let j: Value = serde_json::from_str(&transcript_json("m", "T", &segs, &agenda)).unwrap();
        assert_eq!(j["segments"][1], json!({ "startMs": 1000, "endMs": 2000, "text": " two ", "speaker": "Bo" }));
        assert_eq!(j["agenda"][0].get("id"), None);
        assert_eq!(audio_extension("audio/ogg;codecs=opus"), "ogg");
        assert_eq!(audio_extension("audio/mp4;codecs=opus"), "mp4");
    }
}
