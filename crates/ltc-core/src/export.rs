//! Transcript and agenda files: the same text the UI's exports and the
//! meeting-folder copy write.
// Ported from local-transcript-ui src/domain/transcript.ts and agenda.ts.
use serde_json::{json, Map, Value};

use crate::summary::speaker_name;

pub(crate) fn sorted(segments: &[Value]) -> Vec<&Value> {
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

/// The notes as shown, without the AI points the owner removed: `(is_ai, text)` per line.
fn notes_entries(meeting: &Value) -> Vec<(bool, String)> {
    if !meeting["notes"].is_object() {
        return vec![];
    }
    crate::notes::view(&meeting["notes"])
        .into_iter()
        .filter(|e| e["removed"].as_bool() != Some(true))
        .map(|e| (e["kind"] == "ai", e["text"].as_str().unwrap_or("").to_string()))
        .collect()
}

/// The meeting's notes as a Markdown document (`notes.md`); `None` when it has no notes.
pub fn notes_markdown(meeting: &Value) -> Option<String> {
    let entries = notes_entries(meeting);
    if entries.is_empty() {
        return None;
    }
    let title = meeting["title"].as_str().unwrap_or("Untitled");
    let body: Vec<String> = entries.iter().map(|(ai, t)| if *ai { format!("- {t} *(AI)*") } else { t.clone() }).collect();
    Some(format!("# {title}\n\n## Notes\n\n{}\n", body.join("\n\n")))
}

/// A meeting's export in one format (`txt`, `md`, `json`).
pub fn render(format: &str, meeting: &Value, segments: &[Value]) -> Result<String, String> {
    let segs = named(segments, &meeting["speakerNames"]);
    let agenda: Vec<Value> = meeting["agenda"]["items"].as_array().cloned().unwrap_or_default();
    let title = meeting["title"].as_str().unwrap_or("Untitled");
    let at = meeting["startedAt"].as_i64().or_else(|| meeting["createdAt"].as_i64()).unwrap_or(0);
    let notes = notes_entries(meeting);
    Ok(match format {
        "txt" => {
            let base = transcript_text(&segs, &agenda);
            if notes.is_empty() {
                base
            } else {
                let lines: Vec<String> = notes.iter().map(|(ai, t)| if *ai { format!("(AI) {t}") } else { t.clone() }).collect();
                format!("Notes:\n{}\n\n{base}", lines.join("\n"))
            }
        }
        "md" => {
            let base = transcript_markdown(title, at, &segs, &agenda);
            let head = base.find("\n\nRecorded: ").and_then(|i| base[i + 2..].find("\n\n").map(|j| i + 2 + j + 2));
            match (notes.is_empty(), head) {
                (false, Some(at)) => {
                    let lines: Vec<String> = notes.iter().map(|(ai, t)| if *ai { format!("- {t} *(AI)*") } else { t.clone() }).collect();
                    format!("{}## Notes\n\n{}\n\n{}", &base[..at], lines.join("\n\n"), &base[at..])
                }
                _ => base,
            }
        }
        "json" => {
            let base = transcript_json(meeting["id"].as_str().unwrap_or(""), title, &segs, &agenda);
            if notes.is_empty() {
                base
            } else {
                let mut v: Value = serde_json::from_str(&base).map_err(|e| e.to_string())?;
                let lines: Vec<Value> = notes.iter().map(|(ai, t)| json!({ "kind": if *ai { "ai" } else { "owner" }, "text": t })).collect();
                v["notes"] = json!({ "text": meeting["notes"]["text"], "updatedAt": meeting["notes"]["updatedAt"], "view": lines });
                serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
            }
        }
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

    #[test]
    fn exports_carry_the_notes() {
        let segs = vec![json!({ "sequence": 0, "startMs": 0, "endMs": 1, "text": "hello" })];
        let plain = json!({ "id": "m", "title": "T", "startedAt": 0 });
        let with = json!({ "id": "m", "title": "T", "startedAt": 0, "notes": { "text": "a\nb", "version": 1, "updatedAt": 7,
            "enhanced": { "blocks": [{ "kind": "owner", "text": "a" }, { "kind": "ai", "text": "pt" }, { "kind": "ai", "text": "gone", "removed": true }] } } });
        // Without notes the output is what it was.
        assert_eq!(render("txt", &plain, &segs).unwrap(), "hello");
        assert_eq!(render("txt", &with, &segs).unwrap(), "Notes:\na\n(AI) pt\nb\n\nhello");
        let md = render("md", &with, &segs).unwrap();
        assert!(md.starts_with("# T\n\nRecorded: ") && md.contains("\n\n## Notes\n\na\n\n- pt *(AI)*\n\nb\n\n**[00:00]** hello"), "{md}");
        let j: Value = serde_json::from_str(&render("json", &with, &segs).unwrap()).unwrap();
        assert_eq!(j["notes"]["text"], "a\nb");
        assert_eq!(j["notes"]["view"].as_array().unwrap().len(), 3);
        assert!(serde_json::from_str::<Value>(&render("json", &plain, &segs).unwrap()).unwrap().get("notes").is_none());
        assert!(notes_markdown(&plain).is_none());
    }
}
