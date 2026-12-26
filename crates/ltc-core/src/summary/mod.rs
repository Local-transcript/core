//! Meeting summaries: the AI assistant the user configured in Settings →
//! Summaries (setting `llm-config`).
// Ported from local-transcript-ui src/integrations/llm.ts and the summarize
// flow of src/app/store.tsx.
//
// One OpenAI-compatible `POST {baseUrl}{completionsPath}` covers the HTTP
// presets (OpenAI-compatible, Ollama, Open WebUI, Anthropic's compatible
// endpoint, custom); `opencode` and `claude` run the user's own agent CLI.
//
// Privacy: this deliberately sends the transcript to the configured
// endpoint (local Ollama stays on the machine). Every request is recorded in
// the network log (`netlog`).
pub mod claude_code;
pub mod opencode;

use std::sync::Arc;

use ltc_protocol::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::core::Core;
use crate::db;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Extract {
    pub summary: bool,
    pub decisions: bool,
    pub actions: bool,
    pub questions: bool,
}

const DEFAULT_EXTRACT: Extract = Extract { summary: true, decisions: true, actions: true, questions: false };

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LlmConfig {
    pub preset: String,
    pub base_url: String,
    pub completions_path: String,
    pub api_key: String,
    pub model: String,
    pub enabled: Option<bool>,
    pub extract: Option<Extract>,
    pub language: Option<String>,
    pub instructions: Option<String>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            preset: "ollama".into(),
            base_url: "http://localhost:11434/v1".into(),
            completions_path: "/chat/completions".into(),
            api_key: String::new(),
            model: "llama3.1".into(),
            enabled: None,
            extract: None,
            language: None,
            instructions: None,
        }
    }
}

impl LlmConfig {
    /// The stored setting: an object, or (older builds) its JSON text.
    pub fn from_setting(v: &Value) -> Self {
        let v = match v {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        };
        serde_json::from_value(v).unwrap_or_default()
    }

    fn local_agent(&self) -> bool {
        matches!(self.preset.as_str(), "opencode" | "claude")
    }

    /// What is missing before a summary can run (None = ready).
    pub fn problem(&self) -> Option<&'static str> {
        if self.enabled == Some(false) {
            return Some("summaries are off");
        }
        if self.model.trim().is_empty() {
            return Some("no model chosen");
        }
        if !self.local_agent() && self.base_url.trim().is_empty() {
            return Some("no server address");
        }
        None
    }

    fn endpoint(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        let path = match self.completions_path.trim() {
            "" => "/chat/completions",
            p => p,
        };
        if path.starts_with('/') { format!("{base}{path}") } else { format!("{base}/{path}") }
    }

    /// Where a request sends the transcript; None when it stays on this computer.
    pub fn destination(&self) -> Option<String> {
        match self.preset.as_str() {
            "claude" => Some("api.anthropic.com (via Claude Code)".into()),
            // Without a `provider/` in the name OpenCode chooses, and may still send.
            "opencode" => Some(match self.model.split_once('/') {
                Some((p, _)) if !p.is_empty() => format!("{p} (via OpenCode)"),
                _ => "the provider OpenCode chooses".into(),
            }),
            _ => {
                let host = url::Url::parse(&self.base_url).ok()?.host_str()?.to_string();
                (!matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")).then(|| self.base_url.clone())
            }
        }
    }
}

const DEFAULT_SYSTEM: &str = "You summarize meeting transcripts for busy people. Be brief: the reader wants the outcome, not a retelling.
Reply in Markdown with exactly these three sections and nothing else:
# TL;DR
One or two sentences: what the meeting was about and what was decided.
# Key points
At most 7 bullets, each under 20 words: decisions, agreements, important facts, open questions. Skip small talk and anything already in the TL;DR.
# Action items
One bullet per task as \"Owner: task (due date)\"; use \"Unassigned\" when no owner was named and omit the due date when none was given. Write \"- None\" when there are no tasks.
No sub-bullets, no other headings, no text before the first heading or after the last bullet. Write in the language of the transcript.";

/// The system prompt: only the sections asked for, the language and the team's instructions.
pub fn system_prompt(c: &LlmConfig) -> String {
    let instructions = c.instructions.as_deref().map(str::trim).unwrap_or("");
    if c.extract.is_none() && c.language.is_none() && instructions.is_empty() {
        return DEFAULT_SYSTEM.to_string();
    }
    let x = c.extract.clone().unwrap_or(DEFAULT_EXTRACT);
    let mut lines: Vec<String> = vec![
        "You summarize meeting transcripts for busy people. Be brief: the reader wants the outcome, not a retelling.".into(),
        "Reply in Markdown with exactly these sections and nothing else:".into(),
    ];
    if x.summary {
        lines.push("# TL;DR".into());
        lines.push("One or two sentences: what the meeting was about and what was decided.".into());
        lines.push("# Key points".into());
        lines.push("Three to five bullets, each under 20 words: agreements and important facts. Skip small talk and anything already in the TL;DR.".into());
    }
    if x.decisions {
        lines.push("# Decisions".into());
        lines.push("One bullet per decision that was made. Write \"- None\" when nothing was decided.".into());
    }
    if x.actions {
        lines.push("# Action items".into());
        lines.push("One bullet per task as \"Owner: task (due date)\"; use \"Unassigned\" when no owner was named and omit the due date when none was given. Write \"- None\" when there are no tasks.".into());
    }
    if x.questions {
        lines.push("# Open questions".into());
        lines.push("One bullet per question left open. Write \"- None\" when there are none.".into());
    }
    let lang = match c.language.as_deref() {
        None | Some("") | Some("meeting") => "Write in the language of the transcript.".to_string(),
        Some(l) => format!("Write in {l}."),
    };
    lines.push(format!("No sub-bullets, no other headings, no text before the first heading or after the last bullet. {lang}"));
    if !instructions.is_empty() {
        lines.push(String::new());
        lines.push("Team instructions:".into());
        lines.push(instructions.to_string());
    }
    lines.join("\n")
}

pub fn user_prompt(title: &str, transcript: &str) -> String {
    let title = if title.is_empty() { "Untitled" } else { title };
    format!("Meeting title: {title}\n\nTranscript:\n{transcript}")
}

#[derive(Debug, Default, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Parsed {
    pub summary: String,
    pub key_points: Vec<String>,
    pub action_items: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decisions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_questions: Option<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Section {
    Summary,
    KeyPoints,
    ActionItems,
    Decisions,
    OpenQuestions,
}

fn section_for(heading: &str) -> Option<Section> {
    let mut h = String::new();
    let mut space = false;
    for ch in heading.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch == ';' {
            if space && !h.is_empty() {
                h.push(' ');
            }
            h.push(ch);
            space = false;
        } else {
            space = true;
        }
    }
    let starts = |words: &[&str]| {
        words.iter().any(|w| h == *w || h.strip_prefix(w).is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == ';')))
    };
    if starts(&["tl;dr", "tldr", "summary"]) {
        Some(Section::Summary)
    } else if starts(&["key points", "highlights"]) {
        Some(Section::KeyPoints)
    } else if starts(&["decisions", "decided"]) {
        Some(Section::Decisions)
    } else if starts(&["open questions", "questions", "unresolved"]) {
        Some(Section::OpenQuestions)
    } else if starts(&["action items", "actions", "next steps", "tasks", "todo", "to do"]) {
        Some(Section::ActionItems)
    } else {
        None
    }
}

fn is_none_bullet(s: &str) -> bool {
    let t = s.trim().trim_end_matches('.').to_lowercase();
    matches!(t.as_str(), "none" | "n/a" | "no action items" | "-")
}

fn heading_text(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix('#') {
        let rest = rest.trim_start_matches('#');
        let t = rest.trim().trim_end_matches('#').trim();
        return (!t.is_empty() && line.chars().take_while(|c| *c == '#').count() <= 6).then_some(t);
    }
    let inner = line.strip_prefix("**")?;
    let inner = inner.strip_suffix(':').unwrap_or(inner);
    let inner = inner.strip_suffix("**")?;
    let inner = inner.strip_suffix(':').unwrap_or(inner);
    (!inner.is_empty()).then_some(inner)
}

fn bullet_text(line: &str) -> Option<&str> {
    for p in ["- ", "* ", "• "] {
        if let Some(r) = line.strip_prefix(p) {
            return Some(r.trim());
        }
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some(r.trim());
        }
    }
    None
}

/// Split a model reply into TL;DR, key points, action items, decisions, questions.
pub fn parse_reply(content: &str) -> Parsed {
    let text = content.trim();
    let mut summary: Vec<&str> = Vec::new();
    let (mut key, mut actions, mut decisions, mut questions) = (vec![], vec![], vec![], vec![]);
    let mut current: Option<Section> = None;
    let mut saw = false;
    for raw in text.split('\n') {
        let line = raw.trim();
        if let Some(section) = heading_text(line).and_then(section_for) {
            current = Some(section);
            saw = true;
            continue;
        }
        match current {
            None | Some(Section::Summary) => summary.push(raw),
            Some(s) => {
                if let Some(b) = bullet_text(line).filter(|b| !b.is_empty() && !is_none_bullet(b)) {
                    let list = match s {
                        Section::KeyPoints => &mut key,
                        Section::ActionItems => &mut actions,
                        Section::Decisions => &mut decisions,
                        _ => &mut questions,
                    };
                    list.push(b.to_string());
                }
            }
        }
    }
    if !saw {
        return Parsed { summary: text.to_string(), ..Default::default() };
    }
    Parsed {
        summary: summary.join("\n").trim().to_string(),
        key_points: key,
        action_items: actions,
        decisions: (!decisions.is_empty()).then_some(decisions),
        open_questions: (!questions.is_empty()).then_some(questions),
    }
}

/// "Speaker 2" for `speaker_1`, unless the user named them.
pub fn speaker_name(id: &str, names: &Value) -> String {
    if let Some(n) = names.get(id).and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) {
        return n.to_string();
    }
    match id.strip_prefix("speaker_").and_then(|n| n.parse::<u32>().ok()) {
        Some(n) => format!("Speaker {}", n + 1),
        None => id.to_string(),
    }
}

/// The transcript as Markdown (the UI's `segmentsToMarkdown`, speaker names applied).
pub fn transcript_markdown(meeting: &Value, segments: &[Value]) -> String {
    let title = meeting["title"].as_str().unwrap_or("Untitled");
    let at = meeting["startedAt"].as_i64().or_else(|| meeting["createdAt"].as_i64()).unwrap_or(0);
    let when = chrono::DateTime::from_timestamp_millis(at)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let mut segs: Vec<&Value> = segments.iter().collect();
    segs.sort_by_key(|s| s["sequence"].as_i64().unwrap_or(0));
    let names = &meeting["speakerNames"];
    let body: Vec<String> = segs
        .iter()
        .map(|s| {
            let ms = s["startMs"].as_i64().unwrap_or(0).max(0);
            let who = s["speaker"].as_str().map(|sp| format!(" {}:", speaker_name(sp, names))).unwrap_or_default();
            format!("**[{:02}:{:02}]{who}** {}", ms / 60000, (ms % 60000) / 1000, s["text"].as_str().unwrap_or("").trim())
        })
        .collect();
    format!("# {title}\n\nRecorded: {when}\n\n{}\n", body.join("\n\n"))
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())
}

/// POST to an OpenAI-compatible chat endpoint.
fn post(c: &LlmConfig, body: &Value) -> Result<Value, String> {
    let mut req = http_client()?
        .post(c.endpoint())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string());
    if !c.api_key.trim().is_empty() {
        req = req.bearer_auth(c.api_key.trim());
    }
    let resp = req.send().map_err(|e| format!("Could not reach {}: {e}", c.endpoint()))?;
    let status = resp.status();
    if !status.is_success() {
        let detail: String = resp.text().unwrap_or_default().chars().take(200).collect();
        return Err(format!("LLM {status}: {}", if detail.is_empty() { "request failed".into() } else { detail }));
    }
    let text = resp.text().map_err(|e| format!("LLM reply could not be read: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("LLM reply is not JSON: {e}"))
}

/// One summary run (blocking): returns the parsed reply and, for Claude Code, its session id.
pub fn summarize_blocking(c: &LlmConfig, title: &str, transcript: &str) -> Result<(Parsed, Option<String>), String> {
    match c.preset.as_str() {
        "opencode" => {
            let message = format!(
                "{}\n\n{}\n\nAnswer directly with the Markdown sections. Do not call any tools; use only the attached transcript.",
                system_prompt(c),
                user_prompt(title, transcript)
            );
            let text = opencode::summarize_blocking(
                opencode::find_opencode().ok_or("OpenCode CLI not found. Install it from opencode.ai.")?,
                opencode::OpencodeSummarizeRequest { model: c.model.trim().into(), message, transcript: transcript.into() },
            )?;
            if text.trim().is_empty() {
                return Err("OpenCode returned an empty reply".into());
            }
            Ok((parse_reply(&text), None))
        }
        "claude" => {
            let t = if title.is_empty() { "Untitled" } else { title };
            let reply = claude_code::summarize_blocking(
                claude_code::find_claude().ok_or(CLAUDE_NOT_FOUND)?,
                claude_code::ClaudeSummarizeRequest {
                    model: c.model.trim().into(),
                    system: system_prompt(c),
                    message: format!("Summarize the meeting \"{t}\". Its transcript is attached below."),
                    transcript: user_prompt(title, transcript),
                    title: format!("Meeting summary: {t}"),
                },
            )?;
            if reply.text.trim().is_empty() {
                return Err("Claude Code returned an empty reply".into());
            }
            Ok((parse_reply(&reply.text), reply.session_id))
        }
        _ => {
            let data = post(c, &json!({
                "model": c.model.trim(),
                "messages": [
                    { "role": "system", "content": system_prompt(c) },
                    { "role": "user", "content": user_prompt(title, transcript) },
                ],
                "temperature": 0.2,
            }))?;
            let content = data["choices"][0]["message"]["content"].as_str().map(str::trim).unwrap_or("");
            if content.is_empty() {
                return Err("LLM returned an empty reply".into());
            }
            Ok((parse_reply(content), None))
        }
    }
}

/// One free-form AI call (blocking) with the configured assistant: `system` rules, `intro` (the
/// task and any notes) and the transcript. Used by Fill in notes; returns the reply text.
pub fn complete_blocking(c: &LlmConfig, system: &str, intro: &str, transcript: &str, label: &str) -> Result<String, String> {
    let text = match c.preset.as_str() {
        "opencode" => opencode::summarize_blocking(
            opencode::find_opencode().ok_or("OpenCode CLI not found. Install it from opencode.ai.")?,
            opencode::OpencodeSummarizeRequest {
                model: c.model.trim().into(),
                message: format!("{system}\n\n{intro}\n\nAnswer directly. Do not call any tools; use only the attached transcript."),
                transcript: transcript.into(),
            },
        )?,
        "claude" => {
            claude_code::summarize_blocking(
                claude_code::find_claude().ok_or(CLAUDE_NOT_FOUND)?,
                claude_code::ClaudeSummarizeRequest {
                    model: c.model.trim().into(),
                    system: system.into(),
                    message: intro.into(),
                    transcript: transcript.into(),
                    title: label.into(),
                },
            )?
            .text
        }
        _ => {
            let data = post(c, &json!({
                "model": c.model.trim(),
                "messages": [
                    { "role": "system", "content": system },
                    { "role": "user", "content": format!("{intro}\n\nTranscript:\n{transcript}") },
                ],
                "temperature": 0.2,
            }))?;
            data["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string()
        }
    };
    if text.trim().is_empty() {
        return Err("The AI returned an empty reply".into());
    }
    Ok(text)
}

const CLAUDE_NOT_FOUND: &str = "Claude Code CLI not found. Install it from claude.com/claude-code and run `claude` once to log in.";

/// Round-trip check; returns the model names the provider reports.
pub fn test_blocking(c: &LlmConfig) -> Result<Vec<String>, String> {
    match c.preset.as_str() {
        "opencode" => {
            let s = opencode::status_blocking();
            if !s.available {
                return Err("OpenCode CLI not found. Install it from opencode.ai.".into());
            }
            Ok(s.models)
        }
        "claude" => {
            let s = claude_code::status_blocking();
            if !s.available {
                return Err(CLAUDE_NOT_FOUND.into());
            }
            Ok(s.models)
        }
        _ => {
            let data = post(c, &json!({
                "model": c.model.trim(),
                "messages": [{ "role": "user", "content": "Reply with the single word: ok" }],
                "max_tokens": 8,
                "temperature": 0,
            }))?;
            Ok(data["data"].as_array().map(|a| a.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect()).unwrap_or_default())
        }
    }
}

impl Core {
    pub(crate) async fn summary(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        let failed = |e: String| RpcError::failed(e);
        match method {
            "summary.run" => {
                let id = params["meetingId"].as_str().ok_or_else(|| RpcError::new(ltc_protocol::codes::INVALID_PARAMS, "meetingId is required"))?.to_string();
                self.run_summary(id, params.get("config").cloned()).await
            }
            "summary.text" => {
                let title = params["title"].as_str().unwrap_or("").to_string();
                let transcript = params["transcript"].as_str().ok_or_else(|| RpcError::new(ltc_protocol::codes::INVALID_PARAMS, "transcript is required"))?.to_string();
                let config = match params.get("config") {
                    Some(c) if !c.is_null() => LlmConfig::from_setting(c),
                    _ => LlmConfig::from_setting(&self.settings_map().await["llm-config"]),
                };
                if let Some(p) = config.problem() {
                    return Err(failed(format!("Set up the AI assistant first: {p}.")));
                }
                if let Some(where_) = config.destination() {
                    self.note_first(&where_, &format!("Summarized \"{title}\" (preview)"), "Full transcript").await?;
                }
                let (parsed, session) = tokio::task::spawn_blocking(move || summarize_blocking(&config, &title, &transcript))
                    .await
                    .map_err(|e| failed(e.to_string()))?
                    .map_err(failed)?;
                let mut v = json!(parsed);
                if let Some(s) = session {
                    v["sessionId"] = json!(s);
                }
                Ok(v)
            }
            "summary.test" => {
                let config = match params.get("config") {
                    Some(c) if !c.is_null() => LlmConfig::from_setting(c),
                    _ => LlmConfig::from_setting(&self.settings_map().await["llm-config"]),
                };
                if let Some(where_) = config.destination() {
                    let (why, sent) = ("Tested the AI assistant connection", "A one-word test prompt");
                    // OpenCode and Claude Code are only asked for their version and models.
                    if config.local_agent() {
                        self.log_network(&where_, why, sent).await;
                    } else {
                        self.note_first(&where_, why, sent).await?;
                    }
                }
                let models = tokio::task::spawn_blocking(move || test_blocking(&config)).await.map_err(|e| failed(e.to_string()))?.map_err(failed)?;
                Ok(json!({ "models": models }))
            }
            "summary.agents" => {
                let (oc, cl) = tokio::task::spawn_blocking(|| (opencode::status_blocking(), claude_code::status_blocking()))
                    .await
                    .map_err(|e| failed(e.to_string()))?;
                Ok(json!({ "opencode": oc, "claude": cl }))
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }

    async fn run_summary(self: &Arc<Self>, id: String, config: Option<Value>) -> Result<Value, RpcError> {
        let failed = |e: String| RpcError::failed(e);
        let config = match config {
            Some(c) if !c.is_null() => LlmConfig::from_setting(&c),
            _ => LlmConfig::from_setting(&self.settings_map().await["llm-config"]),
        };
        if let Some(p) = config.problem() {
            return Err(failed(format!("Set up the AI assistant first: {p}.")));
        }
        let dir = self.ctx.user_dir.clone();
        let mid = id.clone();
        let (meeting, segments) = tokio::task::spawn_blocking(move || -> Result<(Value, Vec<Value>), String> {
            let conn = db::open(&dir)?;
            Ok((db::get(&conn, "meetings", &mid)?, db::get_by_index(&conn, "segments", "meetingId", &mid)?))
        })
        .await
        .map_err(|e| failed(e.to_string()))?
        .map_err(failed)?;
        if meeting.is_null() {
            return Err(failed("Meeting not found".into()));
        }
        if meeting["transcriptionStatus"] != "completed" {
            return Err(failed("Transcribe the meeting before summarizing it".into()));
        }
        let title = meeting["title"].as_str().unwrap_or("").to_string();
        let markdown = transcript_markdown(&meeting, &segments);
        if let Some(where_) = config.destination() {
            let noted = self.note_first(&where_, &format!("Summarized \"{title}\""), &format!("Full transcript ({} lines)", segments.len())).await;
            if let Err(e) = noted {
                self.emit("job.progress", json!({ "job": "summary", "meetingId": id, "stage": "failed", "error": e.message }));
                return Err(e);
            }
        }
        self.emit("job.progress", json!({ "job": "summary", "meetingId": id, "stage": "running" }));
        let cfg = config.clone();
        let outcome = tokio::task::spawn_blocking(move || summarize_blocking(&cfg, &title, &markdown)).await.map_err(|e| failed(e.to_string()))?;
        let (parsed, session) = match outcome {
            Ok(v) => v,
            Err(e) => {
                self.emit("job.progress", json!({ "job": "summary", "meetingId": id, "stage": "failed", "error": e }));
                return Err(failed(e));
            }
        };
        let mut summary = json!({
            "text": parsed.summary,
            "keyPoints": parsed.key_points,
            "actionItems": parsed.action_items,
            "model": config.model.trim(),
            "createdAt": crate::recording::now_ms() as i64,
        });
        if let Some(d) = parsed.decisions {
            summary["decisions"] = json!(d);
        }
        if let Some(q) = parsed.open_questions {
            summary["openQuestions"] = json!(q);
        }
        if let Some(s) = session {
            summary["sessionId"] = json!(s);
        }
        let dir = self.ctx.user_dir.clone();
        let mid = id.clone();
        let mut patch = serde_json::Map::new();
        patch.insert("summary".into(), summary.clone());
        tokio::task::spawn_blocking(move || db::patch(&mut db::open(&dir)?, "meetings", &mid, patch))
            .await
            .map_err(|e| failed(e.to_string()))?
            .map_err(failed)?;
        self.emit("job.progress", json!({ "job": "summary", "meetingId": id, "stage": "done" }));
        self.emit("meeting.changed", json!({ "meetingId": id }));
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_and_skips_none() {
        let p = parse_reply("# TL;DR\nWe ship Friday.\n\n## Key points\n- Budget ok\n* QA done\n\n# Action items\n- Ana: deploy (Friday)\n- None\n# Decisions\n1. Ship it");
        assert_eq!(p.summary, "We ship Friday.");
        assert_eq!(p.key_points, ["Budget ok", "QA done"]);
        assert_eq!(p.action_items, ["Ana: deploy (Friday)"]);
        assert_eq!(p.decisions.as_deref(), Some(&["Ship it".to_string()][..]));
        assert_eq!(p.open_questions, None);
    }

    #[test]
    fn bold_headings_and_plain_replies() {
        let p = parse_reply("**Summary:**\nShort.\n**Next steps**\n- Bo: write docs");
        assert_eq!(p.summary, "Short.");
        assert_eq!(p.action_items, ["Bo: write docs"]);
        assert_eq!(parse_reply("Just text.").summary, "Just text.");
    }

    #[test]
    fn prompt_follows_the_settings() {
        assert_eq!(system_prompt(&LlmConfig::default()), DEFAULT_SYSTEM);
        let c = LlmConfig {
            extract: Some(Extract { summary: false, decisions: true, actions: false, questions: true }),
            language: Some("Polish".into()),
            instructions: Some("Team Zeta".into()),
            ..Default::default()
        };
        let s = system_prompt(&c);
        assert!(s.contains("# Decisions") && s.contains("# Open questions") && !s.contains("# TL;DR"));
        assert!(s.contains("Write in Polish.") && s.ends_with("Team instructions:\nTeam Zeta"));
    }

    #[test]
    fn destination_and_problems() {
        let mut c = LlmConfig::default();
        assert_eq!(c.destination(), None);
        c.base_url = "https://api.openai.com/v1".into();
        assert_eq!(c.destination().as_deref(), Some("https://api.openai.com/v1"));
        c.preset = "opencode".into();
        c.model = "anthropic/claude".into();
        assert_eq!(c.destination().as_deref(), Some("anthropic (via OpenCode)"));
        c.model = String::new();
        assert_eq!(c.problem(), Some("no model chosen"));
        assert_eq!(LlmConfig::from_setting(&json!("{\"preset\":\"claude\",\"model\":\"opus\"}")).preset, "claude");
    }

    #[test]
    fn markdown_names_speakers_in_order() {
        let m = json!({ "title": "Sync", "startedAt": 0, "speakerNames": { "speaker_0": "Ana" } });
        let segs = vec![
            json!({ "sequence": 1, "startMs": 65000, "text": " later ", "speaker": "speaker_1" }),
            json!({ "sequence": 0, "startMs": 0, "text": "hi", "speaker": "speaker_0" }),
        ];
        let md = transcript_markdown(&m, &segs);
        assert!(md.starts_with("# Sync\n\nRecorded: "));
        assert!(md.ends_with("**[00:00] Ana:** hi\n\n**[01:05] Speaker 2:** later\n"));
    }

    /// An OpenAI-compatible server on localhost: summary.run end to end.
    #[tokio::test]
    async fn summarizes_through_an_openai_compatible_endpoint() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 65536];
            let mut got = Vec::new();
            loop {
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got);
                if let Some(h) = text.find("\r\n\r\n") {
                    let len: usize = text.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
                    if got.len() >= h + 4 + len {
                        break;
                    }
                }
            }
            let body = r##"{"choices":[{"message":{"content":"# TL;DR\nDone.\n# Key points\n- One\n# Action items\n- Ana: ship"}}]}"##;
            write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).unwrap();
            String::from_utf8_lossy(&got).to_string()
        });
        let root = tempfile::tempdir().unwrap();
        let core = Core::open(crate::core::CoreConfig { data_dir: root.path().into(), models_dir: None, whisper_cli: None, diarize_dir: None, mirror_dir: Some(std::env::temp_dir().join(format!("ltc-test-mirror-{}", std::process::id()))), calendar_allowed_hosts: crate::core::all_hosts() }).unwrap();
        {
            let mut conn = db::open(root.path()).unwrap();
            db::put(&mut conn, "meetings", &json!({ "id": "m", "title": "Sync", "createdAt": 1, "transcriptionStatus": "completed" })).unwrap();
            db::put(&mut conn, "segments", &json!({ "id": "m-seg-0", "meetingId": "m", "sequence": 0, "startMs": 0, "text": "We ship." })).unwrap();
        }
        let config = json!({ "preset": "ollama", "baseUrl": format!("http://127.0.0.1:{port}/v1"), "model": "llama3.1" });
        let s = core.summary("summary.run", json!({ "meetingId": "m", "config": config })).await.unwrap();
        assert_eq!(s["text"], "Done.");
        assert_eq!(s["actionItems"], json!(["Ana: ship"]));
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/chat/completions"));
        assert!(request.contains("We ship."));
        let stored = db::get(&db::open(root.path()).unwrap(), "meetings", "m").unwrap();
        assert_eq!(stored["summary"]["keyPoints"], json!(["One"]));
    }
}
