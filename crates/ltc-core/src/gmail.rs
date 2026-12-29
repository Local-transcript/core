//! Gmail integration: build plain-text meeting drafts, create drafts in Gmail,
//! and send emails via Gmail API v1. All network calls go through `Core::google_request`.
use std::sync::Arc;

use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use ltc_protocol::{codes, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::core::{blocking, Core};
use crate::db;
use crate::google::{GoogleScope, HttpMethod};
use crate::recording::now_ms;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct GmailDraft {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GmailMessageRecord {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub kind: String,
    pub to: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub cc: Vec<String>,
    pub subject: String,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_url: Option<String>,
}

fn has_header_break(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

fn is_valid_email(addr: &str) -> bool {
    if has_header_break(addr) {
        return false;
    }
    let bad = |c: char| c.is_whitespace() || c.is_control() || "@<>,;:\"".contains(c);
    let Some((local, domain)) = addr.split_once('@') else { return false };
    let Some((name, tld)) = domain.rsplit_once('.') else { return false };
    !local.is_empty() && !name.is_empty() && !tld.is_empty() && !local.chars().any(bad) && !name.chars().any(bad) && !tld.chars().any(bad)
}

fn validate_addresses(label: &str, addrs: &[String]) -> Result<Vec<String>, RpcError> {
    let mut out = Vec::new();
    for raw in addrs {
        if has_header_break(raw) {
            return Err(RpcError::new(codes::INVALID_PARAMS, format!("{label} address contains invalid line break characters.")));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_valid_email(trimmed) {
            return Err(RpcError::new(codes::INVALID_PARAMS, format!("Invalid {label} email address: {trimmed}")));
        }
        let lower = trimmed.to_lowercase();
        if !out.contains(&lower) {
            out.push(lower);
        }
    }
    Ok(out)
}

fn encode_subject_header(subject: &str) -> Result<String, RpcError> {
    if has_header_break(subject) {
        return Err(RpcError::new(codes::INVALID_PARAMS, "Subject must not contain CR or LF."));
    }
    if subject.is_ascii() {
        return Ok(subject.to_string());
    }
    Ok(format!("=?UTF-8?B?{}?=", STANDARD.encode(subject.as_bytes())))
}

/// Build an RFC 2822 plain-text message and encode it as URL-safe base64 without padding.
pub fn build_raw_message(from: Option<&str>, draft: &GmailDraft) -> Result<String, RpcError> {
    build_raw_message_with(from, draft, true)
}

fn build_raw_message_with(from: Option<&str>, draft: &GmailDraft, require_to: bool) -> Result<String, RpcError> {
    let to = validate_addresses("to", &draft.to)?;
    if require_to && to.is_empty() {
        return Err(RpcError::new(codes::INVALID_PARAMS, "At least one valid recipient in `to` is required."));
    }
    let cc = validate_addresses("cc", &draft.cc)?;
    let subject = encode_subject_header(draft.subject.trim())?;

    let mut msg = String::new();
    if let Some(sender) = from.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_valid_email(sender) {
            return Err(RpcError::new(codes::INVALID_PARAMS, "Invalid sender email address."));
        }
        msg.push_str(&format!("From: {sender}\r\n"));
    }
    if !to.is_empty() {
        msg.push_str(&format!("To: {}\r\n", to.join(", ")));
    }
    if !cc.is_empty() {
        msg.push_str(&format!("Cc: {}\r\n", cc.join(", ")));
    }
    msg.push_str(&format!("Subject: {subject}\r\n"));
    msg.push_str("MIME-Version: 1.0\r\n");
    msg.push_str("Content-Type: text/plain; charset=UTF-8\r\n");
    msg.push_str("Content-Transfer-Encoding: 8bit\r\n");
    msg.push_str("\r\n");
    let normalized_body = draft.body.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
    msg.push_str(&normalized_body);

    Ok(URL_SAFE_NO_PAD.encode(msg.as_bytes()))
}

fn extract_participant_emails(meeting: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(list) = meeting.get("participants").and_then(Value::as_array) else {
        return out;
    };
    for item in list {
        let candidate = match item {
            Value::String(s) => Some(s.as_str()),
            Value::Object(obj) => obj.get("email").and_then(Value::as_str),
            _ => None,
        };
        if let Some(raw) = candidate {
            let inner = match (raw.find('<'), raw.find('>')) {
                (Some(a), Some(b)) if b > a + 1 => &raw[a + 1..b],
                _ => raw,
            };
            let addr = inner.trim().to_lowercase();
            if is_valid_email(&addr) && !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

fn string_list(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

pub fn draft_for_meeting(meeting: &Value) -> GmailDraft {
    let title = meeting
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled meeting");
    let subject = format!("Meeting notes: {title}");
    let to = extract_participant_emails(meeting);

    let mut sections: Vec<String> = Vec::new();
    if let Some(summary) = meeting.get("summary").filter(|v| v.is_object()) {
        if let Some(text) = summary.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            sections.push(text.to_string());
        }
        let key_points = string_list(&summary["keyPoints"]);
        if !key_points.is_empty() {
            let mut s = String::from("Key points:\n");
            for pt in key_points {
                s.push_str(&format!("- {pt}\n"));
            }
            sections.push(s.trim_end().to_string());
        }
        let action_items = string_list(&summary["actionItems"]);
        if !action_items.is_empty() {
            let mut s = String::from("Action items:\n");
            for item in action_items {
                s.push_str(&format!("- {item}\n"));
            }
            sections.push(s.trim_end().to_string());
        }
        let decisions = string_list(&summary["decisions"]);
        if !decisions.is_empty() {
            let mut s = String::from("Decisions:\n");
            for dec in decisions {
                s.push_str(&format!("- {dec}\n"));
            }
            sections.push(s.trim_end().to_string());
        }
    } else if let Some(notes_text) = meeting
        .get("notes")
        .and_then(|n| n.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(notes_text.to_string());
    }

    GmailDraft { to, cc: Vec::new(), subject, body: sections.join("\n\n") }
}

fn parse_string_array_param(v: &Value, name: &str) -> Result<Vec<String>, RpcError> {
    let Some(arr) = v.as_array() else {
        return Err(RpcError::new(codes::INVALID_PARAMS, format!("{name} must be an array of email strings")));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(RpcError::new(codes::INVALID_PARAMS, format!("{name} entries must be strings")));
        };
        out.push(s.to_string());
    }
    Ok(out)
}

fn resolve_draft(params: &Value, fallback: Option<GmailDraft>, require_explicit: bool) -> Result<GmailDraft, RpcError> {
    if let Some(d) = params.get("draft").filter(|v| v.is_object()) {
        let draft: GmailDraft = serde_json::from_value(d.clone())
            .map_err(|e| RpcError::new(codes::INVALID_PARAMS, format!("Invalid draft: {e}")))?;
        if require_explicit && (draft.to.is_empty() || draft.subject.trim().is_empty() || draft.body.trim().is_empty()) {
            return Err(RpcError::new(codes::INVALID_PARAMS, "draft must include non-empty to, subject, and body."));
        }
        return Ok(draft);
    }

    let mut draft = fallback.unwrap_or_default();
    let has_to = params.get("to").is_some_and(|v| !v.is_null());
    let has_subject = params.get("subject").is_some_and(|v| !v.is_null());
    let has_body = params.get("body").is_some_and(|v| !v.is_null());

    if require_explicit && (!has_to || !has_subject || !has_body) {
        return Err(RpcError::new(codes::INVALID_PARAMS, "to, subject, and body (or draft) are required."));
    }

    if let Some(v) = params.get("to").filter(|v| !v.is_null()) {
        draft.to = parse_string_array_param(v, "to")?;
    }
    if let Some(v) = params.get("cc").filter(|v| !v.is_null()) {
        draft.cc = parse_string_array_param(v, "cc")?;
    }
    if let Some(v) = params.get("subject").filter(|v| !v.is_null()) {
        draft.subject = v
            .as_str()
            .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "subject must be a string"))?
            .to_string();
    }
    if let Some(v) = params.get("body").filter(|v| !v.is_null()) {
        draft.body = v
            .as_str()
            .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "body must be a string"))?
            .to_string();
    }
    if require_explicit && (draft.to.is_empty() || draft.subject.trim().is_empty() || draft.body.trim().is_empty()) {
        return Err(RpcError::new(codes::INVALID_PARAMS, "to, subject, and body must be non-empty."));
    }
    Ok(draft)
}

impl Core {
    async fn load_meeting_for_gmail(&self, id: &str) -> Result<Value, RpcError> {
        let (dir, mid) = (self.ctx.user_dir.clone(), id.to_string());
        let m = blocking(move || db::get(&db::open(&dir)?, "meetings", &mid)).await?;
        if m.is_null() {
            return Err(RpcError::failed(format!("Meeting not found: {id}")));
        }
        Ok(m)
    }

    pub(crate) async fn gmail_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        let meeting_id = params
            .get("meetingId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "meetingId is required"))?
            .to_string();
        let meeting = self.load_meeting_for_gmail(&meeting_id).await?;

        match method {
            "gmail.draft" => Ok(serde_json::to_value(draft_for_meeting(&meeting)).unwrap_or_default()),
            "gmail.createDraft" => {
                let draft = resolve_draft(&params, Some(draft_for_meeting(&meeting)), false)?;
                let from = self.google_connected_email().await;
                let raw = build_raw_message_with(from.as_deref(), &draft, false)?;
                let url = format!("{}/users/me/drafts", self.google_gmail_api_base().trim_end_matches('/'));
                let n = draft.to.len() + draft.cc.len();
                let sent_desc = format!("Email draft (subject, body, {n} recipient{})", if n == 1 { "" } else { "s" });
                let resp = self
                    .google_request(
                        GoogleScope::Gmail,
                        HttpMethod::POST,
                        &url,
                        Some(&json!({ "message": { "raw": raw } })),
                        &format!("Created Gmail draft \"{}\"", draft.subject),
                        &sent_desc,
                    )
                    .await?;
                if !(200..300).contains(&resp.status) {
                    return Err(RpcError::failed(format!("Gmail createDraft failed (HTTP {}).", resp.status)));
                }
                let body_json: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
                let id = body_json
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let thread_id = body_json
                    .get("message")
                    .and_then(|m| m.get("threadId"))
                    .or_else(|| body_json.get("threadId"))
                    .and_then(Value::as_str)
                    .map(String::from);
                let web_url = (!id.is_empty()).then(|| format!("https://mail.google.com/mail/u/0/#drafts/{id}"));
                let record = GmailMessageRecord {
                    id,
                    thread_id,
                    kind: "draft".into(),
                    to: validate_addresses("to", &draft.to)?,
                    cc: validate_addresses("cc", &draft.cc)?,
                    subject: draft.subject,
                    created_at: now_ms() as i64,
                    web_url,
                };
                let rec_val = serde_json::to_value(&record).unwrap_or_default();
                let (dir, mid, rec_clone) = (self.ctx.user_dir.clone(), meeting_id.clone(), rec_val.clone());
                let _ = blocking(move || db::append_gmail_message(&mut db::open(&dir)?, &mid, rec_clone)).await?;
                self.emit("meeting.changed", json!({ "id": meeting_id, "change": "updated" }));
                Ok(json!({ "record": rec_val }))
            }
            "gmail.send" => {
                let draft = resolve_draft(&params, None, true)?;
                let from = self.google_connected_email().await;
                let raw = build_raw_message_with(from.as_deref(), &draft, false)?;
                let url = format!("{}/users/me/messages/send", self.google_gmail_api_base().trim_end_matches('/'));
                let n = draft.to.len() + draft.cc.len();
                let sent_desc = format!("Email (subject, body, {n} recipient{})", if n == 1 { "" } else { "s" });
                let resp = self
                    .google_request(
                        GoogleScope::Gmail,
                        HttpMethod::POST,
                        &url,
                        Some(&json!({ "raw": raw })),
                        &format!("Sent email \"{}\" via Gmail", draft.subject),
                        &sent_desc,
                    )
                    .await?;
                if !(200..300).contains(&resp.status) {
                    return Err(RpcError::failed(format!("Gmail send failed (HTTP {}).", resp.status)));
                }
                let body_json: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
                let id = body_json
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let thread_id = body_json.get("threadId").and_then(Value::as_str).map(String::from);
                let web_url = (!id.is_empty()).then(|| format!("https://mail.google.com/mail/u/0/#sent/{id}"));
                let record = GmailMessageRecord {
                    id,
                    thread_id,
                    kind: "sent".into(),
                    to: validate_addresses("to", &draft.to)?,
                    cc: validate_addresses("cc", &draft.cc)?,
                    subject: draft.subject,
                    created_at: now_ms() as i64,
                    web_url,
                };
                let rec_val = serde_json::to_value(&record).unwrap_or_default();
                let (dir, mid, rec_clone) = (self.ctx.user_dir.clone(), meeting_id.clone(), rec_val.clone());
                let _ = blocking(move || db::append_gmail_message(&mut db::open(&dir)?, &mid, rec_clone)).await?;
                self.emit("meeting.changed", json!({ "id": meeting_id, "change": "updated" }));
                Ok(json!({ "record": rec_val }))
            }
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{all_hosts, CoreConfig};
    use crate::google::{GoogleAuthRecord, TestGoogleEndpoints, GOOGLE_AUTH_KEY};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    fn test_core(root: &std::path::Path) -> Arc<Core> {
        Core::open(CoreConfig {
            data_dir: root.join("data"),
            models_dir: None,
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.join("mirror")),
            calendar_allowed_hosts: all_hosts(),
        })
        .unwrap()
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let s = String::from_utf8_lossy(&buf);
            if let Some(idx) = s.find("\r\n\r\n") {
                let len: usize = s[..idx]
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                    .unwrap_or(0);
                if buf.len() >= idx + 4 + len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn rfc2822_builder_encodes_utf8_and_rejects_header_injection() {
        let draft = GmailDraft {
            to: vec!["Alice@Example.com".into()],
            cc: vec!["bob@example.com".into()],
            subject: "Résumé — Q4".into(),
            body: "Line 1\nLine 2".into(),
        };
        let raw = build_raw_message(Some("me@example.com"), &draft).unwrap();
        let decoded = String::from_utf8(URL_SAFE_NO_PAD.decode(&raw).unwrap()).unwrap();
        assert!(decoded.contains("From: me@example.com\r\n"));
        assert!(decoded.contains("To: alice@example.com\r\n"));
        assert!(decoded.contains("Cc: bob@example.com\r\n"));
        assert!(decoded.contains("Subject: =?UTF-8?B?"));
        assert!(decoded.contains("Content-Type: text/plain; charset=UTF-8\r\n"));
        assert!(decoded.ends_with("\r\n\r\nLine 1\r\nLine 2"));

        for bad_draft in [
            GmailDraft { to: vec!["a@b.com\r\nBcc: evil@x.com".into()], cc: vec![], subject: "Hi".into(), body: "Ok".into() },
            GmailDraft { to: vec!["a@b.com".into()], cc: vec!["c@d.com\nX-Evil: 1".into()], subject: "Hi".into(), body: "Ok".into() },
            GmailDraft { to: vec!["a@b.com".into()], cc: vec![], subject: "Hi\r\nBcc: evil@x.com".into(), body: "Ok".into() },
            GmailDraft { to: vec![], cc: vec![], subject: "Hi".into(), body: "Ok".into() },
        ] {
            assert!(build_raw_message(None, &bad_draft).is_err());
        }
        assert!(build_raw_message(Some("me@x.com\r\nBcc: evil@x.com"), &draft).is_err());
    }

    #[tokio::test]
    async fn draft_create_and_send_record_audit_trail_and_protect_field() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let server = std::thread::spawn(move || {
            let mut reqs = Vec::new();
            let (mut s, _) = listener.accept().unwrap();
            reqs.push(read_http_request(&mut s));
            let body = r#"{"id":"draft-1","message":{"id":"msg-1","threadId":"thr-1"}}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();

            let (mut s, _) = listener.accept().unwrap();
            reqs.push(read_http_request(&mut s));
            let body = r#"{"id":"sent-1","threadId":"thr-2"}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
            reqs
        });

        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());
        core.set_google_test_endpoints(TestGoogleEndpoints {
            auth_url: format!("{base}/auth"),
            token_url: format!("{base}/token"),
            revoke_url: format!("{base}/revoke"),
            userinfo_url: format!("{base}/userinfo"),
            calendar_api_base: format!("{base}/calendar/v3"),
            gmail_api_base: format!("{base}/gmail/v1"),
            timeout: Duration::from_secs(10),
        });

        let auth = GoogleAuthRecord {
            client_id: "cid".into(),
            access_token: Some("tok-gmail".into()),
            expires_at_ms: Some(now_ms() as i64 + 3_600_000),
            email: Some("me@example.com".into()),
            scopes: vec![GoogleScope::Gmail],
            connected_at: Some(now_ms() as i64),
            ..Default::default()
        };
        crate::settings::set(core.data_dir(), &core.engine.config.secret_key, GOOGLE_AUTH_KEY, serde_json::to_value(auth).unwrap()).unwrap();

        db::put(
            &mut db::open(core.data_dir()).unwrap(),
            "meetings",
            &json!({
                "id": "m1",
                "title": "Design Review",
                "createdAt": 1,
                "participants": ["Alice <alice@example.com>", { "name": "Bob", "email": "bob@example.com" }],
                "summary": {
                    "text": "Agreed on API shape.",
                    "keyPoints": ["Use PKCE"],
                    "actionItems": ["Ship core"],
                    "decisions": ["No new crates"]
                }
            }),
        )
        .unwrap();

        let (draft_val, _) = core.call("gmail.draft", json!({ "meetingId": "m1" }), None).await.unwrap();
        assert_eq!(draft_val["to"], json!(["alice@example.com", "bob@example.com"]));
        assert_eq!(draft_val["subject"], "Meeting notes: Design Review");
        assert!(draft_val["body"].as_str().unwrap().contains("Agreed on API shape."));
        assert!(draft_val["body"].as_str().unwrap().contains("- Use PKCE"));
        assert!(draft_val["body"].as_str().unwrap().contains("- Ship core"));
        assert!(draft_val["body"].as_str().unwrap().contains("- No new crates"));

        let (created, _) = core.call("gmail.createDraft", json!({ "meetingId": "m1" }), None).await.unwrap();
        assert_eq!(created["record"]["id"], "draft-1");
        assert_eq!(created["record"]["kind"], "draft");
        assert_eq!(created["record"]["threadId"], "thr-1");

        let (sent, _) = core
            .call(
                "gmail.send",
                json!({
                    "meetingId": "m1",
                    "to": ["alice@example.com"],
                    "subject": "Follow-up",
                    "body": "Thanks everyone!"
                }),
                None,
            )
            .await
            .unwrap();
        assert_eq!(sent["record"]["id"], "sent-1");
        assert_eq!(sent["record"]["kind"], "sent");

        let reqs = server.join().unwrap();
        assert!(reqs[0].starts_with("POST /gmail/v1/users/me/drafts "));
        assert!(reqs[1].starts_with("POST /gmail/v1/users/me/messages/send "));

        let stored = db::get(&db::open(core.data_dir()).unwrap(), "meetings", "m1").unwrap();
        assert_eq!(stored["gmailMessages"].as_array().unwrap().len(), 2);
        assert_eq!(stored["gmailMessages"][0]["kind"], "draft");
        assert_eq!(stored["gmailMessages"][1]["kind"], "sent");

        // Client db.patch must not overwrite protected gmailMessages.
        let _ = core
            .call("db.patch", json!({ "store": "meetings", "key": "m1", "patch": { "gmailMessages": [], "title": "Renamed" } }), None)
            .await
            .unwrap();
        let after = db::get(&db::open(core.data_dir()).unwrap(), "meetings", "m1").unwrap();
        assert_eq!(after["title"], "Renamed");
        assert_eq!(after["gmailMessages"].as_array().unwrap().len(), 2);
    }
}
