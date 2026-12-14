//! `ltc tui`: an interactive terminal UI on the core, a client like the app.
//! Meetings list (search, status tabs), recording room (levels, pause/stop,
//! live transcript), meeting view (transcript, summary; transcribe,
//! summarize, export, rename, delete) and models (download with progress,
//! pick the one in use). The core keeps working when the TUI quits.
mod app;
mod view;

use std::sync::Arc;
use std::time::Duration;

use ltc_protocol::client::Client;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::CliError;
use app::{Action, App, Key};

enum Msg {
    Key(Key),
    Resize,
    Core(Value),
    Done(Action, Result<Value, String>),
    CoreGone,
}

fn key_of(code: KeyCode, mods: KeyModifiers) -> Option<Key> {
    Some(match code {
        KeyCode::Char(c) if mods.contains(KeyModifiers::CONTROL) => Key::Ctrl(c),
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Tab => Key::Tab,
        _ => return None,
    })
}

/// Runs one action against the core. Long calls (summaries, downloads) run
/// in their own task, so the screen keeps updating.
async fn perform(client: &Client, action: &Action) -> Result<Value, String> {
    let call = |method: &'static str, params: Value| async move { client.call(method, params).await.map_err(|e| e.message) };
    match action {
        Action::LoadMeetings => call("meetings.list", json!({ "limit": 500 })).await,
        Action::SearchTranscripts(q) => call("meetings.search", json!({ "query": q, "limit": 200 })).await,
        Action::Open(id) => call("meetings.get", json!({ "id": id })).await,
        Action::RecordingStatus => call("recording.status", json!({})).await,
        Action::StartRecording(mode) => call("recording.start", json!({ "mode": mode })).await,
        Action::Pause => call("recording.pause", json!({})).await,
        Action::Resume => call("recording.resume", json!({})).await,
        Action::StopRecording => call("recording.stop", json!({})).await,
        Action::Transcribe(id) => call("transcription.start", json!({ "meetingId": id, "wait": false })).await,
        Action::CancelTranscription(id) => call("transcription.cancel", json!({ "meetingId": id })).await,
        Action::Summarize(id) => call("summary.run", json!({ "meetingId": id })).await,
        Action::Rename(id, title) => call("meetings.rename", json!({ "id": id, "title": title })).await,
        Action::Delete(id) => call("meetings.delete", json!({ "id": id })).await,
        Action::Export(id) => {
            let (_, bytes) = client.call_raw("export.meeting", json!({ "meetingId": id, "format": "md" }), None).await.map_err(|e| e.message)?;
            let path = std::env::current_dir().map_err(|e| e.to_string())?.join(format!("{}.md", export_name(id)));
            std::fs::write(&path, bytes.unwrap_or_default()).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
            Ok(json!(path.display().to_string()))
        }
        Action::LoadModels => {
            let models = call("models.list", json!({})).await?;
            let mut status = call("models.status", json!({})).await?;
            let selected = call("settings.get", json!({ "key": "transcription.model" })).await.unwrap_or(Value::Null);
            status["selected"] = selected;
            Ok(json!({ "models": models, "status": status }))
        }
        Action::Download(name) => call("models.download", json!({ "name": name })).await,
        Action::UseModel(name) => call("settings.set", json!({ "key": "transcription.model", "value": name })).await,
    }
}

/// File name for an export: the id, safe for any file system.
fn export_name(id: &str) -> String {
    let safe: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    format!("meeting-{safe}")
}

pub async fn run(client: Client) -> Result<(), CliError> {
    let client = Arc::new(client);
    let events = crate::connect(false).await?;
    let mut core_rx = events.subscribe(&["recording.", "live.segment", "job.progress", "meeting.changed", "model.download"]).await?;
    let (tx, mut rx) = mpsc::channel::<Msg>(256);

    let forward = tx.clone();
    tokio::spawn(async move {
        while let Some(e) = core_rx.recv().await {
            if forward.send(Msg::Core(e)).await.is_err() {
                return;
            }
        }
        let _ = forward.send(Msg::CoreGone).await;
    });
    // Terminal input on its own thread (crossterm's read blocks).
    let keys = tx.clone();
    std::thread::spawn(move || loop {
        if !event::poll(Duration::from_millis(250)).unwrap_or(false) {
            if keys.is_closed() {
                return;
            }
            continue;
        }
        let msg = match event::read() {
            Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => key_of(k.code, k.modifiers).map(Msg::Key),
            Ok(Event::Resize(..)) => Some(Msg::Resize),
            Ok(_) => None,
            Err(_) => return,
        };
        if let Some(msg) = msg {
            if keys.blocking_send(msg).is_err() {
                return;
            }
        }
    });

    let mut terminal = ratatui::init();
    let (mut app, first) = App::new();
    let dispatch = |actions: Vec<Action>| {
        for action in actions {
            let (client, tx) = (Arc::clone(&client), tx.clone());
            tokio::spawn(async move {
                let result = perform(&client, &action).await;
                let _ = tx.send(Msg::Done(action, result)).await;
            });
        }
    };
    dispatch(first);
    let result = loop {
        if let Err(e) = terminal.draw(|f| view::draw(f, &app)) {
            break Err(CliError::Failed(format!("Could not draw: {e}")));
        }
        let Some(msg) = rx.recv().await else { break Ok(()) };
        let actions = match msg {
            Msg::Key(k) => app.key(k),
            Msg::Resize => vec![],
            Msg::Core(e) => app.event(&e),
            Msg::Done(action, result) => app.done(&action, result),
            Msg::CoreGone => break Err(CliError::NoCore("The core stopped.".into())),
        };
        dispatch(actions);
        if app.quit {
            break Ok(());
        }
    };
    ratatui::restore();
    if app.recording.is_some() {
        eprintln!("Still recording in the core: `ltc record stop` saves it (or `ltc tui` to come back).");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_map_and_exports_are_safe_names() {
        assert_eq!(key_of(KeyCode::Char('c'), KeyModifiers::CONTROL), Some(Key::Ctrl('c')));
        assert_eq!(key_of(KeyCode::Char('n'), KeyModifiers::NONE), Some(Key::Char('n')));
        assert_eq!(key_of(KeyCode::F(1), KeyModifiers::NONE), None);
        assert_eq!(export_name("a/b..c"), "meeting-a_b__c");
    }
}
