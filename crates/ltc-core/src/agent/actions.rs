//! What an agent's [`Call`] does, for any agent: the same checked store the app
//! uses, the limits of one reply and the words of the chat's lines.
//!
//! Two kinds of "no": a call that does not fit ends the reply and nothing runs;
//! a call that fits but cannot be done answers why, changes nothing and lets the
//! reply go on, up to three times.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Call, Reaction};
use crate::look::store::{Fail, Line, Looks};
use crate::look::Refusal;

/// Per reply.
const MAX_ACTIONS: u32 = 10;
const MAX_CHANGES: u32 = 5;
const MAX_SAVES: u32 = 1;
const MAX_REFUSALS: u32 = 3;
/// How many words a line names before "and N more".
const WORDS: usize = 4;

const OFF: &str = "Look changes are not allowed. You can allow them in Settings, Chat.";
const TOO_MANY: &str = "The reply was stopped: one reply can do at most 10 actions, of these at most 5 look changes and 1 saved look.";
const TOO_MANY_REFUSALS: &str = "The reply was stopped after 3 actions that could not be done.";

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    Done,
    Refused,
    Off,
    Failed,
    /// Taken back since. Never stored: told from the look's history.
    Undone,
}

/// One line of the chat, as stored with the reply and as sent to the app.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Action {
    id: String,
    at: u64,
    group: String,
    name: String,
    status: Status,
    text: String,
    #[serde(default)]
    undoable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<u64>,
}

impl Action {
    pub fn new(id: String, at: u64, note: Note) -> Self {
        let Note { name, status, text, change } = note;
        Self { id, at, group: "look".into(), name: name.into(), status, text, undoable: false, change }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_change(&self) -> bool {
        self.change.is_some()
    }

    /// As the app shows it now. `marks` = [`Looks::marks`]: only the newest
    /// change can be undone.
    pub fn now(&self, marks: &(Option<u64>, Vec<u64>)) -> Self {
        let mut action = self.clone();
        let (newest, undone) = marks;
        if let Some(change) = action.change.filter(|_| action.status == Status::Done) {
            if undone.contains(&change) {
                action.status = Status::Undone;
                action.text = format!("{}. Undone.", action.text);
            } else {
                action.undoable = *newest == Some(change);
            }
        }
        action
    }
}

/// What the chat shows about a call.
#[derive(Debug, PartialEq)]
pub(super) struct Note {
    pub name: &'static str,
    pub status: Status,
    pub text: String,
    /// The number of the look change, for Undo.
    pub change: Option<u64>,
}

pub(super) struct Outcome {
    pub reaction: Reaction,
    pub note: Option<Note>,
    /// Something was stored: the look's new `rev`.
    pub rev: Option<u64>,
    /// Earlier lines whose Undo may have moved.
    pub touched: Vec<Line>,
}

/// The count of one reply.
#[derive(Default)]
pub(super) struct Gate {
    actions: u32,
    changes: u32,
    saves: u32,
    refusals: u32,
    /// The reply has its line about look changes being off.
    told_off: bool,
}

fn changed(words: &[&str]) -> String {
    let mut text = format!("Look changed: {}", words.iter().take(WORDS).copied().collect::<Vec<_>>().join(", "));
    if words.len() > WORDS {
        text.push_str(&format!(" and {} more", words.len() - WORDS));
    }
    text
}

impl Gate {
    /// `allowed` = the user allows look changes, asked right now. `line` is the
    /// chat line a change belongs to.
    pub fn run(&mut self, looks: &Looks, call: Call, allowed: bool, line: Line) -> Outcome {
        if let Call::Unavailable { why } = call {
            let note = Note { name: "unavailable", status: Status::Failed, text: why.into(), change: None };
            let reaction = Reaction::Answer { data: Value::Null, refused: true };
            return Outcome { reaction, note: Some(note), rev: None, touched: Vec::new() };
        }
        let (name, not) = match &call {
            Call::Get => ("get", "Look not read"),
            Call::List => ("list", "Look not read"),
            Call::Set { .. } => ("set", "Look not changed"),
            Call::Use { .. } => ("use", "Look not changed"),
            Call::Save { .. } => ("save", "Look not saved"),
            Call::Unavailable { .. } => unreachable!("answered above"),
        };
        let mut out = Outcome { reaction: Reaction::NotOurs, note: None, rev: None, touched: Vec::new() };
        self.actions += 1;
        let over = self.actions > MAX_ACTIONS
            || (matches!(name, "set" | "use") && self.changes >= MAX_CHANGES)
            || (name == "save" && self.saves >= MAX_SAVES);
        if over {
            out.reaction = Reaction::Stop(TOO_MANY.into());
            return out;
        }
        let note = |status, text, change| Some(Note { name, status, text, change });
        let done = if !allowed {
            if !std::mem::replace(&mut self.told_off, true) {
                out.note = note(Status::Off, OFF.into(), None);
            }
            Err(json!({ "error": "off", "reason": "The user has not allowed look changes. Nothing was read or changed." }))
        } else {
            let before = looks.rev();
            let done: Result<Value, Fail> = match call {
                Call::Unavailable { .. } => unreachable!("answered above"),
                Call::Get => Ok(looks.get()),
                Call::List => Ok(looks.list()),
                Call::Set { changes, partial } => looks.set(&changes, partial, Some(line)).map(|done| self.look(&mut out, name, done)),
                Call::Use { id } => looks.use_look(&id, Some(line)).map(|(done, _)| self.look(&mut out, name, done)),
                Call::Save { name: wanted } => looks.save(&wanted, false).map(|saved| {
                    self.saves += 1;
                    let text = format!("Look saved as \"{}\".", saved["name"].as_str().unwrap_or_default());
                    out.note = note(Status::Done, text, None);
                    json!({ "ok": true, "id": saved["id"], "name": saved["name"] })
                }),
            };
            let after = looks.rev();
            out.rev = after.filter(|_| before.is_some() && after != before);
            match done {
                Ok(data) => Ok(data),
                Err(Fail::Refused(Refusal::Shape(_))) => return out,
                Err(Fail::Refused(why)) => {
                    out.note = note(Status::Refused, why.sentence(), None);
                    Err(why.data())
                }
                Err(Fail::No(why)) => {
                    out.note = note(Status::Refused, format!("{not}. {why}"), None);
                    Err(json!({ "error": "refused", "reason": why }))
                }
                Err(Fail::Io(why)) => {
                    out.note = note(Status::Failed, format!("{not}. {why}"), None);
                    Err(json!({ "error": "failed", "reason": why }))
                }
            }
        };
        out.reaction = match done {
            Ok(data) => Reaction::Answer { data, refused: false },
            Err(data) => {
                self.refusals += 1;
                if self.refusals >= MAX_REFUSALS {
                    Reaction::Stop(TOO_MANY_REFUSALS.into())
                } else {
                    Reaction::Answer { data, refused: true }
                }
            }
        };
        out
    }

    /// A set or use that went through.
    fn look(&mut self, out: &mut Outcome, name: &'static str, done: crate::look::store::Done) -> Value {
        if !done.changed.is_empty() {
            self.changes += 1;
            out.note = Some(Note { name, status: Status::Done, text: changed(&done.changed), change: done.change });
        }
        out.touched = done.touched;
        json!({ "ok": true, "changed": done.changed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Reply {
        _dir: tempfile::TempDir,
        looks: Looks,
        gate: Gate,
    }

    impl Reply {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let looks = Looks { dir: dir.path().to_path_buf(), key: [1; 32] };
            Self { _dir: dir, looks, gate: Gate::default() }
        }

        fn run_as(&mut self, call: Call, allowed: bool) -> Outcome {
            let line = Line { chat_id: "c".into(), message_id: "m".into(), action_id: "a".into() };
            self.gate.run(&self.looks, call, allowed, line)
        }

        fn run(&mut self, call: Call) -> Outcome {
            self.run_as(call, true)
        }

        fn look(&self) -> Value {
            self.looks.get()["look"].clone()
        }
    }

    fn set(changes: Value) -> Call {
        Call::Set { changes, partial: true }
    }

    fn save(name: &str) -> Call {
        Call::Save { name: name.into() }
    }

    fn refused(out: &Outcome) -> bool {
        matches!(out.reaction, Reaction::Answer { refused: true, .. })
    }

    fn text(out: &Outcome) -> &str {
        &out.note.as_ref().expect("a line").text
    }

    #[test]
    fn a_change_is_made_and_named_from_what_really_changed() {
        let mut reply = Reply::new();
        let out = reply.run(set(json!({ "base": "dark", "corners": 8, "frame": 2 })));
        assert_eq!(text(&out), "Look changed: dark, corners");
        let note = out.note.unwrap();
        assert_eq!((note.name, note.status), ("set", Status::Done));
        assert_eq!((out.rev, note.change), (note.change, out.rev));
        assert!(matches!(out.reaction, Reaction::Answer { refused: false, .. }));
        // Nothing changes: an answer, no line, nothing stored.
        let same = reply.run(set(json!({ "corners": 8 })));
        assert!(same.note.is_none() && same.rev.is_none() && !refused(&same));
        assert_eq!(changed(&["dark", "colours", "corners", "shadow", "dots", "fonts"]), "Look changed: dark, colours, corners, shadow and 2 more");
        // Using and saving, and reading without a line.
        assert_eq!(text(&reply.run(save("Company"))), "Look saved as \"Company\".");
        assert!(text(&reply.run(Call::Use { id: "standard".into() })).starts_with("Look changed: light"));
        for call in [Call::Get, Call::List] {
            let out = reply.run(call);
            assert!(out.note.is_none() && out.rev.is_none() && !refused(&out));
        }
    }

    #[test]
    fn a_call_that_cannot_be_done_says_why_and_changes_nothing() {
        for (call, line) in [
            (set(json!({ "corners": 21 })), "Look not changed: corners can be 0 to 20."),
            (set(json!({ "corners": 3, "base": "blue" })), "Look not changed: the look can be light or dark."),
            (set(json!({ "colors": { "page": "red" } })), "Look not changed: that is not a colour the app can use."),
            (set(json!({ "shadow": { "depth": 5 } })), "Look not changed: shadow can be 0 to 2."),
            (set(json!({ "frame": 9 })), "Look not changed: frames can be 1 to 4."),
            (set(json!({ "fonts": { "text": "x" } })), "Look not changed: the app does not have that font."),
            (Call::Use { id: "nope".into() }, "Look not changed: there is no such look."),
            (save("Night"), "Look not saved. Night is a ready-made look. Choose another name."),
        ] {
            let mut reply = Reply::new();
            let before = reply.look();
            let out = reply.run(call);
            assert_eq!(text(&out), line);
            assert!(refused(&out) && out.rev.is_none());
            assert_eq!(out.note.unwrap().status, Status::Refused);
            assert_eq!(reply.look(), before);
        }
        let mut reply = Reply::new();
        let before = reply.look();
        let out = reply.run(set(json!({ "colors": { "text": "#ffffff", "surface": "#ffff00" } })));
        assert!(refused(&out) && text(&out).starts_with("Look not changed: the text on the page would be too hard to read."), "{}", text(&out));
        assert_eq!(reply.look(), before);
        // Switched off: no data, nothing changed.
        for call in [Call::Get, Call::List, set(json!({ "corners": 3 }))] {
            let mut reply = Reply::new();
            let out = reply.run_as(call, false);
            let Reaction::Answer { data, refused: true } = &out.reaction else { panic!("{:?}", out.reaction) };
            assert_eq!(data["error"], "off");
            assert!(data.get("look").is_none());
            assert_eq!(out.note.unwrap().status, Status::Off);
            assert_eq!(reply.look(), before);
        }
    }

    #[test]
    fn the_line_is_plain_and_the_agent_hears_the_exact_words() {
        for (call, reason) in [
            (set(json!({ "shadow": { "depth": 5 } })), "shadow.depth can be 0 to 2"),
            (set(json!({ "colors": { "onBar": "red" } })), "onBar must be a colour like #1a2b3c"),
            (Call::Use { id: "nope".into() }, "there is no look with that id"),
        ] {
            let out = Reply::new().run(call);
            let Reaction::Answer { data, .. } = &out.reaction else { panic!("{:?}", out.reaction) };
            assert_eq!(data["reason"], reason);
            assert!(!text(&out).contains("shadow.depth") && !text(&out).contains("onBar") && !text(&out).contains(" id"), "{}", text(&out));
        }
        let out = Reply::new().run(set(json!({ "colors": { "button": "#ffffff" } })));
        assert_eq!(text(&out), "Look not changed: the text on the buttons would be too hard to read.");
        let Reaction::Answer { data, .. } = &out.reaction else { panic!("{:?}", out.reaction) };
        assert_eq!((&data["pairs"][0]["on"], &data["pairs"][0]["ratio"]), (&json!("button"), &json!(1.0)));
    }

    #[test]
    fn a_reply_says_once_that_look_changes_are_off() {
        let mut reply = Reply::new();
        let lines: Vec<_> = [Call::Get, Call::List].map(|call| reply.run_as(call, false)).into_iter().filter_map(|out| out.note).collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Look changes are not allowed. You can allow them in Settings, Chat.");
    }

    #[test]
    fn a_wrong_shape_ends_the_reply_and_nothing_runs() {
        for changes in [
            json!({ "cursor": 1 }),
            json!({ "corners": "8" }),
            json!({ "colors": { "nope": "#000000" } }),
            json!({ "corners": 8, "colors": "red" }),
        ] {
            let mut reply = Reply::new();
            let before = reply.look();
            let out = reply.run(set(changes.clone()));
            assert_eq!((out.reaction, out.note, out.rev), (Reaction::NotOurs, None, None), "{changes}");
            assert_eq!(reply.looks.get()["look"], before);
        }
    }

    #[test]
    fn the_third_refusal_ends_the_reply() {
        let mut reply = Reply::new();
        for _ in 0..2 {
            assert!(refused(&reply.run(set(json!({ "corners": 21 })))));
        }
        let third = reply.run(set(json!({ "corners": 21 })));
        assert_eq!(third.reaction, Reaction::Stop(TOO_MANY_REFUSALS.into()));
        assert!(third.note.is_some());
    }

    #[test]
    fn one_reply_has_at_most_ten_actions_five_changes_and_one_save() {
        let stop = Reaction::Stop(TOO_MANY.into());
        let mut reply = Reply::new();
        for _ in 0..10 {
            assert_ne!(reply.run(Call::Get).reaction, stop);
        }
        assert_eq!(reply.run(Call::Get).reaction, stop);

        let mut reply = Reply::new();
        for i in 1..=5 {
            assert_ne!(reply.run(set(json!({ "corners": i }))).reaction, stop);
        }
        assert_ne!(reply.run(Call::Get).reaction, stop);
        for call in [set(json!({ "corners": 9 })), Call::Use { id: "night".into() }] {
            assert_eq!(reply.run(call).reaction, stop);
            assert_eq!(reply.look()["corners"], 5);
        }

        let mut reply = Reply::new();
        assert_ne!(reply.run(save("One")).reaction, stop);
        assert_eq!(reply.run(save("Two")).reaction, stop);
        assert!(!reply.looks.list().to_string().contains("Two"));
    }
}
