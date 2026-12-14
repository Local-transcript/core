//! TUI state and logic, kept free of the terminal and the socket: keys and
//! core events go in, `Action`s (core calls) come out. `mod.rs` runs the
//! actions and feeds the results back through `done`.
use std::collections::HashMap;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    List,
    Meeting,
    Recording,
    Models,
}

/// The status tabs of the meetings list (same as the app's Home).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    NotTranscribed,
    Transcribed,
    Failed,
}

impl Filter {
    pub const ALL: [Filter; 4] = [Filter::All, Filter::NotTranscribed, Filter::Transcribed, Filter::Failed];

    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::NotTranscribed => "Not transcribed",
            Filter::Transcribed => "Transcribed",
            Filter::Failed => "Failed",
        }
    }

    pub fn keeps(self, meeting: &Value) -> bool {
        let status = meeting["transcriptionStatus"].as_str().unwrap_or("not_started");
        match self {
            Filter::All => true,
            Filter::NotTranscribed => !matches!(status, "completed" | "failed"),
            Filter::Transcribed => status == "completed",
            Filter::Failed => status == "failed",
        }
    }

    fn next(self) -> Filter {
        let i = Filter::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Filter::ALL[(i + 1) % Filter::ALL.len()]
    }
}

/// A one-line question at the bottom of the screen.
#[derive(Debug, Clone, PartialEq)]
pub enum Prompt {
    /// Typing a search; Enter searches titles and transcripts.
    Search(String),
    /// s / d / b: which sources to record.
    NewRecording,
    ConfirmDelete(String),
    Rename(String, String),
    DownloadModel(String),
}

/// Keys, independent of the terminal library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Enter,
    Esc,
    Backspace,
    Up,
    Down,
    PageUp,
    PageDown,
    Tab,
}

/// Core calls the runner makes for the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    LoadMeetings,
    SearchTranscripts(String),
    Open(String),
    RecordingStatus,
    StartRecording(&'static str),
    Pause,
    Resume,
    StopRecording,
    Transcribe(String),
    CancelTranscription(String),
    Summarize(String),
    Rename(String, String),
    Delete(String),
    Export(String),
    LoadModels,
    Download(String),
    UseModel(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recording {
    pub meeting_id: String,
    pub state: String,
    pub elapsed_ms: f64,
    /// dBFS per input.
    pub levels: Vec<f64>,
    pub unsaved_chunks: u64,
    pub error: Option<String>,
    /// Live transcription lines, when it is on.
    pub live: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub stage: String,
    pub percent: Option<f64>,
}

#[derive(Debug, Default)]
pub struct App {
    pub screen: Option<Screen>,
    pub meetings: Vec<Value>,
    pub filter: Option<Filter>,
    pub selected: usize,
    /// The search that filters the list (titles at once, transcripts via the core).
    pub query: String,
    pub hits: Vec<Value>,
    pub prompt: Option<Prompt>,
    /// `meetings.get` of the open meeting: {meeting, segments}.
    pub open: Option<Value>,
    pub scroll: u16,
    pub jobs: HashMap<String, Job>,
    /// Meetings being summarized (the call runs until the reply).
    pub summarizing: Vec<String>,
    pub recording: Option<Recording>,
    pub models: Vec<Value>,
    pub model_status: Value,
    pub model_selected: usize,
    /// name → (received, total) bytes.
    pub downloads: HashMap<String, (u64, u64)>,
    pub message: Option<String>,
    pub quit: bool,
}

pub fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

impl App {
    pub fn new() -> (Self, Vec<Action>) {
        let app = App { screen: Some(Screen::List), filter: Some(Filter::All), ..Default::default() };
        (app, vec![Action::LoadMeetings, Action::RecordingStatus])
    }

    pub fn screen(&self) -> Screen {
        self.screen.unwrap_or(Screen::List)
    }

    pub fn filter(&self) -> Filter {
        self.filter.unwrap_or(Filter::All)
    }

    /// The meetings the list shows: status tab, then the search (title, or a transcript hit).
    pub fn visible(&self) -> Vec<&Value> {
        let q = self.query.to_lowercase();
        self.meetings
            .iter()
            .filter(|m| self.filter().keeps(m))
            .filter(|m| {
                q.is_empty()
                    || text(m, "title").to_lowercase().contains(&q)
                    || self.hits.iter().any(|h| h["meetingId"] == m["id"])
            })
            .collect()
    }

    fn selected_id(&self) -> Option<String> {
        self.visible().get(self.selected).map(|m| text(m, "id"))
    }

    fn open_id(&self) -> Option<String> {
        self.open.as_ref().map(|o| text(&o["meeting"], "id"))
    }

    fn clamp(&mut self) {
        let n = self.visible().len();
        self.selected = if n == 0 { 0 } else { self.selected.min(n - 1) };
    }

    pub fn key(&mut self, key: Key) -> Vec<Action> {
        if key == Key::Ctrl('c') {
            self.quit = true;
            return vec![];
        }
        if let Some(prompt) = self.prompt.take() {
            return self.prompt_key(prompt, key);
        }
        self.message = None;
        match self.screen() {
            Screen::List => self.list_key(key),
            Screen::Meeting => self.meeting_key(key),
            Screen::Recording => self.recording_key(key),
            Screen::Models => self.models_key(key),
        }
    }

    fn prompt_key(&mut self, prompt: Prompt, key: Key) -> Vec<Action> {
        let edit = |mut s: String| -> Option<String> {
            match key {
                Key::Char(c) => {
                    s.push(c);
                    Some(s)
                }
                Key::Backspace => {
                    s.pop();
                    Some(s)
                }
                _ => None,
            }
        };
        match (prompt, key) {
            (_, Key::Esc) => vec![],
            (Prompt::Search(q), Key::Enter) => {
                self.query = q.trim().to_string();
                self.hits.clear();
                self.selected = 0;
                if self.query.is_empty() { vec![] } else { vec![Action::SearchTranscripts(self.query.clone())] }
            }
            (Prompt::Search(q), _) => {
                if let Some(q) = edit(q) {
                    // Titles filter as you type; transcripts on Enter.
                    self.query = q.clone();
                    self.hits.clear();
                    self.clamp();
                    self.prompt = Some(Prompt::Search(q));
                }
                vec![]
            }
            (Prompt::NewRecording, Key::Char(c)) => match c {
                's' | 'm' => self.start("speaker"),
                'd' => self.start("device"),
                'b' => self.start("dual"),
                _ => {
                    self.prompt = Some(Prompt::NewRecording);
                    vec![]
                }
            },
            (Prompt::NewRecording, _) => {
                self.prompt = Some(Prompt::NewRecording);
                vec![]
            }
            (Prompt::ConfirmDelete(id), Key::Char('y')) => {
                self.screen = Some(Screen::List);
                self.open = None;
                vec![Action::Delete(id)]
            }
            (Prompt::ConfirmDelete(_), _) => vec![],
            (Prompt::Rename(id, title), Key::Enter) => {
                let title = title.trim().to_string();
                if title.is_empty() { vec![] } else { vec![Action::Rename(id, title)] }
            }
            (Prompt::Rename(id, title), _) => {
                self.prompt = Some(Prompt::Rename(id, edit(title.clone()).unwrap_or(title)));
                vec![]
            }
            (Prompt::DownloadModel(name), Key::Enter) => {
                let name = name.trim().to_string();
                if name.is_empty() { vec![] } else { vec![Action::Download(name)] }
            }
            (Prompt::DownloadModel(name), _) => {
                self.prompt = Some(Prompt::DownloadModel(edit(name.clone()).unwrap_or(name)));
                vec![]
            }
        }
    }

    fn start(&mut self, mode: &'static str) -> Vec<Action> {
        if self.recording.is_some() {
            self.screen = Some(Screen::Recording);
            return vec![];
        }
        vec![Action::StartRecording(mode)]
    }

    fn list_key(&mut self, key: Key) -> Vec<Action> {
        let n = self.visible().len();
        match key {
            Key::Char('q') => self.quit = true,
            Key::Down | Key::Char('j') if n > 0 => self.selected = (self.selected + 1).min(n - 1),
            Key::Up | Key::Char('k') => self.selected = self.selected.saturating_sub(1),
            Key::PageDown => self.selected = (self.selected + 10).min(n.saturating_sub(1)),
            Key::PageUp => self.selected = self.selected.saturating_sub(10),
            Key::Tab | Key::Char('f') => {
                self.filter = Some(self.filter().next());
                self.selected = 0;
            }
            Key::Char('/') => self.prompt = Some(Prompt::Search(self.query.clone())),
            Key::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.hits.clear();
                self.clamp();
            }
            Key::Enter => {
                if let Some(id) = self.selected_id() {
                    return vec![Action::Open(id)];
                }
            }
            Key::Char('n') | Key::Char('r') => {
                if self.recording.is_some() {
                    self.screen = Some(Screen::Recording);
                } else {
                    self.prompt = Some(Prompt::NewRecording);
                }
            }
            Key::Char('m') => {
                self.screen = Some(Screen::Models);
                return vec![Action::LoadModels];
            }
            Key::Char('g') => return vec![Action::LoadMeetings],
            Key::Char('d') => {
                if let Some(id) = self.selected_id() {
                    self.prompt = Some(Prompt::ConfirmDelete(id));
                }
            }
            _ => {}
        }
        vec![]
    }

    fn meeting_key(&mut self, key: Key) -> Vec<Action> {
        let Some(id) = self.open_id() else {
            self.screen = Some(Screen::List);
            return vec![];
        };
        let running = self.jobs.get(&id).is_some_and(|j| !matches!(j.stage.as_str(), "done" | "failed" | "cancelled"));
        match key {
            Key::Esc | Key::Char('q') | Key::Backspace => {
                self.screen = Some(Screen::List);
                self.open = None;
                self.scroll = 0;
                return vec![Action::LoadMeetings];
            }
            Key::Down | Key::Char('j') => self.scroll = self.scroll.saturating_add(1),
            Key::Up | Key::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            Key::PageDown => self.scroll = self.scroll.saturating_add(20),
            Key::PageUp => self.scroll = self.scroll.saturating_sub(20),
            Key::Char('t') if running => self.message = Some("Already transcribing (c cancels).".into()),
            Key::Char('t') => return vec![Action::Transcribe(id)],
            Key::Char('c') if running => return vec![Action::CancelTranscription(id)],
            Key::Char('s') if self.summarizing.contains(&id) => self.message = Some("Already summarizing.".into()),
            Key::Char('s') => {
                let done = self.open.as_ref().is_some_and(|o| o["meeting"]["transcriptionStatus"] == "completed");
                if !done {
                    self.message = Some("Transcribe it first (t).".into());
                } else {
                    self.summarizing.push(id.clone());
                    return vec![Action::Summarize(id)];
                }
            }
            Key::Char('e') => return vec![Action::Export(id)],
            Key::Char('r') => {
                let title = self.open.as_ref().map(|o| text(&o["meeting"], "title")).unwrap_or_default();
                self.prompt = Some(Prompt::Rename(id, title));
            }
            Key::Char('d') => self.prompt = Some(Prompt::ConfirmDelete(id)),
            _ => {}
        }
        vec![]
    }

    fn recording_key(&mut self, key: Key) -> Vec<Action> {
        let Some(rec) = &self.recording else {
            self.screen = Some(Screen::List);
            return vec![];
        };
        match key {
            Key::Char('p') | Key::Char(' ') if rec.state == "paused" => vec![Action::Resume],
            Key::Char('p') | Key::Char(' ') => vec![Action::Pause],
            Key::Char('x') | Key::Char('s') | Key::Enter => vec![Action::StopRecording],
            // Leave the room; the core keeps recording (n comes back).
            Key::Esc | Key::Char('q') => {
                self.screen = Some(Screen::List);
                vec![Action::LoadMeetings]
            }
            _ => vec![],
        }
    }

    fn models_key(&mut self, key: Key) -> Vec<Action> {
        let n = self.models.len();
        match key {
            Key::Esc | Key::Char('q') => self.screen = Some(Screen::List),
            Key::Down | Key::Char('j') if n > 0 => self.model_selected = (self.model_selected + 1).min(n - 1),
            Key::Up | Key::Char('k') => self.model_selected = self.model_selected.saturating_sub(1),
            Key::Enter | Key::Char('u') => {
                if let Some(m) = self.models.get(self.model_selected) {
                    if m["installed"] == true {
                        return vec![Action::UseModel(model_name(m))];
                    }
                    self.prompt = Some(Prompt::DownloadModel(model_name(m)));
                }
            }
            Key::Char('d') => {
                let recommended = text(&self.model_status, "recommendedModel");
                self.prompt = Some(Prompt::DownloadModel(recommended));
            }
            _ => {}
        }
        vec![]
    }

    /// A core event (from `events.subscribe`).
    pub fn event(&mut self, e: &Value) -> Vec<Action> {
        match e["type"].as_str().unwrap_or_default() {
            "recording.levels" => {
                let rec = self.recording.get_or_insert_with(Default::default);
                rec.meeting_id = text(e, "meetingId");
                rec.state = text(e, "state");
                rec.elapsed_ms = e["elapsedMs"].as_f64().unwrap_or(rec.elapsed_ms);
                rec.levels = e["levels"].as_array().into_iter().flatten().map(|l| l.as_f64().unwrap_or(-120.0)).collect();
                rec.unsaved_chunks = e["unsavedChunks"].as_u64().unwrap_or(0);
                vec![]
            }
            "recording.state" => {
                let state = text(e, "state");
                if state == "stopped" {
                    let id = text(e, "meetingId");
                    self.recording = None;
                    if self.screen() == Screen::Recording {
                        self.screen = Some(Screen::Meeting);
                        return vec![Action::Open(id), Action::LoadMeetings];
                    }
                    return vec![Action::LoadMeetings];
                }
                let rec = self.recording.get_or_insert_with(Default::default);
                rec.meeting_id = text(e, "meetingId");
                rec.state = state;
                if let Some(err) = e["error"].as_str() {
                    rec.error = Some(err.to_string());
                }
                vec![]
            }
            "live.segment" => {
                if let Some(rec) = self.recording.as_mut().filter(|r| r.meeting_id == text(e, "meetingId")) {
                    rec.live.push(text(e, "text").trim().to_string());
                }
                vec![]
            }
            "job.progress" if e["job"] == "transcription" => {
                let id = text(e, "meetingId");
                let stage = text(e, "stage");
                let finished = matches!(stage.as_str(), "done" | "failed" | "cancelled");
                if stage == "failed" {
                    self.message = Some(format!("Transcription failed: {}", e["error"].as_str().unwrap_or("unknown error")));
                }
                self.jobs.insert(id.clone(), Job { stage, percent: e["percent"].as_f64() });
                if finished && self.open_id().as_deref() == Some(id.as_str()) {
                    return vec![Action::Open(id)];
                }
                vec![]
            }
            "meeting.changed" if self.screen() == Screen::List => vec![Action::LoadMeetings],
            "model.download" => {
                let name = text(e, "name");
                if e["done"] == true {
                    self.downloads.remove(&name);
                    return vec![Action::LoadModels];
                }
                self.downloads.insert(name, (e["received"].as_u64().unwrap_or(0), e["total"].as_u64().unwrap_or(0)));
                vec![]
            }
            _ => vec![],
        }
    }

    /// The result of an action.
    pub fn done(&mut self, action: &Action, result: Result<Value, String>) -> Vec<Action> {
        let value = match result {
            Ok(v) => v,
            Err(e) => {
                if let Action::Summarize(id) = action {
                    self.summarizing.retain(|s| s != id);
                }
                if let Action::StartRecording(_) = action {
                    self.recording = None;
                }
                self.message = Some(e);
                return vec![];
            }
        };
        match action {
            Action::LoadMeetings => {
                self.meetings = value.as_array().cloned().unwrap_or_default();
                self.clamp();
            }
            Action::SearchTranscripts(q) if *q == self.query => {
                self.hits = value.as_array().cloned().unwrap_or_default();
                self.clamp();
            }
            Action::Open(id) => {
                let same = self.open_id().as_deref() == Some(id.as_str());
                self.open = Some(value);
                if !same {
                    self.scroll = 0;
                }
                if self.screen() != Screen::Recording {
                    self.screen = Some(Screen::Meeting);
                }
            }
            Action::RecordingStatus => {
                let state = text(&value, "state");
                if !matches!(state.as_str(), "" | "idle") {
                    let rec = self.recording.get_or_insert_with(Default::default);
                    rec.meeting_id = text(&value, "meetingId");
                    rec.state = state;
                    rec.elapsed_ms = value["elapsedMs"].as_f64().unwrap_or(0.0);
                }
            }
            Action::StartRecording(_) => {
                self.recording = Some(Recording { meeting_id: text(&value, "meetingId"), state: "recording".into(), ..Default::default() });
                self.screen = Some(Screen::Recording);
            }
            Action::StopRecording => {
                let id = text(&value, "meetingId");
                self.recording = None;
                self.screen = Some(Screen::Meeting);
                if value["unsavedChunks"].as_u64().unwrap_or(0) > 0 {
                    self.message = Some("Some audio could not be saved; the recording has gaps.".into());
                }
                return vec![Action::Open(id), Action::LoadMeetings];
            }
            Action::Transcribe(id) => {
                self.jobs.entry(id.clone()).or_insert(Job { stage: "queued".into(), percent: None });
            }
            Action::Summarize(id) => {
                self.summarizing.retain(|s| s != id);
                self.message = Some("Summary saved.".into());
                if self.open_id().as_deref() == Some(id.as_str()) {
                    return vec![Action::Open(id.clone())];
                }
            }
            Action::Rename(id, _) => {
                return if self.open_id().as_deref() == Some(id.as_str()) { vec![Action::Open(id.clone())] } else { vec![Action::LoadMeetings] };
            }
            Action::Delete(_) => {
                self.message = Some("Deleted.".into());
                return vec![Action::LoadMeetings];
            }
            Action::Export(_) => self.message = Some(format!("Saved {}", value.as_str().unwrap_or_default())),
            Action::LoadModels => {
                let mut models = value["models"].as_array().cloned().unwrap_or_default();
                // Installed first (stable: the catalogue order within each group).
                models.sort_by_key(|m| m["installed"] != true);
                self.models = models;
                self.model_status = value["status"].clone();
                self.model_selected = self.model_selected.min(self.models.len().saturating_sub(1));
            }
            Action::Download(name) => {
                self.downloads.remove(name);
                self.message = Some(format!("Downloaded {name}."));
                return vec![Action::LoadModels];
            }
            Action::UseModel(name) => {
                self.message = Some(format!("Transcribing with {name} from now on."));
                return vec![Action::LoadModels];
            }
            _ => {}
        }
        vec![]
    }
}

pub fn model_name(m: &Value) -> String {
    m.get("name").and_then(Value::as_str).or(m.as_str()).unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meetings() -> Value {
        json!([
            { "id": "m1", "title": "Weekly sync", "transcriptionStatus": "completed", "createdAt": 0, "durationMs": 60000 },
            { "id": "m2", "title": "Design review", "transcriptionStatus": "not_started", "createdAt": 0, "durationMs": 1000 },
            { "id": "m3", "title": "Retro", "transcriptionStatus": "failed", "createdAt": 0 },
        ])
    }

    fn loaded() -> App {
        let (mut app, first) = App::new();
        assert_eq!(first, vec![Action::LoadMeetings, Action::RecordingStatus]);
        app.done(&Action::LoadMeetings, Ok(meetings()));
        app
    }

    #[test]
    fn tabs_and_search_filter_the_list() {
        let mut app = loaded();
        assert_eq!(app.visible().len(), 3);
        app.key(Key::Tab);
        assert_eq!(app.visible().len(), 1); // not transcribed
        app.key(Key::Tab);
        assert_eq!(text(app.visible()[0], "id"), "m1");
        app.key(Key::Tab);
        app.key(Key::Tab);
        assert_eq!(app.filter(), Filter::All);
        app.key(Key::Char('/'));
        for c in "design".chars() {
            app.key(Key::Char(c));
        }
        assert_eq!(app.visible().len(), 1);
        assert_eq!(app.key(Key::Enter), vec![Action::SearchTranscripts("design".into())]);
        // A transcript hit shows its meeting too.
        app.done(&Action::SearchTranscripts("design".into()), Ok(json!([{ "meetingId": "m3", "text": "the design" }])));
        assert_eq!(app.visible().len(), 2);
        app.key(Key::Esc);
        assert_eq!(app.visible().len(), 3);
    }

    #[test]
    fn record_stop_then_transcribe() {
        let mut app = loaded();
        app.key(Key::Char('n'));
        assert_eq!(app.prompt, Some(Prompt::NewRecording));
        assert_eq!(app.key(Key::Char('b')), vec![Action::StartRecording("dual")]);
        app.done(&Action::StartRecording("dual"), Ok(json!({ "meetingId": "m9" })));
        assert_eq!(app.screen(), Screen::Recording);
        app.event(&json!({ "type": "recording.levels", "meetingId": "m9", "state": "recording", "elapsedMs": 4200, "levels": [-12.0, -40.0] }));
        assert_eq!(app.recording.as_ref().unwrap().levels, vec![-12.0, -40.0]);
        assert_eq!(app.key(Key::Char('p')), vec![Action::Pause]);
        app.event(&json!({ "type": "recording.levels", "meetingId": "m9", "state": "paused", "elapsedMs": 4300, "levels": [] }));
        assert_eq!(app.key(Key::Char('p')), vec![Action::Resume]);
        assert_eq!(app.key(Key::Char('x')), vec![Action::StopRecording]);
        let next = app.done(&Action::StopRecording, Ok(json!({ "meetingId": "m9", "durationMs": 4300 })));
        assert_eq!(next, vec![Action::Open("m9".into()), Action::LoadMeetings]);
        app.done(&Action::Open("m9".into()), Ok(json!({ "meeting": { "id": "m9", "transcriptionStatus": "not_started" }, "segments": [] })));
        assert_eq!(app.screen(), Screen::Meeting);
        app.key(Key::Char('s'));
        assert_eq!(app.message.as_deref(), Some("Transcribe it first (t)."));
        assert_eq!(app.key(Key::Char('t')), vec![Action::Transcribe("m9".into())]);
        app.done(&Action::Transcribe("m9".into()), Ok(json!({})));
        app.event(&json!({ "type": "job.progress", "job": "transcription", "meetingId": "m9", "stage": "transcribing", "percent": 40 }));
        assert_eq!(app.key(Key::Char('t')), vec![]);
        let reload = app.event(&json!({ "type": "job.progress", "job": "transcription", "meetingId": "m9", "stage": "done" }));
        assert_eq!(reload, vec![Action::Open("m9".into())]);
    }

    #[test]
    fn a_recording_stopped_elsewhere_opens_the_meeting() {
        let mut app = loaded();
        app.done(&Action::RecordingStatus, Ok(json!({ "state": "recording", "meetingId": "m5", "elapsedMs": 1000 })));
        app.key(Key::Char('n'));
        assert_eq!(app.screen(), Screen::Recording);
        let next = app.event(&json!({ "type": "recording.state", "meetingId": "m5", "state": "stopped" }));
        assert_eq!(next, vec![Action::Open("m5".into()), Action::LoadMeetings]);
        assert!(app.recording.is_none());
    }

    #[test]
    fn delete_asks_first() {
        let mut app = loaded();
        app.key(Key::Char('d'));
        assert_eq!(app.key(Key::Char('n')), vec![]);
        app.key(Key::Char('d'));
        assert_eq!(app.key(Key::Char('y')), vec![Action::Delete("m1".into())]);
    }

    #[test]
    fn errors_show_and_free_the_action() {
        let mut app = loaded();
        app.done(&Action::Open("m1".into()), Ok(json!({ "meeting": { "id": "m1", "transcriptionStatus": "completed" }, "segments": [] })));
        assert_eq!(app.key(Key::Char('s')), vec![Action::Summarize("m1".into())]);
        assert_eq!(app.key(Key::Char('s')), vec![]);
        app.done(&Action::Summarize("m1".into()), Err("AI assistant not set up".into()));
        assert_eq!(app.message.as_deref(), Some("AI assistant not set up"));
        assert_eq!(app.key(Key::Char('s')), vec![Action::Summarize("m1".into())]);
    }

    #[test]
    fn models_download_and_use() {
        let mut app = loaded();
        assert_eq!(app.key(Key::Char('m')), vec![Action::LoadModels]);
        app.done(
            &Action::LoadModels,
            Ok(json!({ "models": [{ "name": "tiny", "installed": false }, { "name": "base", "installed": true }, { "name": "small", "installed": true }], "status": { "recommendedModel": "large-v3-turbo-q5_0" } })),
        );
        assert_eq!(model_name(&app.models[0]), "base");
        app.key(Key::Down);
        assert_eq!(app.key(Key::Enter), vec![Action::UseModel("small".into())]);
        app.key(Key::Down);
        assert_eq!(app.key(Key::Enter), vec![]);
        assert_eq!(app.prompt, Some(Prompt::DownloadModel("tiny".into())));
        app.key(Key::Esc);
        app.key(Key::Char('d'));
        assert_eq!(app.prompt, Some(Prompt::DownloadModel("large-v3-turbo-q5_0".into())));
        assert_eq!(app.key(Key::Enter), vec![Action::Download("large-v3-turbo-q5_0".into())]);
        app.event(&json!({ "type": "model.download", "name": "large-v3-turbo-q5_0", "received": 10, "total": 100, "done": false }));
        assert_eq!(app.downloads["large-v3-turbo-q5_0"], (10, 100));
    }
}
