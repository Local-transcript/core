//! Drawing. Follows the app's look where a terminal can: black title bars
//! with caps titles, one hot accent (the brand pink), square corners.
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use serde_json::Value;

use super::app::{model_name, text, App, Filter, Prompt, Screen};
use crate::output::{clock, date};

const BRAND: Color = Color::Rgb(255, 95, 162);

/// A framed window: black title bar with the title in caps.
fn window(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(format!(" {} ", title.to_uppercase()), Style::new().fg(Color::White).bg(Color::Black).add_modifier(Modifier::BOLD)))
}

pub fn draw(f: &mut Frame, app: &App) {
    let [top, main, bottom] = Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
    header(f, top, app);
    match app.screen() {
        Screen::List => list(f, main, app),
        Screen::Meeting => meeting(f, main, app),
        Screen::Recording => recording(f, main, app),
        Screen::Models => models(f, main, app),
    }
    footer(f, bottom, app);
}

fn header(f: &mut Frame, area: Rect, app: &App) {
    let mut spans = vec![Span::styled(" LOCAL TRANSCRIBE ", Style::new().fg(Color::Black).bg(BRAND).add_modifier(Modifier::BOLD))];
    if let Some(rec) = &app.recording {
        let label = if rec.state == "paused" { "PAUSED" } else { "● REC" };
        spans.push(Span::raw("  "));
        spans.push(Span::styled(format!("{label} {}", clock(rec.elapsed_ms)), Style::new().fg(BRAND).add_modifier(Modifier::BOLD)));
    }
    let running = app.jobs.values().filter(|j| !matches!(j.stage.as_str(), "done" | "failed" | "cancelled")).count();
    if running > 0 {
        spans.push(Span::raw(format!("  transcribing {running}")));
    }
    if !app.summarizing.is_empty() {
        spans.push(Span::raw(format!("  summarizing {}", app.summarizing.len())));
    }
    f.render_widget(Line::from(spans), area);
}

fn footer(f: &mut Frame, area: Rect, app: &App) {
    let line = match &app.prompt {
        Some(Prompt::Search(q)) => Line::from(vec![Span::styled("Search: ", Style::new().bold()), Span::raw(q.clone()), Span::raw("▏  Enter also searches transcripts · Esc")]),
        Some(Prompt::NewRecording) => Line::from("Record: s microphone · d device sound · b both (mixed) · Esc"),
        Some(Prompt::ConfirmDelete(_)) => Line::from(Span::styled("Delete this meeting and all its audio? y / n", Style::new().fg(BRAND).bold())),
        Some(Prompt::Rename(_, t)) => Line::from(vec![Span::styled("Title: ", Style::new().bold()), Span::raw(t.clone()), Span::raw("▏  Enter saves · Esc")]),
        Some(Prompt::DownloadModel(n)) => Line::from(vec![Span::styled("Download model: ", Style::new().bold()), Span::raw(n.clone()), Span::raw("▏  Enter · Esc")]),
        None => match &app.message {
            Some(m) => Line::from(Span::styled(m.clone(), Style::new().fg(BRAND))),
            None => Line::from(Span::styled(help(app.screen()), Style::new().dim())),
        },
    };
    f.render_widget(line, area);
}

fn help(screen: Screen) -> &'static str {
    match screen {
        Screen::List => "↑↓ move · Enter open · / search · Tab filter · n record · d delete · m models · g refresh · q quit",
        Screen::Meeting => "↑↓ scroll · t transcribe · c cancel · s summarize · e export · r rename · d delete · Esc back",
        Screen::Recording => "p pause/resume · x stop & save · Esc leave (keeps recording)",
        Screen::Models => "↑↓ move · Enter use (or download) · d download the recommended · Esc back",
    }
}

fn status_label(app: &App, m: &Value) -> String {
    let id = text(m, "id");
    if let Some(job) = app.jobs.get(&id).filter(|j| !matches!(j.stage.as_str(), "done" | "failed" | "cancelled")) {
        return match job.percent {
            Some(p) => format!("{} {p:.0}%", job.stage),
            None => job.stage.clone(),
        };
    }
    match m["transcriptionStatus"].as_str().unwrap_or("not_started") {
        "completed" => "transcribed".into(),
        "failed" => "failed".into(),
        "processing" => "transcribing".into(),
        _ => "not transcribed".into(),
    }
}

fn list(f: &mut Frame, area: Rect, app: &App) {
    let [tabs, table] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    let mut spans = Vec::new();
    for filter in Filter::ALL {
        let n = app.meetings.iter().filter(|m| filter.keeps(m)).count();
        let label = format!(" {} {n} ", filter.label());
        spans.push(if filter == app.filter() { Span::styled(label, Style::new().fg(Color::White).bg(Color::Black).bold()) } else { Span::raw(label) });
        spans.push(Span::raw(" "));
    }
    if !app.query.is_empty() {
        spans.push(Span::styled(format!("  search: {}", app.query), Style::new().fg(BRAND)));
    }
    f.render_widget(Line::from(spans), tabs);

    let visible = app.visible();
    let block = window("Meetings");
    if visible.is_empty() {
        let msg = if app.meetings.is_empty() { "No meetings yet. n records one." } else { "Nothing matches." };
        f.render_widget(Paragraph::new(msg).block(block), table);
        return;
    }
    let rows: Vec<Row> = visible
        .iter()
        .map(|m| {
            Row::new(vec![
                m["createdAt"].as_i64().map(date).unwrap_or_default(),
                m["durationMs"].as_f64().map(clock).unwrap_or_default(),
                status_label(app, m),
                text(m, "title"),
            ])
        })
        .collect();
    let widths = [Constraint::Length(20), Constraint::Length(9), Constraint::Length(18), Constraint::Min(10)];
    let t = Table::new(rows, widths)
        .header(Row::new(vec!["DATE", "LENGTH", "STATUS", "TITLE"]).style(Style::new().bold()))
        .row_highlight_style(Style::new().fg(Color::Black).bg(BRAND))
        .block(block);
    let mut state = TableState::default().with_selected(Some(app.selected));
    f.render_stateful_widget(t, table, &mut state);
}

fn meeting(f: &mut Frame, area: Rect, app: &App) {
    let Some(open) = &app.open else {
        f.render_widget(Paragraph::new("Loading…").block(window("Meeting")), area);
        return;
    };
    let m = &open["meeting"];
    let id = text(m, "id");
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::raw(m["createdAt"].as_i64().map(date).unwrap_or_default()),
            Span::raw(" · "),
            Span::raw(m["durationMs"].as_f64().map(clock).unwrap_or_default()),
            Span::raw(" · "),
            Span::styled(status_label(app, m), Style::new().bold()),
        ]),
    ];
    if let Some(err) = m["transcriptionError"].as_str().filter(|_| m["transcriptionStatus"] == "failed") {
        lines.push(Line::from(Span::styled(format!("Reason: {err}. Your original recording is still safe."), Style::new().fg(BRAND))));
    }
    if app.summarizing.contains(&id) {
        lines.push(Line::from(Span::styled("Summarizing…", Style::new().fg(BRAND))));
    }
    if let Some(summary) = m.get("summary").filter(|s| s.is_object()) {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled("TL;DR", Style::new().bold())));
        lines.push(Line::raw(text(summary, "text")));
        for (title, key) in [("Key points", "keyPoints"), ("Decisions", "decisions"), ("Action items", "actionItems")] {
            let items: Vec<String> = summary[key].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
            if !items.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(title, Style::new().bold())));
                lines.extend(items.into_iter().map(|i| Line::raw(format!("• {i}"))));
            }
        }
    }
    let segments = open["segments"].as_array().cloned().unwrap_or_default();
    lines.push(Line::raw(""));
    if segments.is_empty() {
        let note = match m["transcriptionStatus"].as_str() {
            Some("completed") => "Transcribed: no speech was found in the recording.",
            Some("processing") => "Transcribing…",
            _ => "No transcript yet. t transcribes it.",
        };
        lines.push(Line::from(Span::styled(note, Style::new().dim())));
    } else {
        lines.push(Line::from(Span::styled("Transcript", Style::new().bold())));
        for seg in &segments {
            let speaker = text(seg, "speaker");
            let mut spans = vec![Span::styled(format!("[{}] ", clock(seg["startMs"].as_f64().unwrap_or(0.0))), Style::new().dim())];
            if !speaker.is_empty() {
                spans.push(Span::styled(format!("{speaker}: "), Style::new().bold()));
            }
            spans.push(Span::raw(text(seg, "text").trim().to_string()));
            lines.push(Line::from(spans));
        }
    }
    let title = text(m, "title");
    let p = Paragraph::new(lines).block(window(if title.is_empty() { "Meeting" } else { &title })).wrap(Wrap { trim: false }).scroll((app.scroll, 0));
    f.render_widget(p, area);
}

/// dBFS → 0..1 for the level meters.
pub fn level_ratio(db: f64) -> f64 {
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

fn recording(f: &mut Frame, area: Rect, app: &App) {
    let block = window("Recording room");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(rec) = &app.recording else {
        f.render_widget(Paragraph::new("Not recording."), inner);
        return;
    };
    let n = rec.levels.len().max(1) as u16;
    let mut constraints = vec![Constraint::Length(2)];
    constraints.extend((0..n).map(|_| Constraint::Length(1)));
    constraints.push(Constraint::Length(1));
    constraints.push(Constraint::Min(0));
    let rows = Layout::vertical(constraints).split(inner);
    let state = match rec.state.as_str() {
        "paused" => "PAUSED",
        "error" => "ERROR",
        _ => "● RECORDING",
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(format!("{state}  "), Style::new().fg(BRAND).bold()),
            Span::styled(clock(rec.elapsed_ms), Style::new().bold()),
            Span::raw(format!("   {}", rec.meeting_id)),
        ])),
        rows[0],
    );
    let names = if rec.levels.len() == 2 { ["Mic", "Device"].as_slice() } else { ["Input"].as_slice() };
    for (i, db) in rec.levels.iter().enumerate() {
        let gauge = Gauge::default()
            .gauge_style(Style::new().fg(BRAND).bg(Color::Black))
            .ratio(level_ratio(*db))
            .label(format!("{} {db:.0} dB", names.get(i).copied().unwrap_or("Input")));
        f.render_widget(gauge, rows[1 + i]);
    }
    let note = match (&rec.error, rec.unsaved_chunks) {
        (Some(e), _) => Line::from(Span::styled(e.clone(), Style::new().fg(BRAND))),
        (None, n) if n > 0 => Line::from(Span::styled(format!("{n} chunks not saved yet"), Style::new().fg(BRAND))),
        _ => Line::from(Span::styled("Your recording stays on this device.", Style::new().dim())),
    };
    f.render_widget(Paragraph::new(note), rows[1 + n as usize]);
    if !rec.live.is_empty() {
        let last = rows[rows.len() - 1];
        let keep = last.height.saturating_sub(2) as usize;
        let lines: Vec<Line> = rec.live.iter().rev().take(keep).rev().map(|l| Line::raw(l.clone())).collect();
        f.render_widget(Paragraph::new(lines).block(window("Live transcript")).wrap(Wrap { trim: true }), last);
    }
}

fn models(f: &mut Frame, area: Rect, app: &App) {
    let [info, table, downloads] = Layout::vertical([Constraint::Length(2), Constraint::Min(3), Constraint::Length(app.downloads.len() as u16)]).areas(area);
    let status = &app.model_status;
    f.render_widget(
        Paragraph::new(vec![
            Line::from(format!("Engine: {}   Recommended: {}", text(status, "backend"), text(status, "recommendedModel"))),
            Line::from(Span::styled(format!("In use: {}", text(status, "selected")), Style::new().bold())),
        ]),
        info,
    );
    let rows: Vec<Row> = app
        .models
        .iter()
        .map(|m| {
            let name = model_name(m);
            let mark = if name == text(status, "selected") {
                "● in use"
            } else if m["installed"] == true {
                "installed"
            } else if m["recommended"] == true {
                "recommended"
            } else {
                ""
            };
            let style = if m["installed"] == true { Style::new() } else { Style::new().fg(Color::DarkGray) };
            Row::new(vec![name, mark.to_string()]).style(style)
        })
        .collect();
    let t = Table::new(rows, [Constraint::Min(20), Constraint::Length(12)])
        .header(Row::new(vec!["MODEL", ""]).style(Style::new().bold()))
        .row_highlight_style(Style::new().fg(Color::Black).bg(BRAND))
        .block(window("Models"));
    let mut state = TableState::default().with_selected(Some(app.model_selected));
    f.render_stateful_widget(t, table, &mut state);
    let mut names: Vec<_> = app.downloads.iter().collect();
    names.sort();
    for (i, (name, (got, total))) in names.into_iter().enumerate() {
        let ratio = if *total > 0 { *got as f64 / *total as f64 } else { 0.0 };
        let area = Rect { y: downloads.y + i as u16, height: 1, ..downloads };
        f.render_widget(Gauge::default().gauge_style(Style::new().fg(BRAND)).ratio(ratio.clamp(0.0, 1.0)).label(format!("{name} {:.0}%", ratio * 100.0)), area);
    }
}

#[cfg(test)]
mod tests {
    use super::super::app::{Action, Key};
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use serde_json::json;

    fn screen(app: &App) -> String {
        let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn list_recording_and_meeting_screens_render() {
        let (mut app, _) = App::new();
        assert!(screen(&app).contains("No meetings yet. n records one."));
        app.done(&Action::LoadMeetings, Ok(json!([{ "id": "m1", "title": "Weekly sync", "transcriptionStatus": "completed", "createdAt": 1_765_000_000_000i64, "durationMs": 65000 }])));
        let s = screen(&app);
        assert!(s.contains("MEETINGS") && s.contains("Weekly sync") && s.contains("1:05") && s.contains("transcribed"), "{s}");
        assert!(s.contains("All 1") && s.contains("Transcribed 1"), "{s}");

        app.key(Key::Char('n'));
        assert!(screen(&app).contains("s microphone · d device sound · b both"));
        app.key(Key::Char('b'));
        app.done(&Action::StartRecording("dual"), Ok(json!({ "meetingId": "m2" })));
        app.event(&json!({ "type": "recording.levels", "meetingId": "m2", "state": "recording", "elapsedMs": 83000, "levels": [-6.0, -30.0] }));
        app.event(&json!({ "type": "live.segment", "meetingId": "m2", "text": " hello everyone " }));
        let s = screen(&app);
        assert!(s.contains("RECORDING ROOM") && s.contains("1:23") && s.contains("Mic -6 dB") && s.contains("Device -30 dB"), "{s}");
        assert!(s.contains("hello everyone") && s.contains("● REC 1:23"), "{s}");

        app.done(&Action::StopRecording, Ok(json!({ "meetingId": "m2" })));
        app.done(
            &Action::Open("m2".into()),
            Ok(json!({
                "meeting": { "id": "m2", "title": "Planning", "transcriptionStatus": "completed", "durationMs": 83000,
                             "summary": { "text": "We planned.", "keyPoints": ["Ship 0.2"], "actionItems": ["Ana: release notes (Friday)"] } },
                "segments": [{ "startMs": 1000, "text": "Let us plan", "speaker": "Ana" }]
            })),
        );
        let s = screen(&app);
        assert!(s.contains("PLANNING") && s.contains("We planned.") && s.contains("• Ship 0.2") && s.contains("• Ana: release notes (Friday)"), "{s}");
        assert!(s.contains("[0:01] Ana: Let us plan"), "{s}");
    }

    #[test]
    fn progress_and_failures_show() {
        let (mut app, _) = App::new();
        app.done(&Action::LoadMeetings, Ok(json!([{ "id": "m1", "title": "A", "transcriptionStatus": "not_started" }])));
        app.event(&json!({ "type": "job.progress", "job": "transcription", "meetingId": "m1", "stage": "transcribing", "percent": 42 }));
        let s = screen(&app);
        assert!(s.contains("transcribing 42%") && s.contains("transcribing 1"), "{s}");
        app.event(&json!({ "type": "job.progress", "job": "transcription", "meetingId": "m1", "stage": "failed", "error": "no model" }));
        assert!(screen(&app).contains("Transcription failed: no model"));
    }

    #[test]
    fn levels_map_to_meters() {
        assert_eq!(level_ratio(-120.0), 0.0);
        assert_eq!(level_ratio(0.0), 1.0);
        assert_eq!(level_ratio(-30.0), 0.5);
    }
}
