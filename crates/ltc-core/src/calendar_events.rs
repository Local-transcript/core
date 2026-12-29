//! Company calendar, the part the core owns: the saved config (one per
//! provider, setting `calendar-config`), event drafts (from a summary action
//! item, or the whole summary), the CalDAV / Graph / EWS request bodies,
//! creating events (recorded on the meeting) and listing a time range. The
//! requests themselves go through `calendar.rs` (allow-listed hosts) and each
//! one is in the network log. Reading the listed events (ICS + RRULE with
//! time zones) stays with the client for now.
// Ported from local-transcript-ui src/integrations/calendar.ts + calendar-store.ts.
use std::sync::Arc;

use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone, Utc, Weekday};
use ltc_protocol::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::actions::{action_items_of, parse_action_item, ActionItem};
use crate::calendar::CalendarCreateRequest;
use crate::core::Core;
use crate::db;
use crate::google::{GoogleScope, HttpMethod};

pub const DEFAULT_GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CalendarConfig {
    /// caldav | graph | ews | google
    pub provider: String,
    pub server_url: String,
    pub protocol: String,
    pub port: String,
    pub username: String,
    pub password: String,
    pub token: String,
    pub calendar_url: String,
    #[serde(default)]
    pub calendar_id: String,
    pub use_ntlm: bool,
}

impl Default for CalendarConfig {
    fn default() -> Self {
        Self {
            provider: "caldav".into(),
            server_url: String::new(),
            protocol: "https".into(),
            port: String::new(),
            username: String::new(),
            password: String::new(),
            token: String::new(),
            calendar_url: String::new(),
            calendar_id: String::new(),
            use_ntlm: true,
        }
    }
}

fn is_provider(p: &str) -> bool {
    matches!(p, "caldav" | "graph" | "ews" | "google")
}

fn effective_calendar_id(c: &CalendarConfig) -> &str {
    let trimmed = c.calendar_id.trim();
    if trimmed.is_empty() { "primary" } else { trimmed }
}

/// The active provider's config from setting `calendar-config` (the
/// `{activeProvider, configs}` store, or the legacy single config), or the
/// config of `provider` when given.
pub fn config_from_setting(v: &Value, provider: Option<&str>) -> CalendarConfig {
    let v = match v {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let pick = |p: &str, c: &Value| {
        let mut cfg: CalendarConfig = serde_json::from_value(c.clone()).unwrap_or_default();
        cfg.provider = p.into();
        cfg
    };
    if v["configs"].is_object() {
        let active = provider.or(v["activeProvider"].as_str()).filter(|p| is_provider(p)).unwrap_or("caldav");
        return pick(active, &v["configs"][active]);
    }
    match v["provider"].as_str().filter(|p| is_provider(p)) {
        Some(p) if provider.is_none_or(|want| want == p) => pick(p, &v),
        _ => CalendarConfig { provider: provider.filter(|p| is_provider(p)).unwrap_or("caldav").into(), ..Default::default() },
    }
}

fn has_scheme(v: &str) -> bool {
    v.find("://").is_some_and(|i| i > 0 && v[..i].chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)) && v.as_bytes()[0].is_ascii_alphabetic())
}

/// `host[/path]` + protocol + port → URL; a value with a scheme is used as-is.
pub fn compose_url(raw: &str, protocol: &str, port: &str) -> String {
    let value = raw.trim();
    if value.is_empty() {
        return String::new();
    }
    if has_scheme(value) {
        return value.into();
    }
    let (host, rest) = value.split_at(value.find('/').unwrap_or(value.len()));
    let host = host.trim().trim_end_matches(':');
    if host.is_empty() {
        return String::new();
    }
    let p = port.trim();
    format!("{protocol}://{host}{}{rest}", if p.is_empty() { String::new() } else { format!(":{p}") })
}

pub fn effective_server_url(c: &CalendarConfig) -> String {
    let a = compose_url(&c.calendar_url, &c.protocol, &c.port);
    let url = if a.is_empty() { compose_url(&c.server_url, &c.protocol, &c.port) } else { a };
    url.trim_end_matches('/').into()
}

pub fn validate(c: &CalendarConfig) -> Option<String> {
    if c.provider == "google" {
        return None;
    }
    let port = c.port.trim();
    if !port.is_empty() && !(port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())) {
        return Some("Port must be a number (1–65535).".into());
    }
    let url = effective_server_url(c);
    if url.is_empty() {
        if c.provider == "ews" {
            return Some("Exchange.asmx host is required for EWS.".into());
        }
        if c.provider != "graph" {
            return Some("Server address is required.".into());
        }
    }
    let lower = url.to_ascii_lowercase();
    if !url.is_empty() && !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Some("Server address must be a valid host or http(s):// URL.".into());
    }
    match c.provider.as_str() {
        "caldav" if c.username.trim().is_empty() => Some("Username is required for CalDAV.".into()),
        "caldav" if c.password.is_empty() => Some("Password is required for CalDAV.".into()),
        "graph" if c.token.is_empty() => Some("Access token is required for Microsoft Graph.".into()),
        "ews" if c.server_url.trim().is_empty() => Some("Exchange.asmx URL is required for EWS.".into()),
        "ews" if c.username.trim().is_empty() || c.password.is_empty() => Some("Username and password are required for EWS.".into()),
        _ => None,
    }
}

/// A user-confirmed event. Local `YYYY-MM-DDTHH:MM` times.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct EventDraft {
    pub title: String,
    pub start_iso: String,
    pub end_iso: String,
    pub description: String,
    pub location: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<String>,
}

fn is_email(addr: &str) -> bool {
    let bad = |c: char| c.is_whitespace() || "@<>,;:\"".contains(c);
    let Some((local, domain)) = addr.split_once('@') else { return false };
    let Some((name, tld)) = domain.rsplit_once('.') else { return false };
    !local.is_empty() && !name.is_empty() && !tld.is_empty() && !local.chars().any(bad) && !name.chars().any(bad) && !tld.chars().any(bad)
}

/// "a@x.com, B <b@y.org>; c@z.io" → valid, unique, lower-cased addresses.
pub fn parse_attendees(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split([',', ';', '\n']) {
        let inner = match (raw.find('<'), raw.find('>')) {
            (Some(a), Some(b)) if b > a + 1 => &raw[a + 1..b],
            _ => raw,
        };
        let addr = inner.trim().to_lowercase();
        if is_email(&addr) && !out.contains(&addr) {
            out.push(addr);
        }
    }
    out
}

pub fn local_iso(d: NaiveDateTime) -> String {
    d.format("%Y-%m-%dT%H:%M").to_string()
}

fn local_of(ms: i64) -> NaiveDateTime {
    Local.timestamp_millis_opt(ms).single().map(|d| d.naive_local()).unwrap_or_default()
}

/// First working day (Mon–Fri) after `from`.
pub fn next_working_day(from: NaiveDate) -> NaiveDate {
    let mut d = from + Duration::days(1);
    while matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
        d += Duration::days(1);
    }
    d
}

/// "10:30" / "10.30" in a due text.
fn time_in(due: &str) -> Option<(u32, u32)> {
    let b = due.as_bytes();
    for i in 0..b.len() {
        if !(b[i] == b':' || b[i] == b'.') {
            continue;
        }
        let mut s = i;
        while s > 0 && b[s - 1].is_ascii_digit() && i - s < 2 {
            s -= 1;
        }
        let e = i + 1;
        let before_ok = s == 0 || !b[s - 1].is_ascii_alphanumeric();
        let after_ok = e + 2 == b.len() || (e + 2 < b.len() && !b[e + 2].is_ascii_alphanumeric());
        if s < i && e + 2 <= b.len() && b[e].is_ascii_digit() && b[e + 1].is_ascii_digit() && before_ok && after_ok {
            let h: u32 = due[s..i].parse().ok()?;
            let m: u32 = due[e..e + 2].parse().ok()?;
            return Some((h.min(23), m.min(59)));
        }
    }
    None
}

/// One event per action item: the task, on its due date at 09:00 (or the
/// time it names), else the next working day after the meeting at 10:00; 30 min.
pub fn action_item_event_draft(m: &Value, item: &ActionItem) -> EventDraft {
    let started = local_of(m["startedAt"].as_i64().unwrap_or(0));
    let time = item.due.as_deref().and_then(time_in);
    let (hh, mm) = time.unwrap_or((9, 0));
    let date_of_due = item.due_date.as_deref().and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
    let start = match (date_of_due, time) {
        (Some(d), _) => d.and_hms_opt(hh, mm, 0),
        (None, Some(_)) => next_working_day(started.date()).and_hms_opt(hh, mm, 0),
        (None, None) => next_working_day(started.date()).and_hms_opt(10, 0, 0),
    }
    .unwrap_or_default();
    let end = start + Duration::minutes(30);
    let title = if item.task.chars().count() > 120 { format!("{}…", item.task.chars().take(119).collect::<String>()) } else { item.task.clone() };
    let mut lines = vec![item.task.clone()];
    if item.owner.is_some() || item.due.is_some() {
        lines.push(String::new());
    }
    if let Some(o) = &item.owner {
        lines.push(format!("Owner: {o}"));
    }
    if let Some(d) = &item.due {
        lines.push(format!("Due: {d}"));
    }
    let meeting_title = m["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Untitled");
    lines.extend([String::new(), format!("From the meeting \"{meeting_title}\" ({}).", started.format("%Y-%m-%d"))]);
    if let Some(t) = m["summary"]["text"].as_str().filter(|t| !t.is_empty()) {
        lines.extend([String::new(), t.split('\n').filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")]);
    }
    EventDraft { title, start_iso: local_iso(start), end_iso: local_iso(end), description: lines.join("\n"), ..Default::default() }
}

/// The whole-summary draft: title from its first line, the first explicit date
/// in it (else the meeting day) at 09:00 for an hour, key points as the description.
pub fn summary_event_draft(m: &Value) -> EventDraft {
    let summary = m["summary"]["text"].as_str().unwrap_or("");
    let title = summary
        .lines()
        .map(|l| l.trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(120).collect())
        .or_else(|| m["title"].as_str().filter(|t| !t.is_empty()).map(String::from))
        .unwrap_or_else(|| "Follow-up meeting".into());
    let started = local_of(m["startedAt"].as_i64().unwrap_or(0));
    let day = find_date_in_text(summary, started.date()).unwrap_or(started.date());
    let start = day.and_hms_opt(9, 0, 0).unwrap_or_default();
    let points = m["summary"]["keyPoints"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|k| format!("• {k}"));
    let description = std::iter::once(title.clone()).chain(points).collect::<Vec<_>>().join("\n");
    EventDraft { title, start_iso: local_iso(start), end_iso: local_iso(start + Duration::hours(1)), description, ..Default::default() }
}

/// First explicit date: 2026-10-05, 5.10.2026, "5 October 2026", "tomorrow".
pub fn find_date_in_text(text: &str, relative_to: NaiveDate) -> Option<NaiveDate> {
    let today = relative_to;
    let lower = text.to_lowercase();
    // ISO and dotted dates (the action-item parser knows both; "/" is not in the UI's set).
    let words: Vec<&str> = lower.split(|c: char| c.is_whitespace() || ",;()".contains(c)).map(|w| w.trim_end_matches(['.', ':', '!', '?'])).filter(|w| !w.is_empty()).collect();
    for w in &words {
        let parts: Vec<&str> = w.split('-').collect();
        if parts.len() >= 3 && parts[0].len() == 4 && parts[1].len() == 2 && parts[2].len() >= 2 {
            if let (Ok(y), Ok(mo), Ok(d)) = (parts[0].parse(), parts[1].parse(), parts[2][..2].parse()) {
                return NaiveDate::from_ymd_opt(y, mo, d);
            }
        }
        let dots: Vec<&str> = w.trim_end_matches('.').split('.').collect();
        if dots.len() == 3 && dots[2].len() == 4 && dots[0].len() <= 2 && dots[1].len() <= 2 {
            if let (Ok(d), Ok(mo), Ok(y)) = (dots[0].parse(), dots[1].parse(), dots[2].parse()) {
                return NaiveDate::from_ymd_opt(y, mo, d);
            }
        }
    }
    const MONTHS: [&str; 12] = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
    for i in 0..words.len().saturating_sub(2) {
        if let (Ok(d), Some(mo), Ok(y)) = (words[i].parse::<u32>(), MONTHS.iter().position(|m| *m == words[i + 1]), words[i + 2].parse::<i32>()) {
            if words[i + 2].len() == 4 {
                return NaiveDate::from_ymd_opt(y, mo as u32 + 1, d);
            }
        }
    }
    words.contains(&"tomorrow").then(|| today + Duration::days(1))
}

fn ics_escape(t: &str) -> String {
    t.replace('\\', "\\\\").replace(';', "\\;").replace(',', "\\,").replace('\n', "\\n")
}

fn ics_fold(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= 75 {
        return line.into();
    }
    let mut parts = vec![chars[..75].iter().collect::<String>()];
    for chunk in chars[75..].chunks(74) {
        parts.push(format!(" {}", chunk.iter().collect::<String>()));
    }
    parts.join("\r\n")
}

/// The .ics for a CalDAV PUT (ORGANIZER = the account when it is an e-mail and there are invitees).
pub fn build_ics_event(d: &EventDraft, uid: &str, organizer: &str, now: chrono::DateTime<Utc>) -> String {
    let attendees = parse_attendees(&d.attendees.join(","));
    let org = organizer.trim().to_lowercase();
    let dt = |iso: &str| iso.replace(['-', ':'], "") + "00";
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".into(),
        "PRODID:-//local-transcribe//calendar//EN".into(),
        "BEGIN:VEVENT".into(),
        format!("UID:{uid}"),
        format!("DTSTAMP:{}", now.format("%Y%m%dT%H%M%SZ")),
        format!("DTSTART:{}", dt(&d.start_iso)),
        format!("DTEND:{}", dt(&d.end_iso)),
        format!("SUMMARY:{}", ics_escape(&d.title)),
        format!("DESCRIPTION:{}", ics_escape(&d.description)),
    ];
    if !d.location.is_empty() {
        lines.push(format!("LOCATION:{}", ics_escape(&d.location)));
    }
    if !attendees.is_empty() && is_email(&org) {
        lines.push(format!("ORGANIZER:mailto:{org}"));
    }
    lines.extend(attendees.iter().map(|a| format!("ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{a}")));
    lines.extend(["END:VEVENT".into(), "END:VCALENDAR".into()]);
    lines.iter().map(|l| ics_fold(l)).collect::<Vec<_>>().join("\r\n")
}

pub fn build_graph_event(d: &EventDraft, time_zone: &str) -> String {
    let mut ev = json!({
        "subject": d.title,
        "body": { "contentType": "text", "content": d.description },
        "start": { "dateTime": d.start_iso, "timeZone": time_zone },
        "end": { "dateTime": d.end_iso, "timeZone": time_zone },
    });
    if !d.location.is_empty() {
        ev["location"] = json!({ "displayName": d.location });
    }
    let attendees = parse_attendees(&d.attendees.join(","));
    if !attendees.is_empty() {
        ev["attendees"] = attendees.iter().map(|a| json!({ "emailAddress": { "address": a }, "type": "required" })).collect();
    }
    ev.to_string()
}

fn google_date_time(iso: &str) -> String {
    let trimmed = iso.trim();
    if trimmed.len() == 16 && trimmed.as_bytes().get(10) == Some(&b'T') {
        format!("{trimmed}:00")
    } else {
        trimmed.to_string()
    }
}

pub fn build_google_event(d: &EventDraft, time_zone: &str) -> Value {
    let mut ev = json!({
        "summary": d.title,
        "description": d.description,
        "start": { "dateTime": google_date_time(&d.start_iso), "timeZone": time_zone },
        "end": { "dateTime": google_date_time(&d.end_iso), "timeZone": time_zone },
    });
    if !d.location.is_empty() {
        ev["location"] = json!(d.location);
    }
    let attendees = parse_attendees(&d.attendees.join(","));
    if !attendees.is_empty() {
        ev["attendees"] = attendees.iter().map(|a| json!({ "email": a })).collect();
    }
    ev
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

const EWS_HEAD: &str = concat!(
    r#"<?xml version="1.0" encoding="utf-8"?>"#,
    r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/" "#,
    r#"xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types" "#,
    r#"xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">"#,
    r#"<soap:Header><t:RequestServerVersion Version="Exchange2013"/></soap:Header>"#
);

pub fn build_ews_create_item(d: &EventDraft) -> String {
    let attendees = parse_attendees(&d.attendees.join(","));
    let mut s = format!(
        "{EWS_HEAD}<soap:Body><m:CreateItem SendMeetingInvitations=\"{}\"><m:SavedItemFolderId><t:DistinguishedFolderId Id=\"calendar\"/></m:SavedItemFolderId><m:Items><t:CalendarItem><t:Subject>{}</t:Subject><t:Body BodyType=\"Text\">{}</t:Body><t:Start>{}:00</t:Start><t:End>{}:00</t:End>",
        if attendees.is_empty() { "SendToNone" } else { "SendToAllAndSaveCopy" },
        xml_esc(&d.title),
        xml_esc(&d.description),
        xml_esc(&d.start_iso),
        xml_esc(&d.end_iso)
    );
    if !d.location.is_empty() {
        s += &format!("<t:Location>{}</t:Location>", xml_esc(&d.location));
    }
    if !attendees.is_empty() {
        s += "<t:RequiredAttendees>";
        for a in &attendees {
            s += &format!("<t:Attendee><t:Mailbox><t:EmailAddress>{}</t:EmailAddress></t:Mailbox></t:Attendee>", xml_esc(a));
        }
        s += "</t:RequiredAttendees>";
    }
    s + "</t:CalendarItem></m:Items></m:CreateItem></soap:Body></soap:Envelope>"
}

fn request(c: &CalendarConfig, endpoint: String, method: &str, content_type: &str, body: String, headers: Vec<String>) -> CalendarCreateRequest {
    CalendarCreateRequest {
        provider: c.provider.clone(),
        endpoint,
        username: Some(c.username.clone()),
        password: Some(c.password.clone()),
        token: Some(c.token.clone()),
        content_type: content_type.into(),
        body,
        // NTLM is for on-prem Exchange only.
        use_ntlm: c.provider == "ews" && c.use_ntlm,
        method: method.into(),
        headers,
    }
}

fn graph_base(c: &CalendarConfig) -> String {
    let raw = effective_server_url(c);
    if raw.is_empty() { DEFAULT_GRAPH_BASE.into() } else { raw }
}

pub fn create_request(c: &CalendarConfig, d: &EventDraft, uid: &str, time_zone: &str) -> CalendarCreateRequest {
    match c.provider.as_str() {
        "graph" => request(c, format!("{}/me/events", graph_base(c)), "POST", "application/json", build_graph_event(d, time_zone), vec![]),
        "ews" => request(
            c,
            effective_server_url(c),
            "POST",
            "text/xml; charset=utf-8",
            build_ews_create_item(d),
            vec![r#"SOAPAction: "http://schemas.microsoft.com/exchange/services/2006/messages/CreateItem""#.into()],
        ),
        _ => request(c, format!("{}/{uid}.ics", effective_server_url(c)), "PUT", "text/calendar; charset=utf-8", build_ics_event(d, uid, &c.username, Utc::now()), vec![]),
    }
}

fn utc_of(ms: i64) -> chrono::DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

/// List the events in [start, end) (ms since the epoch).
pub fn fetch_request(c: &CalendarConfig, start: i64, end: i64) -> CalendarCreateRequest {
    let (s, e) = (utc_of(start), utc_of(end));
    match c.provider.as_str() {
        "graph" => {
            let iso = |d: chrono::DateTime<Utc>| crate::gitlab::encode(&d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
            let q = format!("startDateTime={}&endDateTime={}&$top=100&$orderby=start/dateTime", iso(s), iso(e));
            request(c, format!("{}/me/calendarview?{q}", graph_base(c)), "GET", "application/json", String::new(), vec![])
        }
        "ews" => {
            let fmt = |d: chrono::DateTime<Utc>| d.format("%Y-%m-%dT%H:%M:%S").to_string();
            let body = format!(
                "{EWS_HEAD}<soap:Body><m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI=\"item:Subject\"/><t:FieldURI FieldURI=\"calendar:Start\"/><t:FieldURI FieldURI=\"calendar:End\"/><t:FieldURI FieldURI=\"calendar:Location\"/></t:AdditionalProperties></m:ItemShape><m:CalendarView StartDate=\"{}\" EndDate=\"{}\"/><m:ParentFolderIds><t:DistinguishedFolderId Id=\"calendar\"/></m:ParentFolderIds></m:FindItem></soap:Body></soap:Envelope>",
                fmt(s),
                fmt(e)
            );
            request(c, effective_server_url(c), "POST", "text/xml; charset=utf-8", body, vec![r#"SOAPAction: "http://schemas.microsoft.com/exchange/services/2006/messages/FindItem""#.into()])
        }
        _ => {
            let ics = |d: chrono::DateTime<Utc>| d.format("%Y%m%dT%H%M%SZ").to_string();
            let body = format!(
                r#"<?xml version="1.0" encoding="utf-8"?><c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:time-range start="{}" end="{}"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#,
                ics(s),
                ics(e)
            );
            request(c, effective_server_url(c), "REPORT", "text/xml; charset=utf-8", body, vec!["Depth: 1".into()])
        }
    }
}

fn base36(mut n: u64) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(digits[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Unique per created event (a meeting can have several).
pub fn event_uid(meeting_id: &str, created_at: u64) -> String {
    format!("{meeting_id}-{}@local-transcribe", base36(created_at))
}

/// The system's IANA time zone (Graph wants one): $TZ, /etc/timezone, /etc/localtime.
pub fn system_time_zone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':').trim();
        if tz.contains('/') {
            return tz.into();
        }
    }
    if let Ok(s) = std::fs::read_to_string("/etc/timezone") {
        if !s.trim().is_empty() {
            return s.trim().into();
        }
    }
    if let Ok(p) = std::fs::read_link("/etc/localtime") {
        if let Some((_, zone)) = p.to_string_lossy().split_once("zoneinfo/") {
            return zone.into();
        }
    }
    "UTC".into()
}

fn failed(e: impl std::fmt::Display) -> RpcError {
    RpcError::failed(e.to_string())
}

impl Core {
    async fn calendar_config(&self, params: &Value) -> CalendarConfig {
        let settings = self.settings_map().await;
        let provider = params["config"]["provider"].as_str().or(params["provider"].as_str());
        let mut c = config_from_setting(&settings["calendar-config"], provider);
        if let Some(o) = params["config"].as_object() {
            let mut v = serde_json::to_value(&c).unwrap_or_default();
            for (k, val) in o {
                v[k] = val.clone();
            }
            c = serde_json::from_value(v).unwrap_or(c);
        }
        c
    }

    async fn meeting(&self, id: &str) -> Result<Value, RpcError> {
        let (dir, mid) = (self.ctx.user_dir.clone(), id.to_string());
        let m = tokio::task::spawn_blocking(move || db::get(&db::open(&dir)?, "meetings", &mid)).await.map_err(failed)?.map_err(failed)?;
        if m.is_null() {
            return Err(failed(format!("Meeting not found: {id}")));
        }
        Ok(m)
    }

    /// The entry for a request whose transport the app built (`calendar.test`,
    /// `.probe`, `.send`); one without an address goes nowhere.
    pub(crate) async fn note_calendar_request(&self, method: &str, params: &Value) -> Result<(), RpcError> {
        let request = &params["request"];
        let Some(endpoint) = request["endpoint"].as_str() else { return Ok(()) };
        let login = ["password", "token"].iter().any(|k| request[*k].as_str().is_some_and(|v| !v.is_empty()));
        let (why, sent) = match method {
            "calendar.test" => ("Tested the calendar connection", "Account sign-in"),
            "calendar.probe" if login => (crate::netlog::CALENDAR_SEARCH, "Account sign-in"),
            "calendar.probe" => (crate::netlog::CALENDAR_SEARCH, "Nothing (read only)"),
            _ => ("Sent a calendar request", "Account sign-in and the request (it may hold event details)"),
        };
        self.note_first(endpoint, why, sent).await
    }

    async fn send_calendar(&self, req: CalendarCreateRequest) -> Result<String, RpcError> {
        let allowed = self.engine.config.calendar_allowed_hosts.clone();
        tokio::task::spawn_blocking(move || crate::calendar::send(&req, &allowed)).await.map_err(failed)?.map_err(failed)
    }

    /// The draft for an action item line (`item`), or the whole summary.
    fn draft_for(m: &Value, item: Option<&str>) -> Result<EventDraft, RpcError> {
        let today = Local::now().date_naive();
        match item {
            Some(line) => {
                let found = action_items_of(m, today).into_iter().find(|a| a.text == line).unwrap_or_else(|| parse_action_item(line, today));
                Ok(action_item_event_draft(m, &found))
            }
            None if m["summary"].is_object() => Ok(summary_event_draft(m)),
            None => Err(failed("Summarize the meeting first (or give an action item)")),
        }
    }

    pub(crate) async fn calendar_events(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        let text = |k: &str| params[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        match method {
            "calendar.config" => {
                let c = self.calendar_config(&params).await;
                let mut v = serde_json::to_value(&c).unwrap_or_default();
                for k in ["password", "token"] {
                    if v[k].as_str().is_some_and(|s| !s.is_empty()) {
                        v[k] = json!("••••");
                    }
                }
                let problem = if c.provider == "google" {
                    if self.google_has_scope(GoogleScope::Calendar).await {
                        None
                    } else {
                        Some("Connect your Google account with Calendar access in Settings.".to_string())
                    }
                } else {
                    validate(&c)
                };
                v["problem"] = json!(problem);
                Ok(v)
            }
            "calendar.test" => {
                let c = self.calendar_config(&params).await;
                let cal_id = params["request"]["calendarId"]
                    .as_str()
                    .or_else(|| params["config"]["calendarId"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| effective_calendar_id(&c));
                let encoded_id = crate::gitlab::encode(cal_id);
                let url = format!("{}/calendars/{encoded_id}", self.google_calendar_api_base().trim_end_matches('/'));
                let resp = self
                    .google_request(
                        GoogleScope::Calendar,
                        HttpMethod::GET,
                        &url,
                        None,
                        "Tested the Google Calendar connection",
                        "Google Calendar metadata check",
                    )
                    .await?;
                if !(200..300).contains(&resp.status) {
                    return Err(failed(format!("Google Calendar test failed (HTTP {}).", resp.status)));
                }
                let parsed: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
                let summary = parsed
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| cal_id.to_string());
                Ok(json!({ "ok": true, "summary": summary }))
            }
            "calendar.draft" => {
                let m = self.meeting(&text("meetingId").ok_or_else(|| failed("meetingId is required"))?).await?;
                Ok(serde_json::to_value(Self::draft_for(&m, text("item").as_deref())?).unwrap_or_default())
            }
            "calendar.createEvent" => {
                let id = text("meetingId").ok_or_else(|| failed("meetingId is required"))?;
                let m = self.meeting(&id).await?;
                let item = text("item");
                let draft: EventDraft = match params.get("draft").filter(|d| d.is_object()) {
                    Some(d) => serde_json::from_value(d.clone()).map_err(|e| failed(format!("Invalid draft: {e}")))?,
                    None => Self::draft_for(&m, item.as_deref())?,
                };
                let mut c = self.calendar_config(&params).await;
                if let Some(p) = validate(&c) {
                    return Err(failed(p));
                }
                // "Add follow-ups to" another calendar of the same CalDAV account.
                if let Some(target) = text("calendarUrl").filter(|_| c.provider == "caldav") {
                    c.calendar_url = target;
                }
                let created_at = {
                    let now = crate::recording::now_ms();
                    let mut last = crate::util::lock(&self.last_event_at);
                    *last = now.max(*last + 1);
                    *last
                };
                let uid = event_uid(&id, created_at);
                let tz = text("timeZone").unwrap_or_else(system_time_zone);
                let attendees = parse_attendees(&draft.attendees.join(","));
                let n = attendees.len();
                let sent = format!("Event title, time, description{}", if n > 0 { format!(", {n} invitee e-mail{}", if n == 1 { "" } else { "s" }) } else { String::new() });
                let mut record = json!({ "uid": uid, "provider": c.provider, "title": draft.title, "startIso": draft.start_iso, "createdAt": created_at });
                if c.provider == "google" {
                    let cal_id = crate::gitlab::encode(effective_calendar_id(&c));
                    let send_updates = if attendees.is_empty() { "none" } else { "all" };
                    let url = format!("{}/calendars/{cal_id}/events?sendUpdates={send_updates}", self.google_calendar_api_base().trim_end_matches('/'));
                    let payload = build_google_event(&draft, &tz);
                    let resp = self
                        .google_request(
                            GoogleScope::Calendar,
                            HttpMethod::POST,
                            &url,
                            Some(&payload),
                            &format!("Added \"{}\" to Google Calendar", draft.title),
                            &sent,
                        )
                        .await?;
                    if !(200..300).contains(&resp.status) {
                        return Err(failed(format!("Google Calendar createEvent failed (HTTP {}).", resp.status)));
                    }
                    if let Ok(body_json) = serde_json::from_str::<Value>(&resp.body) {
                        if let Some(eid) = body_json.get("id").and_then(Value::as_str) {
                            record["eventId"] = json!(eid);
                        }
                        if let Some(link) = body_json.get("htmlLink").and_then(Value::as_str) {
                            record["webUrl"] = json!(link);
                        }
                    }
                } else {
                    let request = create_request(&c, &draft, &uid, &tz);
                    self.note_first(&request.endpoint, &format!("Added \"{}\" to the calendar", draft.title), &sent).await?;
                    self.send_calendar(request).await?;
                }
                if let Some(i) = &item {
                    record["item"] = json!(i);
                }
                if n > 0 {
                    record["attendees"] = json!(attendees);
                }
                let (dir, mid, rec, provider) = (self.ctx.user_dir.clone(), id.clone(), record.clone(), c.provider.clone());
                let _ = tokio::task::spawn_blocking(move || -> Result<(), String> {
                    let mut conn = db::open(&dir)?;
                    let cur = db::get(&conn, "meetings", &mid)?;
                    if cur.is_null() {
                        return Ok(()); // deleted meanwhile
                    }
                    let mut list = cur["calendarEvents"].as_array().cloned().unwrap_or_default();
                    list.push(rec);
                    let mut patch = Map::new();
                    patch.insert("calendarEvent".into(), json!({ "provider": provider, "createdAt": created_at }));
                    patch.insert("calendarEvents".into(), Value::Array(list));
                    db::patch(&mut conn, "meetings", &mid, patch).map(|_| ())
                })
                .await;
                self.emit("meeting.changed", json!({ "id": id, "change": "updated" }));
                Ok(json!({ "provider": c.provider, "record": record }))
            }
            "calendar.list" => {
                let c = self.calendar_config(&params).await;
                if let Some(p) = validate(&c) {
                    return Err(failed(p));
                }
                let (start, end) = (params["start"].as_i64().ok_or_else(|| failed("start (ms) is required"))?, params["end"].as_i64().ok_or_else(|| failed("end (ms) is required"))?);
                if c.provider == "google" {
                    let cal_id = crate::gitlab::encode(effective_calendar_id(&c));
                    let iso = |ms: i64| crate::gitlab::encode(&utc_of(ms).format("%Y-%m-%dT%H:%M:%SZ").to_string());
                    let url = format!(
                        "{}/calendars/{cal_id}/events?singleEvents=true&orderBy=startTime&timeMin={}&timeMax={}&maxResults=250",
                        self.google_calendar_api_base().trim_end_matches('/'),
                        iso(start),
                        iso(end)
                    );
                    let resp = self
                        .google_request(
                            GoogleScope::Calendar,
                            HttpMethod::GET,
                            &url,
                            None,
                            "Listed Google Calendar events",
                            "Account + date range",
                        )
                        .await?;
                    if !(200..300).contains(&resp.status) {
                        return Err(failed(format!("Google Calendar list failed (HTTP {}).", resp.status)));
                    }
                    return Ok(json!({ "provider": "google", "raw": resp.body }));
                }
                let request = fetch_request(&c, start, end);
                self.note_first(&request.endpoint, "Listed calendar events", "Account + date range").await?;
                let raw = self.send_calendar(request).await?;
                Ok(json!({ "provider": c.provider, "raw": raw }))
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> EventDraft {
        EventDraft {
            title: "Plan, Q4; budget".into(),
            start_iso: "2026-10-05T09:00".into(),
            end_iso: "2026-10-05T09:30".into(),
            description: "Line one\nLine two".into(),
            location: String::new(),
            attendees: vec!["Anna <ANNA@x.com>".into(), "not-an-address".into(), "anna@x.com".into()],
        }
    }

    #[test]
    fn config_store_shapes() {
        let store = json!({ "activeProvider": "graph", "configs": { "graph": { "token": "t" }, "caldav": { "serverUrl": "cal.example" } } });
        assert_eq!(config_from_setting(&store, None).provider, "graph");
        assert_eq!(config_from_setting(&store, Some("caldav")).server_url, "cal.example");
        let legacy = json!({ "provider": "ews", "serverUrl": "mail.example/EWS/Exchange.asmx" });
        assert_eq!(config_from_setting(&Value::String(legacy.to_string()), None).provider, "ews");
        assert_eq!(compose_url("cal.example:/dav/", "https", "8443"), "https://cal.example:8443/dav/");
        assert_eq!(compose_url("http://x/y", "https", "1"), "http://x/y");
        let c = CalendarConfig { server_url: "cal.example".into(), username: "me".into(), ..Default::default() };
        assert_eq!(validate(&c).as_deref(), Some("Password is required for CalDAV."));
    }

    #[test]
    fn bodies_match_the_ui() {
        let d = draft();
        assert_eq!(parse_attendees(&d.attendees.join(",")), ["anna@x.com"]);
        let now = Utc.with_ymd_and_hms(2026, 10, 1, 8, 0, 0).unwrap();
        let ics = build_ics_event(&d, "m1-abc@local-transcribe", "Me@x.com", now);
        assert!(ics.contains("DTSTART:20261005T090000\r\nDTEND:20261005T093000\r\nSUMMARY:Plan\\, Q4\\; budget\r\nDESCRIPTION:Line one\\nLine two"));
        assert!(ics.lines().all(|l| l.trim_end_matches('\r').chars().count() <= 75));
        assert!(ics.replace("\r\n ", "").contains("ORGANIZER:mailto:me@x.com\r\nATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:anna@x.com"));
        assert!(ics.contains("DTSTAMP:20261001T080000Z"));
        let g: Value = serde_json::from_str(&build_graph_event(&d, "Europe/Warsaw")).unwrap();
        assert_eq!(g["start"], json!({ "dateTime": "2026-10-05T09:00", "timeZone": "Europe/Warsaw" }));
        assert_eq!(g["attendees"][0]["emailAddress"]["address"], "anna@x.com");
        let ews = build_ews_create_item(&d);
        assert!(ews.contains(r#"SendMeetingInvitations="SendToAllAndSaveCopy""#) && ews.contains("<t:Start>2026-10-05T09:00:00</t:Start>"));
        assert_eq!(event_uid("m1", 1_790_000_000_000), "m1-mul7u8f4@local-transcribe".replace("mul7u8f4", &base36(1_790_000_000_000)));
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
        let c = CalendarConfig { server_url: "cal.example/dav/".into(), ..Default::default() };
        let r = create_request(&c, &d, "u1", "UTC");
        assert_eq!((r.endpoint.as_str(), r.method.as_str(), r.use_ntlm), ("https://cal.example/dav/u1.ics", "PUT", false));
        let f = fetch_request(&CalendarConfig { provider: "graph".into(), ..Default::default() }, 0, 86_400_000);
        assert!(f.endpoint.starts_with("https://graph.microsoft.com/v1.0/me/calendarview?startDateTime=1970-01-01T00%3A00%3A00.000Z&endDateTime=1970-01-02T00%3A00%3A00.000Z"));
    }

    #[test]
    fn action_item_drafts() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        // Thursday 2026-10-01 10:00 local.
        let started = Local.with_ymd_and_hms(2026, 10, 1, 10, 0, 0).unwrap().timestamp_millis();
        let m = json!({ "title": "Sync", "startedAt": started, "summary": { "text": "We met." } });
        let dated = action_item_event_draft(&m, &parse_action_item("Anna: send it (2026-10-08 14:30)", today));
        assert_eq!((dated.start_iso.as_str(), dated.end_iso.as_str()), ("2026-10-08T14:30", "2026-10-08T15:00"));
        assert!(dated.description.contains("Owner: Anna\nDue: 2026-10-08 14:30\n\nFrom the meeting \"Sync\" (2026-10-01).\n\nWe met."));
        let undated = action_item_event_draft(&m, &parse_action_item("Book a room", today));
        assert_eq!(undated.start_iso, "2026-10-02T10:00");
        assert_eq!(next_working_day(NaiveDate::from_ymd_opt(2026, 10, 2).unwrap()), NaiveDate::from_ymd_opt(2026, 10, 5).unwrap());
        assert_eq!(find_date_in_text("Next: 12 November 2026.", today), NaiveDate::from_ymd_opt(2026, 11, 12));
        assert_eq!(find_date_in_text("see you tomorrow", today), NaiveDate::from_ymd_opt(2026, 10, 2));
    }

    #[tokio::test]
    async fn creates_an_action_item_event_on_a_caldav_server() {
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
            write!(s, "HTTP/1.1 201 Created\r\ncontent-length: 0\r\n\r\n").unwrap();
            String::from_utf8_lossy(&got).to_string()
        });
        let root = tempfile::tempdir().unwrap();
        let core = Core::open(crate::core::CoreConfig {
            data_dir: root.path().into(),
            models_dir: None,
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.path().join("folders")),
            calendar_allowed_hosts: crate::core::all_hosts(),
        })
        .unwrap();
        let started = Local.with_ymd_and_hms(2026, 10, 1, 10, 0, 0).unwrap().timestamp_millis();
        db::put(
            &mut db::open(root.path()).unwrap(),
            "meetings",
            &json!({ "id": "m", "title": "Sync", "createdAt": 1, "startedAt": started, "summary": { "text": "Met.", "keyPoints": [], "actionItems": ["Anna: send it (2026-10-08)"] } }),
        )
        .unwrap();
        let config = json!({ "provider": "caldav", "serverUrl": format!("http://127.0.0.1:{port}/dav/me/"), "username": "me@x.com", "password": "pw" });
        let r = core.calendar_events("calendar.createEvent", json!({ "meetingId": "m", "item": "Anna: send it (2026-10-08)", "config": config })).await.unwrap();
        assert_eq!(r["record"]["startIso"], "2026-10-08T09:00");
        let request = server.join().unwrap();
        assert!(request.starts_with("PUT /dav/me/m-"), "{request}");
        assert!(request.contains("SUMMARY:send it") && request.contains("DTSTART:20261008T090000"));
        assert!(request.to_lowercase().contains("authorization: basic"));
        let stored = db::get(&db::open(root.path()).unwrap(), "meetings", "m").unwrap();
        assert_eq!(stored["calendarEvents"][0]["item"], "Anna: send it (2026-10-08)");
        assert_eq!(stored["calendarEvent"]["provider"], "caldav");
        let log = &crate::settings::load(root.path(), &core.engine.config.secret_key)["network-log"];
        assert!(log.as_str().unwrap().contains("Added \\\"send it\\\" to the calendar"), "{log}");
    }

    #[tokio::test]
    async fn google_calendar_test_create_and_list_round_trip() {
        use std::io::{Read, Write};
        use crate::google::{GoogleAuthRecord, TestGoogleEndpoints, GOOGLE_AUTH_KEY};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let server = std::thread::spawn(move || {
            let mut reqs = Vec::new();
            let read_req = |s: &mut std::net::TcpStream| {
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut buf = vec![0u8; 65536];
                let mut got = Vec::new();
                loop {
                    let n = s.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got);
                    if let Some(h) = text.find("\r\n\r\n") {
                        let len: usize = text[..h]
                            .lines()
                            .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                            .unwrap_or(0);
                        if got.len() >= h + 4 + len {
                            break;
                        }
                    }
                }
                String::from_utf8_lossy(&got).to_string()
            };

            let (mut s, _) = listener.accept().unwrap();
            reqs.push(read_req(&mut s));
            let body = r#"{"id":"primary","summary":"Team Calendar"}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();

            let (mut s, _) = listener.accept().unwrap();
            reqs.push(read_req(&mut s));
            let body = r#"{"id":"evt-99","htmlLink":"https://calendar.google.com/event?eid=99"}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();

            let (mut s, _) = listener.accept().unwrap();
            reqs.push(read_req(&mut s));
            let body = r#"{"items":[{"id":"evt-99","summary":"Follow-up"}]}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();

            reqs
        });

        let root = tempfile::tempdir().unwrap();
        let core = Core::open(crate::core::CoreConfig {
            data_dir: root.path().into(),
            models_dir: None,
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.path().join("folders")),
            calendar_allowed_hosts: crate::core::all_hosts(),
        })
        .unwrap();
        core.set_google_test_endpoints(TestGoogleEndpoints {
            auth_url: format!("{base}/auth"),
            token_url: format!("{base}/token"),
            revoke_url: format!("{base}/revoke"),
            userinfo_url: format!("{base}/userinfo"),
            calendar_api_base: format!("{base}/calendar/v3"),
            gmail_api_base: format!("{base}/gmail/v1"),
            timeout: std::time::Duration::from_secs(10),
        });

        let (cfg_before, _) = core.call("calendar.config", json!({ "provider": "google" }), None).await.unwrap();
        assert!(cfg_before["problem"].as_str().is_some());

        let auth = GoogleAuthRecord {
            client_id: "cid".into(),
            access_token: Some("tok-cal".into()),
            expires_at_ms: Some(crate::recording::now_ms() as i64 + 3_600_000),
            email: Some("me@example.com".into()),
            scopes: vec![GoogleScope::Calendar],
            connected_at: Some(crate::recording::now_ms() as i64),
            ..Default::default()
        };
        crate::settings::set(root.path(), &core.engine.config.secret_key, GOOGLE_AUTH_KEY, serde_json::to_value(auth).unwrap()).unwrap();

        let (cfg_after, _) = core.call("calendar.config", json!({ "provider": "google" }), None).await.unwrap();
        assert!(cfg_after["problem"].is_null());

        let (tested, _) = core.call("calendar.test", json!({ "request": { "provider": "google" } }), None).await.unwrap();
        assert_eq!(tested, json!({ "ok": true, "summary": "Team Calendar" }));

        let started = Local.with_ymd_and_hms(2026, 10, 1, 10, 0, 0).unwrap().timestamp_millis();
        db::put(
            &mut db::open(root.path()).unwrap(),
            "meetings",
            &json!({ "id": "mg", "title": "Sync", "createdAt": 1, "startedAt": started, "summary": { "text": "Met.", "keyPoints": [], "actionItems": [] } }),
        )
        .unwrap();

        let (created, _) = core
            .call(
                "calendar.createEvent",
                json!({
                    "meetingId": "mg",
                    "draft": {
                        "title": "Follow-up",
                        "startIso": "2026-10-08T14:00",
                        "endIso": "2026-10-08T14:30",
                        "description": "Notes",
                        "location": "Room 1",
                        "attendees": ["anna@example.com"]
                    },
                    "timeZone": "Europe/Warsaw",
                    "config": { "provider": "google" }
                }),
                None,
            )
            .await
            .unwrap();
        assert_eq!(created["provider"], "google");
        assert_eq!(created["record"]["eventId"], "evt-99");

        let (listed, _) = core
            .call("calendar.list", json!({ "start": 0, "end": 86_400_000, "config": { "provider": "google" } }), None)
            .await
            .unwrap();
        assert_eq!(listed["provider"], "google");
        assert!(listed["raw"].as_str().unwrap().contains("evt-99"));

        let reqs = server.join().unwrap();
        assert!(reqs[0].starts_with("GET /calendar/v3/calendars/primary "));
        assert!(reqs[1].starts_with("POST /calendar/v3/calendars/primary/events?sendUpdates=all "));
        assert!(reqs[1].contains("\"summary\":\"Follow-up\"") && reqs[1].contains("\"email\":\"anna@example.com\""));
        assert!(reqs[2].starts_with("GET /calendar/v3/calendars/primary/events?singleEvents=true&orderBy=startTime&timeMin=1970-01-01T00%3A00%3A00Z&timeMax=1970-01-02T00%3A00%3A00Z&maxResults=250 "));

        let stored = db::get(&db::open(root.path()).unwrap(), "meetings", "mg").unwrap();
        assert_eq!(stored["calendarEvent"]["provider"], "google");
        assert_eq!(stored["calendarEvents"][0]["eventId"], "evt-99");
    }
}
