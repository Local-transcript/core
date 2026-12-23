//! The look in use, its history and the saved looks: `<data>/look.json`, its
//! own file beside the settings, so that `settings.set` cannot write a look
//! past the check. Until something is changed here, the look is the older
//! `appearance` setting converted when read.
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{effective, merged, ready, unreadable, words, Refusal};
use crate::recording::new_id;
use crate::util::{lock, write_atomic};

const HISTORY: usize = 20;
const SAVED: usize = 50;
const NAME_CHARS: usize = 40;
/// How many undone changes are remembered for their lines in chats.
const UNDONE: usize = 200;

static LOCK: Mutex<()> = Mutex::new(());

/// The chat line of an action that changed the look.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Line {
    pub chat_id: String,
    pub message_id: String,
    pub action_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Current {
    look: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    change: u64,
    before: Current,
    line: Option<Line>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Own {
    id: String,
    name: String,
    look: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct File {
    rev: u64,
    current: Option<Current>,
    history: Vec<Entry>,
    undone: Vec<u64>,
    own: Vec<Own>,
}

#[derive(Debug)]
pub(crate) enum Fail {
    Refused(Refusal),
    /// Not a matter of the look's values: the whole sentence.
    No(String),
    Io(String),
}

impl Fail {
    pub fn sentence(&self) -> String {
        match self {
            Fail::Refused(r) => r.sentence(),
            Fail::No(why) | Fail::Io(why) => why.clone(),
        }
    }
}

impl From<Refusal> for Fail {
    fn from(r: Refusal) -> Self {
        Fail::Refused(r)
    }
}

/// What a change did.
#[derive(Debug, Default)]
pub(crate) struct Done {
    pub rev: u64,
    /// The words for what changed; empty = nothing did, and nothing is recorded.
    pub changed: Vec<&'static str>,
    /// The number of this change, for Undo.
    pub change: Option<u64>,
    /// Lines whose `undoable` may be different now.
    pub touched: Vec<Line>,
}

/// Where the looks are.
#[derive(Clone)]
pub(crate) struct Looks {
    pub dir: std::path::PathBuf,
    pub key: [u8; 32],
}

fn path(dir: &Path) -> std::path::PathBuf {
    dir.join("look.json")
}

impl Looks {
    fn load(&self) -> File {
        std::fs::read(path(&self.dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn store(&self, file: &mut File) -> Result<(), Fail> {
        let path = path(&self.dir);
        // A damaged file is kept aside, not overwritten.
        if std::fs::read(&path).is_ok_and(|b| serde_json::from_slice::<File>(&b).is_err()) {
            let _ = std::fs::rename(&path, path.with_extension("json.unreadable"));
        }
        let bytes = serde_json::to_vec(file).map_err(|e| Fail::Io(format!("Could not encode the look: {e}")))?;
        write_atomic(&path, &bytes, Some(0o600)).map_err(Fail::Io)
    }

    /// The stored look, or the one made from `appearance`.
    fn current(&self, file: &File) -> Current {
        file.current.clone().unwrap_or_else(|| {
            let settings = crate::settings::load(&self.dir, &self.key);
            // The app keeps the setting as JSON in a string.
            let raw = match settings.get("appearance") {
                Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_default(),
                other => other.cloned().unwrap_or_default(),
            };
            Current { look: ready::from_appearance(&raw), name: None, id: None }
        })
    }

    /// The look on screen; true when it is the standard one because a newer
    /// version's look cannot be shown readably.
    fn shown(current: &Current) -> (Value, bool) {
        let look = effective(&current.look);
        let newer = current.look["format"].as_u64().is_some_and(|f| f > super::FORMAT);
        if newer && !unreadable(&look).is_empty() {
            (super::standard(), true)
        } else {
            (look, false)
        }
    }

    fn view(&self, file: &File) -> Value {
        let current = self.current(file);
        let (look, fallback) = Self::shown(&current);
        let mut out = json!({ "look": look, "rev": file.rev });
        if let Some(name) = current.name {
            out["name"] = name.into();
        }
        if let Some(id) = current.id {
            out["id"] = id.into();
        }
        if fallback {
            out["fallback"] = true.into();
        }
        out
    }

    pub fn rev(&self) -> u64 {
        let _guard = lock(&LOCK);
        self.load().rev
    }

    pub fn get(&self) -> Value {
        let _guard = lock(&LOCK);
        self.view(&self.load())
    }

    /// Whether `change` is the one Undo would take back, and whether it was.
    pub fn state_of(&self, change: u64) -> (bool, bool) {
        let _guard = lock(&LOCK);
        let file = self.load();
        (file.history.last().is_some_and(|e| e.change == change), file.undone.contains(&change))
    }

    /// Make `next` the look, keeping the one before. No difference, no change.
    fn apply(&self, file: &mut File, next: Current, line: Option<Line>) -> Result<Done, Fail> {
        let before = self.current(file);
        let changed = words(&Self::shown(&before).0, &effective(&next.look));
        if changed.is_empty() {
            // Only its name may be news (using a look that is already on screen).
            if next.id.is_some() && next.id != before.id {
                file.rev += 1;
                file.current = Some(next);
                self.store(file)?;
            }
            return Ok(Done { rev: file.rev, ..Done::default() });
        }
        file.rev += 1;
        let mut touched: Vec<Line> = file.history.last().and_then(|e| e.line.clone()).into_iter().collect();
        touched.extend(line.clone());
        file.history.push(Entry { change: file.rev, before, line });
        let extra = file.history.len().saturating_sub(HISTORY);
        file.history.drain(..extra);
        file.current = Some(next);
        self.store(file)?;
        Ok(Done { rev: file.rev, changed, change: Some(file.rev), touched })
    }

    /// `changes` over the look in use (`partial`) or over the standard one.
    pub fn set(&self, changes: &Value, partial: bool, line: Option<Line>) -> Result<Done, Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load();
        let current = self.current(&file);
        let base = match (partial, Self::shown(&current)) {
            (false, _) => super::standard(),
            (true, (standard, true)) => standard,
            (true, _) => current.look,
        };
        let look = merged(&base, changes)?;
        let pairs = unreadable(&effective(&look));
        if !pairs.is_empty() {
            return Err(Refusal::Unreadable(pairs).into());
        }
        self.apply(&mut file, Current { look, name: None, id: None }, line)
    }

    /// (id, name, ready-made, look): the ready-made looks, then the saved ones.
    fn all(file: &File) -> Vec<(String, String, bool, Value)> {
        let ready = ready::all().into_iter().map(|(id, name, look)| (id.to_string(), name.to_string(), true, look));
        let own = file.own.iter().map(|o| (o.id.clone(), o.name.clone(), false, o.look.clone()));
        ready.chain(own).collect()
    }

    pub fn list(&self) -> Value {
        let _guard = lock(&LOCK);
        let all = Self::all(&self.load());
        Value::Array(
            all.into_iter()
                .map(|(id, name, ready, look)| json!({ "id": id, "name": name, "readyMade": ready, "look": effective(&look) }))
                .collect(),
        )
    }

    pub fn use_look(&self, id: &str, line: Option<Line>) -> Result<(Done, String), Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load();
        let (id, name, ready, look) = Self::all(&file)
            .into_iter()
            .find(|l| l.0 == id)
            .ok_or_else(|| Fail::No("There is no look with that id.".into()))?;
        // The standard look is always there, whatever it scores.
        let pairs = unreadable(&effective(&look));
        if !ready && !pairs.is_empty() {
            return Err(Refusal::Unreadable(pairs).into());
        }
        let done = self.apply(&mut file, Current { look, name: Some(name.clone()), id: Some(id) }, line)?;
        Ok((done, name))
    }

    /// Back to the look before the newest change. `only` refuses when another
    /// change came in between.
    pub fn undo(&self, only: Option<u64>) -> Result<Done, Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load();
        let Some(top) = file.history.last() else { return Err(Fail::No("There is nothing to undo.".into())) };
        if only.is_some_and(|c| c != top.change) {
            return Err(Fail::No("The look was changed again since, so this cannot be undone.".into()));
        }
        let Some(entry) = file.history.pop() else { return Err(Fail::No("There is nothing to undo.".into())) };
        let changed = words(&Self::shown(&self.current(&file)).0, &effective(&entry.before.look));
        file.rev += 1;
        file.undone.push(entry.change);
        let extra = file.undone.len().saturating_sub(UNDONE);
        file.undone.drain(..extra);
        let mut touched: Vec<Line> = entry.line.into_iter().collect();
        touched.extend(file.history.last().and_then(|e| e.line.clone()));
        file.current = Some(entry.before);
        self.store(&mut file)?;
        Ok(Done { rev: file.rev, changed, change: None, touched })
    }

    fn name(file: &File, name: &str, but: Option<&str>) -> Result<(String, Option<usize>), Fail> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > NAME_CHARS || name.chars().any(char::is_control) {
            return Err(Fail::No(format!("A look's name has 1 to {NAME_CHARS} characters.")));
        }
        let lower = name.to_lowercase();
        let taken = |n: &str| n.to_lowercase() == lower;
        if ready::all().iter().any(|(_, n, _)| taken(n)) {
            return Err(Fail::No(format!("{name} is the name of a ready-made look.")));
        }
        let same = file.own.iter().position(|o| taken(&o.name) && Some(o.id.as_str()) != but);
        Ok((name.to_string(), same))
    }

    /// Save the look on screen. Answers `{id, name, rev}`.
    pub fn save(&self, name: &str, replace: bool) -> Result<Value, Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load();
        let (name, same) = Self::name(&file, name, None)?;
        let mut current = self.current(&file);
        let id = match same {
            Some(_) if !replace => return Err(Fail::No(format!("There is already a look called {name}."))),
            Some(i) => {
                file.own[i].look = current.look.clone();
                file.own[i].name = name.clone();
                file.own[i].id.clone()
            }
            None if file.own.len() >= SAVED => return Err(Fail::No(format!("You have {SAVED} saved looks. Delete one first."))),
            None => {
                let id = new_id();
                file.own.push(Own { id: id.clone(), name: name.clone(), look: current.look.clone() });
                id
            }
        };
        (current.name, current.id) = (Some(name.clone()), Some(id.clone()));
        file.current = Some(current);
        file.rev += 1;
        self.store(&mut file)?;
        Ok(json!({ "id": id, "name": name, "rev": file.rev }))
    }

    fn own(file: &File, id: &str) -> Result<usize, Fail> {
        file.own.iter().position(|o| o.id == id).ok_or_else(|| Fail::No("That is not one of your saved looks.".into()))
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Value, Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load();
        let i = Self::own(&file, id)?;
        let (name, same) = Self::name(&file, name, Some(id))?;
        if same.is_some() {
            return Err(Fail::No(format!("There is already a look called {name}.")));
        }
        file.own[i].name = name.clone();
        if let Some(c) = file.current.as_mut().filter(|c| c.id.as_deref() == Some(id)) {
            c.name = Some(name.clone());
        }
        file.rev += 1;
        self.store(&mut file)?;
        Ok(json!({ "id": id, "name": name, "rev": file.rev }))
    }

    pub fn delete(&self, id: &str) -> Result<Value, Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load();
        let i = Self::own(&file, id)?;
        file.own.remove(i);
        if let Some(c) = file.current.as_mut().filter(|c| c.id.as_deref() == Some(id)) {
            (c.name, c.id) = (None, None);
        }
        file.rev += 1;
        self.store(&mut file)?;
        Ok(json!({ "rev": file.rev }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn looks(dir: &Path) -> Looks {
        Looks { dir: dir.to_path_buf(), key: [7; 32] }
    }

    fn corners(l: &Looks) -> Value {
        l.get()["look"]["corners"].clone()
    }

    #[test]
    fn appearance_is_used_until_a_change_and_stays_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        let set = |v: Value| crate::settings::set(dir.path(), &l.key, "appearance", v).unwrap();
        set(json!(r##"{"accent":"#2f6bff","motion":false}"##));
        assert_eq!(l.get()["look"]["colors"]["accent"], "#2f6bff");
        assert_eq!(l.get()["rev"], 0);
        assert!(!path(dir.path()).exists(), "reading writes nothing");
        l.set(&json!({ "corners": 6 }), true, None).unwrap();
        set(json!(r##"{"accent":"#00b37a"}"##));
        assert_eq!(l.get()["look"]["colors"]["accent"], "#2f6bff");
        // Undo gives back exactly what was on screen before.
        l.undo(None).unwrap();
        let back = l.get()["look"].clone();
        assert_eq!((&back["colors"]["accent"], &back["corners"], &back["motion"]), (&json!("#2f6bff"), &json!(0), &json!(false)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(path(dir.path())).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn history_keeps_twenty_and_only_the_newest_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        assert!(matches!(l.undo(None), Err(Fail::No(_))));
        let mut changes = Vec::new();
        for i in 1..=25 {
            let done = l.set(&json!({ "corners": i % 21, "frame": if i % 2 == 0 { 2 } else { 3 } }), true, None).unwrap();
            changes.push(done.change.unwrap());
        }
        assert!(changes.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(l.state_of(changes[24]), (true, false));
        assert!(matches!(l.undo(Some(changes[23])), Err(Fail::No(_))), "an old Undo throws nothing away");
        for _ in 0..20 {
            l.undo(None).unwrap();
        }
        assert!(l.undo(None).is_err());
        assert_eq!(corners(&l), 5);
        assert_eq!(l.state_of(changes[24]), (false, true));
        assert!(l.get()["rev"].as_u64().unwrap() > changes[24], "rev only goes up");
    }

    #[test]
    fn refused_and_unchanged_record_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        for bad in [json!({ "corners": 99 }), json!({ "corners": 4, "colors": { "text": "#ffffff" } }), json!({ "nope": 1 })] {
            assert!(matches!(l.set(&bad, true, None), Err(Fail::Refused(_))), "{bad}");
        }
        assert_eq!(l.set(&json!({ "corners": 0 }), true, None).unwrap().change, None);
        assert!(!path(dir.path()).exists());
    }

    #[test]
    fn saved_looks_are_used_renamed_replaced_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        l.set(&json!({ "corners": 9 }), true, None).unwrap();
        let id = l.save("  Company ", false).unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(l.get()["name"], "Company");
        for name in ["company", "Night", "standard look", "", "a\nb", &"x".repeat(41)] {
            assert!(l.save(name, false).is_err(), "{name:?}");
        }
        assert!(l.save("night", true).is_err(), "ready-made looks are never replaced");
        let (done, name) = l.use_look("standard", None).unwrap();
        assert_eq!((done.changed, name.as_str(), corners(&l)), (vec!["corners"], "Standard look", json!(0)));
        assert!(l.use_look("nothing", None).is_err());
        l.use_look(&id, None).unwrap();
        assert_eq!(corners(&l), 9);
        l.set(&json!({ "corners": 3 }), true, None).unwrap();
        assert_eq!(l.get().get("name"), None, "a changed look is not the saved one");
        assert_eq!(l.save("Company", true).unwrap()["id"], id.as_str());
        l.rename(&id, "House").unwrap();
        assert_eq!(l.get()["name"], "House");
        assert!(l.rename("night", "Mine").is_err() && l.delete("standard").is_err());
        l.delete(&id).unwrap();
        assert_eq!((corners(&l), l.get().get("name")), (json!(3), None));
        for i in 0..SAVED {
            l.save(&format!("look {i}"), false).unwrap();
        }
        assert!(l.save("one more", false).unwrap_err().sentence().contains("50 saved looks"));
        assert_eq!(l.list().as_array().unwrap().len(), 5 + SAVED);
    }

    #[test]
    fn a_newer_look_is_shown_or_replaced_by_the_standard_one_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        let write = |look: Value| std::fs::write(path(dir.path()), json!({ "rev": 1, "current": { "look": look } }).to_string()).unwrap();
        write(json!({ "format": 2, "corners": 5, "glow": 1 }));
        assert_eq!((corners(&l), l.get().get("fallback")), (json!(5), None));
        write(json!({ "format": 2, "corners": 5, "colors": { "text": "#ffffff" } }));
        assert_eq!((corners(&l), &l.get()["fallback"]), (json!(0), &json!(true)));
        let before = std::fs::read(path(dir.path())).unwrap();
        l.get();
        assert_eq!(std::fs::read(path(dir.path())).unwrap(), before);
        // Damaged: the standard look, and the file is kept aside on the next change.
        std::fs::write(path(dir.path()), "{").unwrap();
        assert_eq!(corners(&l), 0);
        l.set(&json!({ "corners": 2 }), true, None).unwrap();
        assert!(dir.path().join("look.json.unreadable").exists());
    }
}
