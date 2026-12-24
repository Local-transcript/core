//! GitLab team sharing: transcripts, summaries and agendas as a wiki page, an
//! issue or a repository file; action items as issues; the project, group and
//! people pickers. The personal access token stays in the core's settings
//! (`gitlab-config`) and goes only to the configured instance. Every request
//! batch is recorded in the network log.
// Ported from local-transcript-ui src/integrations/gitlab.ts.
use std::sync::Arc;

use base64::Engine as _;
use ltc_protocol::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::actions::{action_items_of, ActionItem};
use crate::core::Core;
use crate::db;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GitlabConfig {
    pub url: String,
    pub project: String,
    pub token: String,
    /// wiki | issue | file
    pub target: String,
    pub branch: String,
    pub labels: Option<String>,
    pub assign_by_name: Option<bool>,
    pub link_back: Option<bool>,
    pub wiki_summaries: Option<bool>,
    pub members_only: Option<bool>,
}

impl Default for GitlabConfig {
    fn default() -> Self {
        Self {
            url: "https://gitlab.com".into(),
            project: String::new(),
            token: String::new(),
            target: "wiki".into(),
            branch: "main".into(),
            labels: None,
            assign_by_name: None,
            link_back: None,
            wiki_summaries: None,
            members_only: None,
        }
    }
}

const DEFAULT_LABELS: &str = "local-transcribe, action-item";

impl GitlabConfig {
    /// The stored setting (an object, or JSON text), defaults field by field.
    pub fn from_setting(v: &Value) -> Self {
        let v = match v {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        };
        let mut c: Self = serde_json::from_value(v).unwrap_or_default();
        c.url = if c.url.trim().is_empty() { "https://gitlab.com".into() } else { c.url.trim().into() };
        c.project = c.project.trim().into();
        if !matches!(c.target.as_str(), "wiki" | "issue" | "file") {
            c.target = "wiki".into();
        }
        if c.branch.trim().is_empty() {
            c.branch = "main".into();
        }
        c
    }

    pub fn problem(&self) -> Option<String> {
        let missing: Vec<&str> = [("url", &self.url), ("project", &self.project), ("token", &self.token)]
            .into_iter()
            .filter(|(_, v)| v.trim().is_empty())
            .map(|(k, _)| k)
            .collect();
        (!missing.is_empty()).then(|| format!("GitLab settings incomplete: {}", missing.join(", ")))
    }

    fn project_path(&self) -> String {
        self.project.trim().trim_matches('/').to_string()
    }
}

/// encodeURIComponent.
pub fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `https://host/` → `https://host/api/v4` (idempotent).
pub fn api_base(url: &str) -> String {
    let t = url.trim().trim_end_matches('/');
    if t.ends_with("/api/v4") {
        t.to_string()
    } else {
        format!("{t}/api/v4")
    }
}

pub fn instance_root(url: &str) -> String {
    api_base(url).trim_end_matches("/api/v4").to_string()
}

/// Filesystem-safe slug (JS `\w` is ASCII).
pub fn slugify(text: &str) -> String {
    let kept: String = text.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || c.is_whitespace() || *c == '-').collect();
    let dashed = kept.split_whitespace().collect::<Vec<_>>().join("-");
    let mut collapsed = String::new();
    for c in dashed.chars() {
        if !(c == '-' && collapsed.ends_with('-')) {
            collapsed.push(c);
        }
    }
    let s: String = collapsed.trim_matches('-').chars().take(80).collect();
    if s.is_empty() {
        "meeting".into()
    } else {
        s
    }
}

fn date_of(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

fn title_of(m: &Value) -> String {
    m["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Untitled").to_string()
}

fn started(m: &Value) -> i64 {
    m["startedAt"].as_i64().unwrap_or(0)
}

/// Per-meeting repository folder: `meetings/<title-slug>-<id suffix>`.
pub fn meeting_folder(m: &Value) -> String {
    let id: String = m["id"].as_str().unwrap_or("").chars().filter(char::is_ascii_alphanumeric).collect();
    let tail: String = id.chars().skip(id.chars().count().saturating_sub(6)).collect::<String>().to_lowercase();
    let suffix = if tail.is_empty() { "meeting".to_string() } else { tail };
    format!("meetings/{}-{suffix}", slugify(m["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("meeting")))
}

pub fn meeting_page_title(m: &Value) -> String {
    format!("Meeting: {} ({})", title_of(m), date_of(started(m)))
}

pub fn wiki_summary_title(m: &Value) -> String {
    format!("Meetings/{}-{}", date_of(started(m)), slugify(m["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("meeting")))
}

pub fn meeting_markdown(m: &Value, segments: &[Value]) -> String {
    let agenda = m["agenda"]["items"].as_array().cloned().unwrap_or_default();
    let header = format!(
        "> Imported from Local Transcribe · mode: {} · duration: {}s\n",
        m["mode"].as_str().unwrap_or(""),
        (m["durationMs"].as_f64().unwrap_or(0.0) / 1000.0).round() as i64
    );
    header + &crate::export::transcript_markdown(m["title"].as_str().unwrap_or(""), started(m), segments, &agenda)
}

pub fn summary_markdown(m: &Value) -> Result<String, String> {
    let s = &m["summary"];
    if !s.is_object() {
        return Err("Summarize the meeting before uploading its summary".into());
    }
    let strings = |k: &str| s[k].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>();
    let mut lines = vec![format!("# Summary: {}", title_of(m)), String::new(), s["text"].as_str().unwrap_or("").into(), String::new(), "## Key points".into(), String::new()];
    lines.extend(strings("keyPoints").iter().map(|p| format!("- {p}")));
    lines.push(String::new());
    let actions = strings("actionItems");
    if !actions.is_empty() {
        lines.extend(["## Action items".to_string(), String::new()]);
        lines.extend(actions.iter().map(|a| format!("- [ ] {a}")));
        lines.push(String::new());
    }
    lines.push(format!("> Summarized with {} on {}", s["model"].as_str().unwrap_or(""), date_of(s["createdAt"].as_i64().unwrap_or(0))));
    Ok(lines.join("\n"))
}

pub fn agenda_markdown(m: &Value) -> Result<String, String> {
    let items = m["agenda"]["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return Err("Add agenda items before uploading the agenda".into());
    }
    Ok(crate::export::agenda_document(m["title"].as_str().unwrap_or(""), started(m), &items))
}

fn words(t: &str) -> std::collections::HashSet<String> {
    t.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4)
        .map(String::from)
        .collect()
}

/// The transcript line an action item came from (most shared words).
pub fn quote_for<'a>(item: &ActionItem, segments: &'a [Value]) -> Option<&'a Value> {
    let want = words(&item.task);
    if want.is_empty() {
        return None;
    }
    let mut best = None;
    let mut best_score = 0;
    for s in segments {
        let score = words(s["text"].as_str().unwrap_or("")).iter().filter(|w| want.contains(*w)).count();
        if score > best_score {
            best = Some(s);
            best_score = score;
        }
    }
    (best_score >= want.len().min(2)).then_some(best).flatten()
}

pub fn action_item_issue(m: &Value, item: &ActionItem, quote: Option<&Value>) -> (String, String) {
    let title = if item.task.chars().count() > 250 { format!("{}…", item.task.chars().take(247).collect::<String>()) } else { item.task.clone() };
    let mut lines = vec![item.task.clone(), String::new()];
    if let Some(o) = &item.owner {
        lines.push(format!("**Owner:** {o}"));
    }
    if let Some(d) = &item.due {
        lines.push(format!("**Due:** {d}"));
    }
    if item.owner.is_some() || item.due.is_some() {
        lines.push(String::new());
    }
    lines.push(format!("From the meeting **{}** ({}).", title_of(m), date_of(started(m))));
    if let Some(q) = quote {
        let ms = q["startMs"].as_i64().unwrap_or(0);
        let at = format!("{:02}:{:02}", ms / 60000, (ms % 60000) / 1000);
        let speaker = q["speaker"].as_str().filter(|s| !s.is_empty()).map(|s| format!("{s}: ")).unwrap_or_default();
        lines.extend([String::new(), format!("> {speaker}{} _(at {at})_", q["text"].as_str().unwrap_or("").trim())]);
    }
    if let Some(t) = m["summary"]["text"].as_str().filter(|t| !t.is_empty()) {
        let flat = t.split('\n').filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        lines.extend([String::new(), format!("> {flat}")]);
    }
    lines.extend([String::new(), "_Created by Local Transcribe from the meeting summary._".into()]);
    (title, lines.join("\n"))
}

/// Blocking client over one configuration.
pub struct Client {
    pub config: GitlabConfig,
    http: reqwest::blocking::Client,
}

impl Client {
    pub fn new(config: GitlabConfig) -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(60)).build().map_err(|e| e.to_string())?;
        Ok(Self { config, http })
    }

    fn project_enc(&self, project: Option<&str>) -> String {
        encode(project.unwrap_or(&self.config.project).trim())
    }

    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let url = format!("{}{path}", api_base(&self.config.url));
        let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let mut req = self.http.request(m, &url).header("PRIVATE-TOKEN", self.config.token.trim()).header(reqwest::header::CONTENT_TYPE, "application/json");
        if let Some(b) = body {
            req = req.body(b.to_string());
        }
        let resp = req.send().map_err(|e| format!("Could not reach {}: {e}", instance_root(&self.config.url)))?;
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        if !status.is_success() {
            let detail: String = text.chars().take(200).collect();
            return Err(format!("GitLab {status}: {}", if detail.is_empty() { "request failed".into() } else { detail }));
        }
        if status.as_u16() == 204 || text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| format!("GitLab reply is not JSON: {e}"))
    }

    pub fn test(&self) -> Result<Value, String> {
        let user = self.request("GET", "/user", None)?;
        let project = self.request("GET", &format!("/projects/{}", self.project_enc(None)), None)?;
        Ok(json!({ "username": user["username"], "project": project["path_with_namespace"] }))
    }

    fn wiki_url(&self, slug: &str) -> String {
        format!("{}/{}/-/wikis/{}", instance_root(&self.config.url), self.config.project_path(), encode(slug))
    }

    pub fn upload_wiki(&self, title: &str, content: &str) -> Result<Value, String> {
        let p = self.project_enc(None);
        let slug = slugify(title);
        let body = json!({ "title": title, "content": content, "format": "markdown" });
        let page = self
            .request("POST", &format!("/projects/{p}/wikis"), Some(&body))
            .or_else(|_| self.request("PUT", &format!("/projects/{p}/wikis/{}", encode(&slug)), Some(&body)))?;
        Ok(json!({ "url": self.wiki_url(page["slug"].as_str().filter(|s| !s.is_empty()).unwrap_or(&slug)), "target": "wiki" }))
    }

    pub fn upload_issue(&self, title: &str, content: &str) -> Result<Value, String> {
        let issue = self.request("POST", &format!("/projects/{}/issues", self.project_enc(None)), Some(&json!({ "title": title, "description": content, "labels": "local-transcribe" })))?;
        let url = issue["web_url"].as_str().map(String::from).unwrap_or_else(|| format!("{}/{}/-/issues/{}", instance_root(&self.config.url), self.config.project_path(), issue["iid"]));
        Ok(json!({ "url": url, "target": "issue" }))
    }

    pub fn upload_file(&self, m: &Value, content: &str, name: &str, commit_prefix: &str) -> Result<Value, String> {
        let path = format!("{}/{name}", meeting_folder(m));
        let body = json!({
            "branch": self.config.branch,
            "content": base64::engine::general_purpose::STANDARD.encode(content.as_bytes()),
            "encoding": "base64",
            "commit_message": format!("{commit_prefix} {}", meeting_page_title(m)),
        });
        let route = format!("/projects/{}/repository/files/{}", self.project_enc(None), encode(&path));
        let file = self.request("POST", &route, Some(&body)).or_else(|_| self.request("PUT", &route, Some(&body)))?;
        let fp = file["file_path"].as_str().unwrap_or(&path).to_string();
        let url = file["web_url"].as_str().map(String::from).unwrap_or_else(|| format!("{}/{}/-/blob/{}/{fp}", instance_root(&self.config.url), self.config.project_path(), self.config.branch));
        Ok(json!({ "url": url, "target": "file" }))
    }

    /// what = transcript | summary | agenda | wikiSummary
    pub fn upload(&self, what: &str, m: &Value, segments: &[Value]) -> Result<Value, String> {
        let title = meeting_page_title(m);
        let target = self.config.target.as_str();
        match (what, target) {
            ("transcript", "wiki") => self.upload_wiki(&title, &meeting_markdown(m, segments)),
            ("transcript", "issue") => self.upload_issue(&title, &meeting_markdown(m, segments)),
            ("transcript", _) => self.upload_file(m, &meeting_markdown(m, segments), "transcript.md", "Add transcript:"),
            ("summary", "file") => self.upload_file(m, &summary_markdown(m)?, "summary.md", "Add summary:"),
            ("summary", "wiki") => self.upload_wiki(&format!("{title} — Summary"), &summary_markdown(m)?),
            ("summary", _) => Err("Summary upload needs the Wiki page or Repository file target".into()),
            ("agenda", "file") => self.upload_file(m, &agenda_markdown(m)?, "agenda.md", "Add agenda:"),
            ("agenda", "wiki") => self.upload_wiki(&format!("{title} — Agenda"), &agenda_markdown(m)?),
            ("agenda", _) => self.upload_issue(&format!("Agenda: {} ({})", title_of(m), date_of(started(m))), &agenda_markdown(m)?),
            ("wikiSummary", _) => self.upload_wiki(&wiki_summary_title(m), &summary_markdown(m)?),
            _ => Err(format!("Unknown upload: {what} (transcript | summary | agenda | wikiSummary)")),
        }
    }

    fn member_name(&self, id: i64) -> Option<String> {
        self.request("GET", &format!("/projects/{}/members/all/{id}", self.project_enc(None)), None).ok()?["username"].as_str().map(String::from)
    }

    /// The project member an owner name means, when exactly one matches.
    fn find_member(&self, owner: &str) -> Option<(i64, String)> {
        let name = owner.trim_start_matches('@').trim();
        if name.is_empty() {
            return None;
        }
        let list = self.request("GET", &format!("/projects/{}/members/all?query={}&per_page=20", self.project_enc(None), encode(name)), None).ok()?;
        let members = list.as_array()?.clone();
        let norm = |v: &Value| v.as_str().unwrap_or("").trim().to_lowercase();
        let want = name.to_lowercase();
        let exact: Vec<&Value> = members.iter().filter(|m| norm(&m["username"]) == want || norm(&m["name"]) == want).collect();
        let pick = if exact.len() == 1 { exact[0] } else if members.len() == 1 { &members[0] } else { return None };
        Some((pick["id"].as_i64()?, pick["username"].as_str().unwrap_or("").to_string()))
    }

    /// One issue per item, in order. On a failure, `Err((message, created so far))`.
    pub fn create_issues(&self, m: &Value, items: &[ActionItem], overrides: &Value, segments: &[Value]) -> Result<Vec<Value>, (String, Vec<Value>)> {
        let p = self.project_enc(None);
        let split = |s: &str| s.split(',').map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(",");
        let default_labels = split(self.config.labels.as_deref().unwrap_or(DEFAULT_LABELS));
        let mut created = Vec::new();
        for item in items {
            let o = &overrides[&item.text];
            let assignee = match o["assigneeId"].as_i64() {
                Some(id) if id > 0 => Some((id, self.member_name(id).unwrap_or_default())),
                Some(_) => None,
                None => item.owner.as_deref().filter(|_| self.config.assign_by_name != Some(false)).and_then(|n| self.find_member(n)),
            };
            let quote = if self.config.link_back != Some(false) { quote_for(item, segments) } else { None };
            let (built_title, description) = action_item_issue(m, item, quote);
            let title = o["title"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from).unwrap_or(built_title);
            let labels = o["labels"].as_str().map(split).unwrap_or_else(|| default_labels.clone());
            let mut body = json!({ "title": title, "description": description, "labels": labels });
            if let Some(d) = &item.due_date {
                body["due_date"] = json!(d);
            }
            if let Some((id, _)) = &assignee {
                body["assignee_ids"] = json!([id]);
            }
            match self.request("POST", &format!("/projects/{p}/issues"), Some(&body)) {
                Ok(issue) => {
                    let path = self.config.project_path();
                    let url = issue["web_url"].as_str().map(String::from).unwrap_or_else(|| format!("{}/{path}/-/issues/{}", instance_root(&self.config.url), issue["iid"]));
                    let mut r = json!({ "item": item.text, "project": path, "url": url });
                    if let Some(iid) = issue["iid"].as_i64() {
                        r["iid"] = json!(iid);
                    }
                    if let Some((_, u)) = &assignee {
                        r["assignee"] = json!(u);
                    }
                    created.push(r);
                }
                Err(e) => return Err((e, created)),
            }
        }
        Ok(created)
    }

    pub fn projects(&self, search: Option<&str>, group_id: Option<i64>) -> Result<Value, String> {
        let mut q = vec!["simple=true".to_string(), "per_page=100".into(), "order_by=last_activity_at".into()];
        if let Some(s) = search.map(str::trim).filter(|s| !s.is_empty()) {
            q.push(format!("search={}", encode(s)));
        }
        let path = match group_id {
            Some(g) => {
                q.push("include_subgroups=true".into());
                format!("/groups/{g}/projects?{}", q.join("&"))
            }
            None => {
                if self.config.members_only != Some(false) {
                    q.push("membership=true".into());
                }
                format!("/projects?{}", q.join("&"))
            }
        };
        let list = self.request("GET", &path, None)?;
        Ok(Value::Array(
            list.as_array().into_iter().flatten().map(|p| json!({ "id": p["id"], "path": p["path_with_namespace"], "name": p["name_with_namespace"], "webUrl": p["web_url"] })).collect(),
        ))
    }

    pub fn groups(&self, search: Option<&str>) -> Result<Value, String> {
        let mut q = vec!["per_page=100".to_string(), "order_by=name".into()];
        if self.config.members_only != Some(false) {
            q.push("min_access_level=10".into());
        }
        if let Some(s) = search.map(str::trim).filter(|s| !s.is_empty()) {
            q.push(format!("search={}", encode(s)));
        }
        let list = self.request("GET", &format!("/groups?{}", q.join("&")), None)?;
        Ok(Value::Array(list.as_array().into_iter().flatten().map(|g| json!({ "id": g["id"], "path": g["full_path"], "name": g["full_name"] })).collect()))
    }

    /// Members (inherited included) with the public e-mail when shown (first 50 looked up).
    pub fn people(&self, project: Option<&str>, group_id: Option<i64>) -> Result<Value, String> {
        let base = match group_id {
            Some(g) => format!("/groups/{g}"),
            None => format!("/projects/{}", self.project_enc(project)),
        };
        let list = self.request("GET", &format!("{base}/members/all?per_page=100"), None)?;
        let is_bot = |u: &str| {
            let rest = u.strip_prefix("project_").or_else(|| u.strip_prefix("group_"));
            rest.and_then(|r| r.split_once('_')).is_some_and(|(n, tail)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && tail.starts_with("bot"))
        };
        let mut out = Vec::new();
        for (i, m) in list.as_array().into_iter().flatten().filter(|m| m["state"] != "blocked" && !is_bot(m["username"].as_str().unwrap_or(""))).enumerate() {
            let mut email = [&m["email"], &m["public_email"]].into_iter().find_map(|e| e.as_str().filter(|s| !s.is_empty()).map(String::from));
            if email.is_none() && i < 50 {
                if let Some(id) = m["id"].as_i64() {
                    email = self.request("GET", &format!("/users/{id}"), None).ok().and_then(|u| u["public_email"].as_str().filter(|s| !s.is_empty()).map(String::from));
                }
            }
            let mut p = json!({ "id": m["id"], "username": m["username"], "name": m["name"] });
            if let Some(e) = email {
                p["email"] = json!(e);
            }
            out.push(p);
        }
        Ok(Value::Array(out))
    }

    pub fn members(&self, project: Option<&str>) -> Result<Value, String> {
        self.request("GET", &format!("/projects/{}/members/all?per_page=100", self.project_enc(project)), None)
    }

    pub fn labels(&self) -> Result<Value, String> {
        let list = self.request("GET", &format!("/projects/{}/labels?per_page=100", self.project_enc(None)), None)?;
        Ok(Value::Array(list.as_array().into_iter().flatten().map(|l| l["name"].clone()).collect()))
    }

    pub fn issue_states(&self, iids: &[i64], project: Option<&str>) -> Result<Value, String> {
        if iids.is_empty() {
            return Ok(json!({}));
        }
        let q = iids.iter().map(|i| format!("iids[]={i}")).collect::<Vec<_>>().join("&");
        let list = self.request("GET", &format!("/projects/{}/issues?{q}&per_page=100", self.project_enc(project)), None)?;
        let mut out = Map::new();
        for i in list.as_array().into_iter().flatten() {
            out.insert(i["iid"].to_string(), i["state"].clone());
        }
        Ok(Value::Object(out))
    }
}

fn failed(e: impl std::fmt::Display) -> RpcError {
    RpcError::failed(e.to_string())
}

impl Core {
    /// The saved config, with `params.config` fields on top (Settings tests a
    /// config before saving it; a picker may name another project).
    async fn gitlab_config(&self, params: &Value) -> GitlabConfig {
        let settings = self.settings_map().await;
        let mut base = match &settings["gitlab-config"] {
            Value::String(s) => serde_json::from_str(s).unwrap_or(json!({})),
            v if v.is_object() => v.clone(),
            _ => json!({}),
        };
        if let (Some(b), Some(o)) = (base.as_object_mut(), params["config"].as_object()) {
            for (k, v) in o {
                b.insert(k.clone(), v.clone());
            }
        }
        GitlabConfig::from_setting(&base)
    }

    async fn meeting_and_segments(&self, id: &str) -> Result<(Value, Vec<Value>), RpcError> {
        let (dir, mid) = (self.ctx.user_dir.clone(), id.to_string());
        let (m, segs) = tokio::task::spawn_blocking(move || -> Result<(Value, Vec<Value>), String> {
            let conn = db::open(&dir)?;
            let m = db::get(&conn, "meetings", &mid)?;
            let mut segs = db::get_by_index(&conn, "segments", "meetingId", &mid)?;
            segs.sort_by_key(|s| s["sequence"].as_i64().unwrap_or(0));
            Ok((m, segs))
        })
        .await
        .map_err(failed)?
        .map_err(failed)?;
        if m.is_null() {
            return Err(failed(format!("Meeting not found: {id}")));
        }
        let names = m["speakerNames"].clone();
        Ok((m, crate::export::named(&segs, &names)))
    }

    async fn record_on_meeting(&self, id: &str, patch: Map<String, Value>) {
        let (dir, mid) = (self.ctx.user_dir.clone(), id.to_string());
        let _ = tokio::task::spawn_blocking(move || db::patch(&mut db::open(&dir)?, "meetings", &mid, patch)).await;
        self.emit("meeting.changed", json!({ "id": id, "change": "updated" }));
    }

    async fn on_client<T: Send + 'static>(&self, config: GitlabConfig, f: impl FnOnce(&Client) -> T + Send + 'static) -> Result<T, RpcError> {
        if let Some(p) = config.problem() {
            return Err(failed(p));
        }
        tokio::task::spawn_blocking(move || Client::new(config).map(|c| f(&c))).await.map_err(failed)?.map_err(failed)
    }

    /// The entry before a request; one that cannot be made gets none.
    async fn note_gitlab(&self, config: &GitlabConfig, why: &str, sent: &str) -> Result<(), RpcError> {
        if let Some(p) = config.problem() {
            return Err(failed(p));
        }
        self.note_first(&config.url, why, sent).await
    }

    pub(crate) async fn gitlab(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        let config = self.gitlab_config(&params).await;
        let text = |k: &str| params[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        match method {
            "gitlab.config" => {
                // Never the token itself.
                let mut c = serde_json::to_value(&config).unwrap_or_default();
                c["token"] = json!(if config.token.is_empty() { "" } else { "••••" });
                c["problem"] = json!(config.problem());
                Ok(c)
            }
            "gitlab.test" => {
                self.note_gitlab(&config, "Tested the GitLab connection", "Access token").await?;
                self.on_client(config, |c| c.test()).await?.map_err(failed)
            }
            "gitlab.upload" => {
                let id = text("meetingId").ok_or_else(|| failed("meetingId is required"))?;
                let what = text("what").unwrap_or_else(|| "transcript".into());
                let (m, segs) = self.meeting_and_segments(&id).await?;
                let (why, sent) = match what.as_str() {
                    "transcript" => (format!("Uploaded the transcript of \"{}\"", title_of(&m)), format!("Transcript ({} lines)", segs.len())),
                    "agenda" => (format!("Uploaded the agenda of \"{}\"", title_of(&m)), "Agenda only".into()),
                    "wikiSummary" => (format!("Posted the summary of \"{}\" to the wiki", title_of(&m)), "Summary only".into()),
                    _ => (format!("Posted the summary of \"{}\"", title_of(&m)), "Summary only".into()),
                };
                self.note_gitlab(&config, &why, &sent).await?;
                let (m2, w) = (m.clone(), what.clone());
                let result = self.on_client(config, move |c| c.upload(&w, &m2, &segs)).await?.map_err(failed)?;
                let field = match what.as_str() {
                    "transcript" => "gitlab",
                    "agenda" => "gitlabAgenda",
                    _ => "gitlabSummary",
                };
                let mut patch = Map::new();
                patch.insert(field.into(), json!({ "url": result["url"], "target": result["target"], "uploadedAt": crate::recording::now_ms() }));
                self.record_on_meeting(&id, patch).await;
                Ok(result)
            }
            "gitlab.issues" => {
                let id = text("meetingId").ok_or_else(|| failed("meetingId is required"))?;
                let (m, segs) = self.meeting_and_segments(&id).await?;
                let today = chrono::Local::now().date_naive();
                let all = action_items_of(&m, today);
                let wanted: Vec<ActionItem> = match params["items"].as_array() {
                    Some(sel) => all.into_iter().filter(|a| sel.iter().any(|s| s.as_str() == Some(&a.text))).collect(),
                    // Default: every item without an issue yet.
                    None => {
                        let done: Vec<&str> = m["gitlabActionIssues"].as_array().into_iter().flatten().filter_map(|i| i["item"].as_str()).collect();
                        all.into_iter().filter(|a| !done.contains(&a.text.as_str())).collect()
                    }
                };
                if wanted.is_empty() {
                    return Err(failed("No action items to create issues for"));
                }
                let mut config = config;
                if let Some(p) = text("project") {
                    config.project = p;
                }
                let n = wanted.len();
                let s = if n == 1 { "" } else { "s" };
                self.note_gitlab(&config, &format!("Created {n} issue{s} in {} from \"{}\"", config.project, title_of(&m)), &format!("{n} title{s}, {n} quote{s}")).await?;
                let overrides = params["overrides"].clone();
                let m2 = m.clone();
                let out = self.on_client(config, move |c| c.create_issues(&m2, &wanted, &overrides, &segs)).await?;
                let (created, error) = match out {
                    Ok(c) => (c, None),
                    Err((e, c)) => (c, Some(e)),
                };
                if !created.is_empty() {
                    let now = crate::recording::now_ms();
                    let mut list = m["gitlabActionIssues"].as_array().cloned().unwrap_or_default();
                    list.extend(created.iter().map(|c| {
                        let mut c = c.clone();
                        c["createdAt"] = json!(now);
                        c
                    }));
                    let mut patch = Map::new();
                    patch.insert("gitlabActionIssues".into(), Value::Array(list));
                    self.record_on_meeting(&id, patch).await;
                }
                // On a failure the issues made before it are kept and reported.
                Ok(json!({ "created": created, "error": error }))
            }
            "gitlab.projects" => {
                self.note_gitlab(&config, "Listed GitLab projects", "Search text").await?;
                let (s, g) = (text("search"), params["groupId"].as_i64());
                self.on_client(config, move |c| c.projects(s.as_deref(), g)).await?.map_err(failed)
            }
            "gitlab.groups" => {
                self.note_gitlab(&config, "Listed GitLab groups", "Search text").await?;
                let s = text("search");
                self.on_client(config, move |c| c.groups(s.as_deref())).await?.map_err(failed)
            }
            "gitlab.people" => {
                self.note_gitlab(&config, "Loaded people from GitLab", "Project or group").await?;
                let (p, g) = (text("project"), params["groupId"].as_i64());
                self.on_client(config, move |c| c.people(p.as_deref(), g)).await?.map_err(failed)
            }
            "gitlab.members" => {
                self.note_gitlab(&config, "Listed project members", "Project").await?;
                let p = text("project");
                self.on_client(config, move |c| c.members(p.as_deref())).await?.map_err(failed)
            }
            "gitlab.labels" => {
                self.note_gitlab(&config, "Listed project labels", "Project").await?;
                self.on_client(config, |c| c.labels()).await?.map_err(failed)
            }
            "gitlab.issueStates" => {
                let iids: Vec<i64> = params["iids"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
                self.note_gitlab(&config, "Refreshed issue status", &format!("{} issue numbers", iids.len())).await?;
                let p = text("project");
                self.on_client(config, move |c| c.issue_states(&iids, p.as_deref())).await?.map_err(failed)
            }
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    #[test]
    fn names_match_the_ui() {
        assert_eq!(api_base("https://git.example.com/"), "https://git.example.com/api/v4");
        assert_eq!(api_base("https://git.example.com/api/v4"), "https://git.example.com/api/v4");
        assert_eq!(encode("group/sub project"), "group%2Fsub%20project");
        assert_eq!(slugify("Meeting: Q4 -- roadmap (2026-10-21)"), "meeting-q4-roadmap-2026-10-21");
        let m = json!({ "id": "a1b2-c3d4-e5f6", "title": "Q4 Sync", "startedAt": 1_792_540_800_000i64 });
        assert_eq!(meeting_folder(&m), "meetings/q4-sync-d4e5f6");
        assert_eq!(meeting_page_title(&m), "Meeting: Q4 Sync (2026-10-21)");
        assert_eq!(wiki_summary_title(&m), "Meetings/2026-10-21-q4-sync");
    }

    #[test]
    fn issue_text_quotes_the_transcript() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let item = crate::actions::parse_action_item("Anna: send the budget draft (2026-10-30)", today);
        let segs = vec![json!({ "startMs": 75_000, "text": "Anna will send the budget draft", "speaker": "Bob" }), json!({ "startMs": 0, "text": "hello" })];
        let q = quote_for(&item, &segs).unwrap();
        let m = json!({ "title": "Q4", "startedAt": 1_792_540_800_000i64, "summary": { "text": "We\nplanned." } });
        let (title, body) = action_item_issue(&m, &item, Some(q));
        assert_eq!(title, "send the budget draft");
        assert!(body.contains("**Owner:** Anna\n**Due:** 2026-10-30\n\nFrom the meeting **Q4** (2026-10-21)."));
        assert!(body.contains("> Bob: Anna will send the budget draft _(at 01:15)_"));
        assert!(body.contains("> We planned."));
    }

    type Seen = std::thread::JoinHandle<Vec<(String, String, String)>>;

    /// A one-connection-per-request fake GitLab: replies by path, records requests.
    fn fake_gitlab(replies: Vec<(&'static str, u16, &'static str)>) -> (String, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (prefix, status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut len = 0;
                let mut token = String::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("private-token:") {
                        token = h[14..].trim().to_string();
                    }
                }
                let mut buf = vec![0; len];
                reader.read_exact(&mut buf).unwrap();
                assert!(line.contains(prefix), "expected {prefix} in {line}");
                assert_eq!(token, "tok");
                seen.push((line.trim().to_string(), String::from_utf8(buf).unwrap(), token));
                write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            seen
        });
        (addr, handle)
    }

    #[test]
    fn wiki_upload_falls_back_to_update_and_issues_keep_what_was_made() {
        let (url, server) = fake_gitlab(vec![
            ("POST /api/v4/projects/team%2Fnotes/wikis", 400, r#"{"message":"exists"}"#),
            ("PUT /api/v4/projects/team%2Fnotes/wikis/meeting-q4-2026-10-21", 200, r#"{"slug":"meeting-q4-2026-10-21"}"#),
            ("GET /api/v4/projects/team%2Fnotes/members/all?query=Anna", 200, r#"[{"id":7,"username":"anna","name":"Anna"}]"#),
            ("POST /api/v4/projects/team%2Fnotes/issues", 201, r#"{"iid":3,"web_url":"https://g/i/3"}"#),
            ("POST /api/v4/projects/team%2Fnotes/issues", 500, r#"boom"#),
        ]);
        let c = Client::new(GitlabConfig { url, project: "team/notes".into(), token: "tok".into(), ..Default::default() }).unwrap();
        let m = json!({ "id": "x", "title": "Q4", "startedAt": 1_792_540_800_000i64, "mode": "speaker" });
        let r = c.upload("transcript", &m, &[json!({ "startMs": 0, "endMs": 1000, "text": "hi" })]).unwrap();
        assert!(r["url"].as_str().unwrap().ends_with("/team/notes/-/wikis/meeting-q4-2026-10-21"));
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let items = vec![crate::actions::parse_action_item("Anna: send it (2026-10-30)", today), crate::actions::parse_action_item("Book a room", today)];
        let (err, created) = c.create_issues(&m, &items, &Value::Null, &[]).unwrap_err();
        assert!(err.contains("500"));
        assert_eq!(created.len(), 1);
        assert_eq!(created[0]["assignee"], "anna");
        assert_eq!(created[0]["iid"], 3);
        let seen = server.join().unwrap();
        let issue: Value = serde_json::from_str(&seen[3].1).unwrap();
        assert_eq!((issue["due_date"].as_str(), issue["assignee_ids"][0].as_i64()), (Some("2026-10-30"), Some(7)));
        assert_eq!(issue["labels"], "local-transcribe,action-item");
    }
}
