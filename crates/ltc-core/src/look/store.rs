//! The look in use, its history and the saved looks: `<data>/look.json`, its
//! own file beside the settings, so that `settings.set` cannot write a look
//! past the check. Until something is changed here, the look is the older
//! `appearance` setting converted when read.
use std::path::Path;
use std::sync::Mutex;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{effective, merged, ready, unreadable, words, worsened, Refusal};
use crate::recording::new_id;
use crate::util::{lock, write_atomic};

const HISTORY: usize = 20;
const SAVED: usize = 50;
const NAME_CHARS: usize = 40;
/// How many undone changes are remembered for their lines in chats.
const UNDONE: usize = 200;

/// The user's own last look, in the list and for `use`.
const LAST_ID: &str = "last-own";
const LAST_NAME: &str = "Your last look";

static LOCK: Mutex<()> = Mutex::new(());

const CANNOT_READ: &str = "The saved looks cannot be read right now, so nothing was changed. Try again in a moment.";
const CANNOT_WRITE: &str = "The look could not be saved. Check that the disk has free space, then try again.";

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
    /// The agent changed it last; otherwise it is the user's own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    agent: bool,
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
    /// The last look the user set by hand, or had before the agent's first
    /// change. Not part of the history, so nothing pushes it out.
    last_own: Option<Value>,
}

/// A damaged file read piece by piece: what does not fit is left out.
fn salvaged(bytes: &[u8]) -> File {
    fn each<T: DeserializeOwned>(list: &Value) -> Vec<T> {
        list.as_array().into_iter().flatten().filter_map(|entry| T::deserialize(entry).ok()).collect()
    }
    let file: Value = serde_json::from_slice(bytes).unwrap_or_default();
    File {
        rev: file["rev"].as_u64().unwrap_or(0),
        current: Current::deserialize(&file["current"]).ok(),
        history: each(&file["history"]),
        undone: each(&file["undone"]),
        own: each(&file["own"]),
        last_own: Some(file["last_own"].clone()).filter(Value::is_object),
    }
}

/// The file's bytes. `None` = there is no file, which alone means "no looks
/// yet": on any other error nothing may be written over it.
fn read(path: &Path) -> Result<Option<Vec<u8>>, Fail> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            eprintln!("ltcd: could not read {}: {e}", path.display());
            Err(Fail::Io(CANNOT_READ.into()))
        }
    }
}

/// Move a damaged file to a name no earlier kept copy has.
fn keep_aside(path: &Path) -> std::io::Result<()> {
    let mut kept = path.with_extension("json.unreadable");
    let mut n = 1;
    while kept.try_exists()? {
        n += 1;
        kept = path.with_extension(format!("json.unreadable-{n}"));
    }
    std::fs::rename(path, kept)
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
    /// The stored looks. The first call converts the older `appearance`
    /// setting and stores it; later writes to that setting change nothing.
    fn load(&self) -> Result<File, Fail> {
        let mut file = match read(&path(&self.dir))? {
            Some(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| salvaged(&bytes)),
            None => File::default(),
        };
        if file.current.is_none() {
            file.current = Some(self.converted()?);
            if let Err(e) = self.store(&mut file) {
                eprintln!("ltcd: {}", e.sentence());
            }
        }
        Ok(file)
    }

    /// What is read while the looks cannot be: the standard look and nothing else.
    fn unread() -> File {
        File { current: Some(Self::standard()), ..File::default() }
    }

    fn standard() -> Current {
        Current { look: super::standard(), name: None, id: None, agent: false }
    }

    /// For reading only.
    fn load_or_standard(&self) -> File {
        self.load().unwrap_or_else(|_| Self::unread())
    }

    fn store(&self, file: &mut File) -> Result<(), Fail> {
        let path = path(&self.dir);
        let failed = |e: String| {
            eprintln!("ltcd: {e}");
            Fail::Io(CANNOT_WRITE.into())
        };
        // A damaged file is kept aside, not overwritten.
        if read(&path)?.is_some_and(|b| serde_json::from_slice::<File>(&b).is_err()) {
            keep_aside(&path).map_err(|e| failed(format!("Could not keep the damaged {}: {e}", path.display())))?;
        }
        let bytes = serde_json::to_vec(file).map_err(|e| Fail::Io(format!("Could not encode the look: {e}")))?;
        write_atomic(&path, &bytes, Some(0o600)).map_err(failed)
    }

    fn converted(&self) -> Result<Current, Fail> {
        let settings = crate::settings::try_load(&self.dir, &self.key).map_err(|e| {
            eprintln!("ltcd: could not read the settings for the first look: {e}");
            Fail::Io(CANNOT_READ.into())
        })?;
        // The app keeps the setting as JSON in a string.
        let raw = match settings.get("appearance") {
            Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_default(),
            other => other.cloned().unwrap_or_default(),
        };
        Ok(Current { look: ready::from_appearance(&raw), name: None, id: None, agent: false })
    }

    /// [`Looks::load`] always fills it.
    fn current(file: &File) -> Current {
        file.current.clone().unwrap_or_else(Self::standard)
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
        let current = Self::current(file);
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

    /// `None` while the file cannot be read.
    pub fn rev(&self) -> Option<u64> {
        let _guard = lock(&LOCK);
        self.load().ok().map(|file| file.rev)
    }

    /// `unread: true` while the look (or the settings it comes from) cannot be
    /// read: what is shown then is not the user's look.
    pub fn get(&self) -> Value {
        let _guard = lock(&LOCK);
        match self.load() {
            Ok(file) => self.view(&file),
            Err(_) => {
                let mut out = self.view(&Self::unread());
                out["unread"] = true.into();
                out
            }
        }
    }

    /// The change Undo would take back, and those already undone.
    pub fn marks(&self) -> (Option<u64>, Vec<u64>) {
        let _guard = lock(&LOCK);
        let file = self.load_or_standard();
        (file.history.last().map(|e| e.change), file.undone)
    }

    /// Make `next` the look, keeping the one before. No difference, no change.
    fn apply(&self, file: &mut File, mut next: Current, line: Option<Line>) -> Result<Done, Fail> {
        let before = Self::current(file);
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
        // A change with a line in a chat is the agent's.
        next.agent = line.is_some();
        if !next.agent {
            file.last_own = Some(next.look.clone());
        } else if !before.agent {
            file.last_own = Some(before.look.clone());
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
        let mut file = self.load()?;
        let current = Self::current(&file);
        let base = match (partial, Self::shown(&current)) {
            (false, _) => super::standard(),
            (true, (standard, true)) => standard,
            (true, _) => current.look.clone(),
        };
        let look = merged(&base, changes)?;
        // Back to the standard look is never refused.
        let reset = !partial && changes.as_object().is_some_and(|c| c.is_empty());
        let pairs = worsened(&Self::shown(&current).0, &effective(&look));
        if !reset && !pairs.is_empty() {
            return Err(Refusal::Unreadable(pairs).into());
        }
        self.apply(&mut file, Current { look, name: None, id: None, agent: false }, line)
    }

    /// (id, name, ready-made, look): the ready-made looks, the user's own
    /// last one, then the saved ones.
    fn all(file: &File) -> Vec<(String, String, bool, Value)> {
        let ready = ready::all().into_iter().map(|(id, name, look)| (id.to_string(), name.to_string(), true, look));
        let last = file.last_own.iter().map(|look| (LAST_ID.to_string(), LAST_NAME.to_string(), false, look.clone()));
        let own = file.own.iter().map(|o| (o.id.clone(), o.name.clone(), false, o.look.clone()));
        ready.chain(last).chain(own).collect()
    }

    pub fn list(&self) -> Value {
        let _guard = lock(&LOCK);
        let file = self.load_or_standard();
        let active = Self::shown(&Self::current(&file)).0;
        Value::Array(
            Self::all(&file)
                .into_iter()
                .filter(|(id, .., look)| id != LAST_ID || effective(look) != active)
                .map(|(id, name, ready, look)| json!({ "id": id, "name": name, "readyMade": ready, "look": effective(&look) }))
                .collect(),
        )
    }

    /// A look from the list: never refused for readability.
    pub fn use_look(&self, id: &str, line: Option<Line>) -> Result<(Done, String), Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load()?;
        let (id, name, _, look) = Self::all(&file)
            .into_iter()
            .find(|l| l.0 == id)
            .ok_or_else(|| Refusal::Value { exact: "there is no look with that id".into(), plain: "there is no such look".into() })?;
        let done = self.apply(&mut file, Current { look, name: Some(name.clone()), id: Some(id), agent: false }, line)?;
        Ok((done, name))
    }

    /// Back to the look before the newest change. `only` refuses when another
    /// change came in between.
    pub fn undo(&self, only: Option<u64>) -> Result<Done, Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load()?;
        let Some(top) = file.history.last() else { return Err(Fail::No("There is nothing to undo.".into())) };
        if only.is_some_and(|c| c != top.change) {
            return Err(Fail::No("The look was changed again since, so this cannot be undone.".into()));
        }
        let Some(entry) = file.history.pop() else { return Err(Fail::No("There is nothing to undo.".into())) };
        let changed = words(&Self::shown(&Self::current(&file)).0, &effective(&entry.before.look));
        file.rev += 1;
        file.undone.push(entry.change);
        let extra = file.undone.len().saturating_sub(UNDONE);
        file.undone.drain(..extra);
        let mut touched: Vec<Line> = entry.line.into_iter().collect();
        touched.extend(file.history.last().and_then(|e| e.line.clone()));
        if !entry.before.agent {
            file.last_own = Some(entry.before.look.clone());
        }
        file.current = Some(entry.before);
        self.store(&mut file)?;
        Ok(Done { rev: file.rev, changed, change: None, touched })
    }

    fn name(file: &File, name: &str, but: Option<&str>) -> Result<(String, Option<usize>), Fail> {
        if name.chars().any(unseen) {
            return Err(Fail::No("A look's name cannot hold invisible characters.".into()));
        }
        // Every kind of space counts as one normal one.
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() || name.chars().count() > NAME_CHARS {
            return Err(Fail::No(format!("A look's name has 1 to {NAME_CHARS} characters.")));
        }
        let lower = name.to_lowercase();
        let taken = |n: &str| n.to_lowercase() == lower;
        if ready::all().iter().any(|(_, n, _)| taken(n)) {
            return Err(Fail::No(format!("{name} is a ready-made look. Choose another name.")));
        }
        if taken(LAST_NAME) {
            return Err(Fail::No(format!("The app uses the name {name} itself. Choose another name.")));
        }
        let same = file.own.iter().position(|o| taken(&o.name) && Some(o.id.as_str()) != but);
        Ok((name, same))
    }

    /// Save the look on screen. Answers `{id, name, rev}`.
    pub fn save(&self, name: &str, replace: bool) -> Result<Value, Fail> {
        let _guard = lock(&LOCK);
        let mut file = self.load()?;
        let (name, same) = Self::name(&file, name, None)?;
        let mut current = Self::current(&file);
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
        let mut file = self.load()?;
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
        let mut file = self.load()?;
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

/// Control characters, line separators, and the characters that show nothing or
/// turn the direction of text (Unicode's default-ignorable ones and the blank
/// braille pattern).
fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(u32::from(c),
            0xAD | 0x34F | 0x61C | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180B..=0x180F
            | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F | 0x2800 | 0x3164
            | 0xFE00..=0xFE0F | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFFB | 0x110BD | 0x110CD
            | 0x13430..=0x1345F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0000..=0xE0FFF)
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
    fn appearance_is_converted_once_and_stays_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        let set = |v: Value| crate::settings::set(dir.path(), &l.key, "appearance", v).unwrap();
        set(json!(r##"{"accent":"#2f6bff","motion":false}"##));
        assert_eq!(l.get()["look"]["colors"]["accent"], "#2f6bff");
        assert_eq!(l.get()["rev"], 0);
        // Stored by that first call: a later write no longer counts.
        set(json!(r##"{"accent":"#000000"}"##));
        assert_eq!(l.get()["look"]["colors"]["accent"], "#2f6bff");
        l.set(&json!({ "corners": 6 }), true, None).unwrap();
        set(json!(r##"{"accent":"#00b37a"}"##));
        assert_eq!(l.get()["look"]["colors"]["accent"], "#2f6bff");
        // Undo gives back exactly what was on screen before.
        l.undo(None).unwrap();
        let back = l.get()["look"].clone();
        assert_eq!((&back["colors"]["accent"], &back["corners"], &back["motion"]), (&json!("#2f6bff"), &json!(12), &json!(false)));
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
        assert_eq!(l.marks(), (Some(changes[24]), vec![]));
        assert!(matches!(l.undo(Some(changes[23])), Err(Fail::No(_))), "an old Undo throws nothing away");
        for _ in 0..20 {
            l.undo(None).unwrap();
        }
        assert!(l.undo(None).is_err());
        assert_eq!(corners(&l), 5);
        assert!(l.marks().1.contains(&changes[24]));
        assert!(l.get()["rev"].as_u64().unwrap() > changes[24], "rev only goes up");
    }

    #[test]
    fn refused_and_unchanged_record_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        for bad in [json!({ "corners": 99 }), json!({ "corners": 4, "colors": { "text": "#ffffff" } }), json!({ "nope": 1 })] {
            assert!(matches!(l.set(&bad, true, None), Err(Fail::Refused(_))), "{bad}");
        }
        assert_eq!(l.set(&json!({ "corners": 12 }), true, None).unwrap().change, None);
        assert_eq!(l.marks(), (None, vec![]));
        assert_eq!(l.get()["rev"], 0);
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
        assert_eq!((done.changed, name.as_str(), corners(&l)), (vec!["corners"], "Standard look", json!(12)));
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
        // Five ready-made, the user's own last one differs from nothing here.
        assert_eq!(l.list().as_array().unwrap().len(), 6 + SAVED);
    }

    #[test]
    fn the_users_own_last_look_is_never_lost() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        let line = || Some(Line { chat_id: "c".into(), message_id: "m".into(), action_id: "a".into() });
        let last = |l: &Looks| l.list().as_array().unwrap().iter().find(|e| e["id"] == LAST_ID).cloned();
        l.set(&json!({ "corners": 7 }), true, None).unwrap();
        assert_eq!(last(&l), None, "it is the look on screen");
        for i in 0..25 {
            l.set(&json!({ "corners": 8 + i % 10 }), true, line()).unwrap();
        }
        let kept = last(&l).unwrap();
        assert_eq!((&kept["name"], &kept["readyMade"], &kept["look"]["corners"]), (&json!(LAST_NAME), &json!(false), &json!(7)));
        l.use_look(LAST_ID, None).unwrap();
        assert_eq!((corners(&l), last(&l)), (json!(7), None));
        // Before the agent's first change there may be no change by hand at all.
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        l.use_look("night", line()).unwrap();
        assert_eq!(last(&l).unwrap()["look"], super::super::standard());
        l.undo(None).unwrap();
        assert_eq!(last(&l), None);
        assert!(l.save("your  LAST look", false).is_err());
    }

    #[test]
    fn a_weak_pair_on_screen_refuses_nothing_and_listed_looks_are_never_refused() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        crate::settings::set(dir.path(), &l.key, "appearance", json!(r##"{"brand":"#9fd3ff"}"##)).unwrap();
        l.set(&json!({ "corners": 5 }), true, None).unwrap();
        let refused = l.set(&json!({ "colors": { "faint": "#999999" } }), true, None);
        assert!(matches!(refused, Err(Fail::Refused(Refusal::Unreadable(_)))));
        for id in ["sunflower", "harbour", "meadow"] {
            l.use_look(id, None).unwrap();
            l.set(&json!({ "frame": 3 }), true, None).unwrap();
            l.undo(None).unwrap();
        }
        l.save("Meadow too", false).unwrap();
        l.set(&json!({}), false, None).unwrap();
        assert_eq!(l.get()["look"], super::super::standard());
    }

    #[test]
    fn names_that_could_pass_for_another_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        for name in ["Standard\u{a0}look", "standard \u{3000} LOOK", "Ni\u{200b}ght", "\u{200e}", "a\u{202e}b", "a\u{2028}b", "a\tb", "x\u{e0041}", "\u{2800}"] {
            assert!(l.save(name, false).is_err(), "{name:?}");
        }
        assert_eq!(l.save("\u{2003}Do\u{a0}\u{a0}mu ", false).unwrap()["name"], "Do mu");
        assert!(l.save("do MU", false).is_err());
        assert!(l.save("Zażółć 🎨", false).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn settings_that_cannot_be_read_are_converted_later_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let (main, backup) = ("settings.enc", "settings.enc.bak");
        // What was ever chosen, and which files cannot be read at the first look.
        for (chosen, blocked) in [
            (&["#00aa00", "#ffd000"][..], &[main][..]),
            (&["#00aa00", "#ffd000"], &[main, backup]),
            (&["#ffd000"], &[main]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let l = looks(dir.path());
            for brand in chosen {
                let value = json!(format!(r#"{{"brand":"{brand}"}}"#));
                crate::settings::set(dir.path(), &l.key, "appearance", value).unwrap();
            }
            let mode = |m| {
                for file in blocked {
                    std::fs::set_permissions(dir.path().join(file), std::fs::Permissions::from_mode(m)).unwrap();
                }
            };
            mode(0o000);
            let got = l.get();
            assert_eq!((&got["look"], &got["unread"]), (&super::super::standard(), &json!(true)), "{blocked:?}");
            assert_eq!(l.set(&json!({ "corners": 3 }), true, None).unwrap_err().sentence(), CANNOT_READ);
            assert!(!path(dir.path()).exists(), "nothing was stored");
            mode(0o600);
            let got = l.get();
            assert_eq!(got["look"]["colors"]["brand"], "#ffd000", "{blocked:?}");
            assert!(got.get("unread").is_none() && path(dir.path()).exists());
        }
        // No settings file at all: the standard look, at once.
        let dir = tempfile::tempdir().unwrap();
        let got = looks(dir.path()).get();
        assert_eq!(got["look"], super::super::standard());
        assert!(got.get("unread").is_none() && path(dir.path()).exists());
    }

    fn kept_names(l: &Looks) -> Vec<Value> {
        l.list().as_array().unwrap().iter().filter(|e| e["readyMade"] == false && e["id"] != LAST_ID).map(|e| e["name"].clone()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_for_a_moment_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        l.set(&json!({ "corners": 7 }), true, None).unwrap();
        let id = l.save("Mine", false).unwrap()["id"].as_str().unwrap().to_string();
        l.set(&json!({ "corners": 9 }), true, None).unwrap();
        crate::settings::set(dir.path(), &l.key, "appearance", json!(r##"{"accent":"#2f6bff"}"##)).unwrap();
        let before = std::fs::read(path(dir.path())).unwrap();
        let mode = |m| std::fs::set_permissions(path(dir.path()), std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        assert_eq!(l.get()["look"], super::super::standard());
        assert_eq!(l.get()["unread"], true);
        assert_eq!(l.list().as_array().unwrap().len(), 6, "ready-made looks only");
        assert_eq!(l.marks(), (None, vec![]));
        let refusals = [
            l.set(&json!({ "corners": 3 }), true, None).map(|_| ()),
            l.set(&json!({}), false, None).map(|_| ()),
            l.use_look("night", None).map(|_| ()),
            l.undo(None).map(|_| ()),
            l.save("Other", false).map(|_| ()),
            l.rename(&id, "Other").map(|_| ()),
            l.delete(&id).map(|_| ()),
        ];
        for refusal in refusals {
            assert_eq!(refusal.unwrap_err().sentence(), CANNOT_READ);
        }
        mode(0o600);
        assert_eq!(std::fs::read(path(dir.path())).unwrap(), before, "nothing was written");
        assert!(l.get().get("unread").is_none());
        assert_eq!((corners(&l), kept_names(&l)), (json!(9), vec![json!("Mine")]));
        l.undo(None).unwrap();
        assert_eq!(corners(&l), 7);
    }

    #[test]
    fn every_damaged_file_is_kept_and_one_bad_entry_drops_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        l.set(&json!({ "corners": 7 }), true, None).unwrap();
        l.save("First", false).unwrap();
        l.save("Second", false).unwrap();
        let mut file: Value = serde_json::from_slice(&std::fs::read(path(dir.path())).unwrap()).unwrap();
        file["own"].as_array_mut().unwrap().insert(1, json!({ "id": 5 }));
        let damaged = file.to_string();
        std::fs::write(path(dir.path()), &damaged).unwrap();
        assert_eq!((corners(&l), kept_names(&l)), (json!(7), vec![json!("First"), json!("Second")]));
        l.set(&json!({ "corners": 2 }), true, None).unwrap();
        assert_eq!(kept_names(&l), vec![json!("First"), json!("Second")]);
        std::fs::write(path(dir.path()), "{").unwrap();
        l.set(&json!({ "corners": 3 }), true, None).unwrap();
        let kept = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!((kept("look.json.unreadable"), kept("look.json.unreadable-2")), (damaged, "{".to_string()));
    }

    /// A folder that takes no new file stands in for a full disk.
    #[cfg(unix)]
    #[test]
    fn a_failed_write_is_told_without_a_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        l.set(&json!({ "corners": 7 }), true, None).unwrap();
        let mode = |m| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let failed = l.set(&json!({ "corners": 3 }), true, None);
        mode(0o700);
        assert_eq!(failed.unwrap_err().sentence(), CANNOT_WRITE);
        assert_eq!(corners(&l), 7);
    }

    #[test]
    fn a_newer_look_is_shown_or_replaced_by_the_standard_one_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let l = looks(dir.path());
        let write = |look: Value| std::fs::write(path(dir.path()), json!({ "rev": 1, "current": { "look": look } }).to_string()).unwrap();
        write(json!({ "format": 2, "corners": 5, "glow": 1 }));
        assert_eq!((corners(&l), l.get().get("fallback")), (json!(5), None));
        write(json!({ "format": 2, "corners": 5, "colors": { "text": "#ffffff" } }));
        assert_eq!((corners(&l), &l.get()["fallback"]), (json!(12), &json!(true)));
        let before = std::fs::read(path(dir.path())).unwrap();
        l.get();
        assert_eq!(std::fs::read(path(dir.path())).unwrap(), before);
        // Damaged: the standard look, and the file is kept aside on the next change.
        std::fs::write(path(dir.path()), "{").unwrap();
        assert_eq!(corners(&l), 12);
        l.set(&json!({ "corners": 2 }), true, None).unwrap();
        assert!(dir.path().join("look.json.unreadable").exists());
    }
}
