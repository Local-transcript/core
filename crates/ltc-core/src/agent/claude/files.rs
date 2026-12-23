//! Claude Code's own files that can change a reply past every command line
//! option: an `env` block in them is applied to the running program (it can add
//! web search or send the messages to another server), and company rules can
//! name a helper program (`policyHelper`, `policyHelpers`) that supplies one.
//! The core refuses to chat while either is there. Only those keys are looked
//! at, nothing from inside them is ever kept, shown or logged, and the helper is
//! never run or read.
//!
//! The places were taken from the code of Claude Code 2.1.337.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;

/// Where a company puts its rules. A constant of the build: no variable, file
/// or setting of the user moves it.
#[cfg(target_os = "macos")]
pub(super) const COMPANY_DIR: &str = "/Library/Application Support/ClaudeCode";
#[cfg(windows)]
pub(super) const COMPANY_DIR: &str = r"C:\Program Files\ClaudeCode";
#[cfg(not(any(target_os = "macos", windows)))]
pub(super) const COMPANY_DIR: &str = "/etc/claude-code";

/// Far above any real file; a longer one is not looked into.
const MAX_FILE: u64 = 64 * 1024 * 1024;

pub(super) const SETTINGS: &str = "blocked-settings";
pub(super) const COMPANY: &str = "blocked-company";

/// Why the agent must not be started for a reply.
#[derive(Debug, PartialEq)]
pub(super) struct Blocked {
    /// [`SETTINGS`] or [`COMPANY`].
    pub problem: &'static str,
    /// The sentence for people. Names a file, never anything found in it.
    pub help: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Found {
    Env,
    /// Company rules only: the key that names a helper program.
    Helper(&'static str),
    Unreadable,
}

/// The keys that name a company's helper program.
const HELPERS: [&str; 2] = ["policyHelper", "policyHelpers"];

/// Look at every file, now. `env` is what the program will get, so the folders
/// are the ones it will use; `company` is [`COMPANY_DIR`] outside tests.
pub(super) fn check(env: &BTreeMap<OsString, OsString>, company: &Path) -> Option<Blocked> {
    let Some((home, config)) = folders(env) else {
        return Some(Blocked {
            problem: SETTINGS,
            help: "Chat is off because Claude Code's settings cannot be checked. HOME or CLAUDE_CONFIG_DIR \
                   is not a full path, so an `env` block (a list of settings) cannot be ruled out. Correct it, \
                   then restart the core."
                .into(),
        });
    };
    personal(&home, config.as_deref()).or_else(|| company_rules(&home, config.as_deref(), company))
}

/// The home folder and `CLAUDE_CONFIG_DIR`. `None` = a relative one, which
/// would mean another folder for every chat.
fn folders(env: &BTreeMap<OsString, OsString>) -> Option<(PathBuf, Option<PathBuf>)> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    // Windows variable names have no letter case.
    let get = |wanted: &str| {
        env.iter()
            .find(|(n, _)| if cfg!(windows) { n.eq_ignore_ascii_case(wanted) } else { *n == OsStr::new(wanted) })
            .map(|(_, v)| PathBuf::from(v))
    };
    // Without the variable both this core and Claude Code ask the system.
    let home = get(name).or_else(std::env::home_dir).filter(|h| h.is_absolute())?;
    match get("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_absolute() => None,
        config => Some((home, config)),
    }
}

/// `~/.claude`, and `CLAUDE_CONFIG_DIR` when set: Claude Code uses the second
/// instead of the first, and both are looked at.
fn config_dirs(home: &Path, config: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![home.join(".claude")];
    dirs.extend(config.map(Path::to_path_buf));
    dirs
}

fn personal(home: &Path, config: Option<&Path>) -> Option<Blocked> {
    let mut files = vec![home.join(".claude.json")];
    files.extend(config.map(|c| c.join(".claude.json")));
    files.extend(config_dirs(home, config).iter().map(|d| d.join(".config.json")));
    files.into_iter().find_map(|path| {
        let help = match look(&path, false, false)? {
            Found::Unreadable => format!(
                "Chat is off because a Claude Code settings file on this computer cannot be checked. \
                 {} could not be read or understood, so it may hold an `env` block (a list of settings). \
                 Repair that file, then try again.",
                path.display()
            ),
            // A helper is only looked for in company rules.
            Found::Env | Found::Helper(_) => format!(
                "Chat is off because a Claude Code settings file on this computer could change where your \
                 messages go or what Claude can do. {} has an `env` block (a list of settings). Empty or \
                 remove `env` in that file, then try again.",
                path.display()
            ),
        };
        Some(Blocked { problem: SETTINGS, help })
    })
}

/// The company rules file, the drop-in folder beside it, and the copies of
/// rules Claude Code keeps in its own folder.
fn company_rules(home: &Path, config: Option<&Path>, company: &Path) -> Option<Blocked> {
    let blocked = |path: &Path, found: Found| {
        let help = match found {
            Found::Env => format!(
                "Chat is off because your company's rules for Claude Code could change where your messages \
                 go or what Claude can do. The rules in {} have an `env` block (a list of settings). Ask \
                 whoever manages those rules.",
                path.display()
            ),
            Found::Helper(key) => format!(
                "Chat is off because your company's rules let another program decide how Claude Code \
                 behaves. The rules in {} name a helper program (`{key}`). Ask whoever manages those rules.",
                path.display()
            ),
            Found::Unreadable => format!(
                "Chat is off because your company's rules for Claude Code cannot be checked. {} could not \
                 be read or understood, so it may hold an `env` block (a list of settings). Ask whoever \
                 manages those rules.",
                path.display()
            ),
        };
        Blocked { problem: COMPANY, help }
    };
    // (file, whether the rules sit under a `settings` key)
    let mut files = vec![(company.join("managed-settings.json"), false)];
    let drop_in = company.join("managed-settings.d");
    match drop_ins(&drop_in) {
        Ok(more) => files.extend(more.into_iter().map(|p| (p, false))),
        Err(()) => return Some(blocked(&drop_in, Found::Unreadable)),
    }
    for dir in config_dirs(home, config) {
        files.push((dir.join("remote-settings.json"), false));
        files.push((dir.join("state").join("hybrid-settings.json"), true));
    }
    files.into_iter().find_map(|(path, nested)| look(&path, nested, true).map(|found| blocked(&path, found)))
}

/// The files Claude Code reads from the drop-in folder: `*.json`, not hidden.
fn drop_ins(dir: &Path) -> Result<Vec<PathBuf>, ()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if missing(&e) => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(drop)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".json") && !name.starts_with('.') && !entry.file_type().map_err(drop)?.is_dir() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

fn missing(e: &std::io::Error) -> bool {
    // `NotADirectory`: a parent is a plain file, so there is no such file.
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// `None` = no file, or nothing in it that matters: no or an empty `env` and,
/// in company rules, no or an empty helper.
fn look(path: &Path, nested: bool, company: bool) -> Option<Found> {
    match std::fs::metadata(path) {
        Err(e) if missing(&e) => return None,
        Err(_) => return Some(Found::Unreadable),
        // A folder or a pipe in its place: opening a pipe would hang.
        Ok(meta) if !meta.is_file() => return Some(Found::Unreadable),
        Ok(_) => {}
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut bytes));
    if read.is_err() || bytes.len() as u64 > MAX_FILE {
        return Some(Found::Unreadable);
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    // The parser's error is dropped: it can quote the file.
    let rules = if nested { stored(bytes) } else { serde_json::from_slice::<Rules>(bytes).ok().map(|r| vec![r]) };
    let Some(rules) = rules else { return Some(Found::Unreadable) };
    if company {
        for (i, key) in HELPERS.into_iter().enumerate() {
            if rules.iter().any(|r| r.helpers[i].as_ref().is_some_and(|v| !empty(v))) {
                return Some(Found::Helper(key));
            }
        }
    }
    rules.into_iter().filter_map(|r| r.env).find_map(|env| match env {
        v if v.is_null() => None,
        Value::Object(map) if map.is_empty() => None,
        Value::Object(_) => Some(Found::Env),
        _ => Some(Found::Unreadable),
    })
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(list) => list.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

/// A stored copy that wraps the rules: its own keys and those in `settings`.
fn stored(bytes: &[u8]) -> Option<Vec<Rules>> {
    let Value::Object(mut file) = serde_json::from_slice(bytes).ok()? else { return None };
    let inner = match file.remove("settings") {
        None | Some(Value::Null) => None,
        Some(Value::Object(rules)) => Some(rules),
        Some(_) => return None,
    };
    let rules = |mut map: serde_json::Map<String, Value>| Rules {
        env: map.remove("env"),
        helpers: HELPERS.map(|key| map.remove(key)),
    };
    Some(std::iter::once(file).chain(inner).map(rules).collect())
}

/// The keys that matter in a file whose top level is an object. Everything else
/// is skipped unread, so odd text elsewhere (a cut emoji in a saved prompt)
/// does not make the file "not understood".
struct Rules {
    env: Option<Value>,
    /// In the order of [`HELPERS`].
    helpers: [Option<Value>; 2],
}

impl<'de> Deserialize<'de> for Rules {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Rules;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Rules, A::Error> {
                let mut rules = Rules { env: None, helpers: [None, None] };
                while let Some(key) = map.next_key::<String>()? {
                    // A repeated key: the last one counts, as for Claude Code.
                    if key == "env" {
                        rules.env = Some(map.next_value()?);
                    } else if let Some(i) = HELPERS.iter().position(|h| *h == key) {
                        // Only whether it is empty is ever looked at.
                        rules.helpers[i] = Some(map.next_value()?);
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(rules)
            }
        }
        d.deserialize_map(V)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAK: &str = "do-not-show-5150";

    struct Place {
        dir: tempfile::TempDir,
    }

    impl Place {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }
        fn path(&self, relative: &str) -> PathBuf {
            // Part by part: Windows sentences show its own separator.
            relative.split('/').fold(self.dir.path().to_path_buf(), |path, part| path.join(part))
        }
        fn write(&self, relative: &str, text: &str) {
            let path = self.path(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        fn remove(&self, relative: &str) {
            std::fs::remove_file(self.path(relative)).unwrap();
        }
        fn env(&self, config: bool) -> BTreeMap<OsString, OsString> {
            let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
            let mut env = BTreeMap::from([(OsString::from(home), self.path("home").into())]);
            if config {
                env.insert("CLAUDE_CONFIG_DIR".into(), self.path("config").into());
            }
            env
        }
        fn check(&self, config: bool) -> Option<Blocked> {
            check(&self.env(config), &self.path("company"))
        }
    }

    fn block() -> String {
        format!(r#"{{"other":1,"env":{{"{LEAK}-name":"{LEAK}"}}}}"#)
    }

    fn assert_blocked(place: &Place, config: bool, file: &str, problem: &str) {
        let got = place.check(config).unwrap_or_else(|| panic!("{file} was not refused"));
        assert_eq!(got.problem, problem, "{file}");
        let name = place.path(file).display().to_string();
        assert!(got.help.contains(&name) && got.help.contains("`env`"), "{file}: {}", got.help);
        assert!(!got.help.contains(LEAK), "{}", got.help);
    }

    #[test]
    fn a_block_in_any_file_is_found_and_nothing_in_it_is_repeated() {
        let personal = [
            ("home/.claude.json", false),
            ("home/.claude.json", true),
            ("config/.claude.json", true),
            ("home/.claude/.config.json", false),
            ("config/.config.json", true),
        ];
        let company = [
            ("company/managed-settings.json", false),
            ("company/managed-settings.d/10-x.json", false),
            ("home/.claude/remote-settings.json", false),
            ("home/.claude/remote-settings.json", true),
            ("config/remote-settings.json", true),
            ("home/.claude/state/hybrid-settings.json", false),
            ("config/state/hybrid-settings.json", true),
        ];
        let all = personal.map(|p| (p, SETTINGS)).into_iter().chain(company.map(|p| (p, COMPANY)));
        for ((file, config), problem) in all {
            let place = Place::new();
            assert_eq!(place.check(config), None);
            place.write(file, &block());
            assert_blocked(&place, config, file, problem);
            place.remove(file);
            assert_eq!(place.check(config), None, "{file}");
        }
    }

    #[test]
    fn a_company_helper_is_refused_without_reading_or_running_it() {
        let files = [
            ("company/managed-settings.json", false),
            ("company/managed-settings.d/10-x.json", false),
            ("home/.claude/remote-settings.json", false),
            ("config/remote-settings.json", true),
            ("home/.claude/state/hybrid-settings.json", false),
            ("config/state/hybrid-settings.json", true),
        ];
        for (file, config) in files {
            for key in HELPERS {
                let place = Place::new();
                // A helper that does not exist: nothing may try to open it. The
                // second form holds a block of its own inside (review 3).
                for value in [format!(r#"{{"path":"/nowhere/{LEAK}"}}"#), format!(r#"{{"default":{}}}"#, block())] {
                    let rules = format!(r#"{{"{key}":{value}}}"#);
                    place.write(file, &rules);
                    let got = place.check(config).unwrap_or_else(|| panic!("{file} {key} was not refused"));
                    assert_eq!(got.problem, COMPANY);
                    let name = place.path(file).display().to_string();
                    assert!(got.help.contains(&name) && got.help.contains(&format!("(`{key}`)")), "{}", got.help);
                    assert!(!got.help.contains(LEAK), "{}", got.help);
                    if file.ends_with("hybrid-settings.json") {
                        place.write(file, &format!(r#"{{"settings":{rules}}}"#));
                        assert_eq!(place.check(config).unwrap().problem, COMPANY, "{file} {key} under settings");
                    }
                }
                for empty in ["null", "{}", "[]", r#""""#] {
                    place.write(file, &format!(r#"{{"{key}":{empty}}}"#));
                    assert_eq!(place.check(config), None, "{file} {key} {empty}");
                }
            }
        }
        // Not a company file: Claude Code takes no helper from it.
        let place = Place::new();
        place.write("home/.claude.json", r#"{"policyHelpers":{"a":1}}"#);
        assert_eq!(place.check(false), None);
    }

    #[test]
    fn an_empty_block_or_none_is_fine() {
        let place = Place::new();
        for text in ["{}", r#"{"env":{}}"#, r#"{"env":null}"#, r#"{"a":{"env":{"X":"1"}},"settings":{"env":{"X":"1"}}}"#, "\u{feff}{}", r#"{"history":"cut \ud83d"}"#] {
            for file in ["home/.claude.json", "company/managed-settings.json", "home/.claude/remote-settings.json"] {
                place.write(file, text);
                assert_eq!(place.check(false), None, "{file}: {text}");
            }
        }
        place.write("home/.claude/state/hybrid-settings.json", r#"{"settings":{"env":{}},"fetchedAt":1}"#);
        // Claude Code does not read these from the drop-in folder.
        place.write("company/managed-settings.d/.hidden.json", &block());
        place.write("company/managed-settings.d/note.txt", &block());
        assert_eq!(place.check(false), None);
    }

    #[test]
    fn a_stored_copy_with_rules_under_settings_is_found() {
        let place = Place::new();
        let file = "home/.claude/state/hybrid-settings.json";
        place.write(file, &format!(r#"{{"settings":{}}}"#, block()));
        assert_blocked(&place, false, file, COMPANY);
    }

    #[test]
    fn a_file_that_cannot_be_read_or_understood_is_refused_with_its_own_sentence() {
        let broken = ["", "  ", "not json", "[]", "[{}]", "1", "null", r#"{"env":{}} x"#, r#"{"env":"X=1"}"#, r#"{"env":[]}"#];
        for (file, problem) in [("home/.claude.json", SETTINGS), ("company/managed-settings.json", COMPANY)] {
            let place = Place::new();
            for text in broken {
                place.write(file, text);
                assert_blocked(&place, false, file, problem);
                assert!(place.check(false).unwrap().help.contains("could not be read or understood"), "{text:?}");
            }
            // A folder where the file should be.
            place.remove(file);
            std::fs::create_dir(place.path(file)).unwrap();
            assert_blocked(&place, false, file, problem);
        }
        // Something else where the drop-in folder's file list should come from.
        #[cfg(unix)]
        {
            let place = Place::new();
            std::fs::create_dir_all(place.path("company")).unwrap();
            let loop_ = place.path("company/managed-settings.d");
            std::os::unix::fs::symlink(&loop_, &loop_).unwrap();
            assert_blocked(&place, false, "company/managed-settings.d", COMPANY);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_read_permission_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let place = Place::new();
        place.write("home/.claude.json", "{}");
        let path = place.path("home/.claude.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway: nothing to test then.
        if std::fs::File::open(&path).is_err() {
            assert_blocked(&place, false, "home/.claude.json", SETTINGS);
        }
    }

    #[test]
    fn personal_files_are_named_before_company_rules() {
        let place = Place::new();
        place.write("company/managed-settings.json", &block());
        place.write("home/.claude.json", &block());
        assert_eq!(place.check(false).unwrap().problem, SETTINGS);
    }

    #[test]
    fn a_folder_that_is_not_a_full_path_is_refused() {
        let place = Place::new();
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        for (name, value) in [(home, ""), (home, "relative"), ("CLAUDE_CONFIG_DIR", "relative")] {
            let mut env = place.env(false);
            env.insert(name.into(), value.into());
            let got = check(&env, &place.path("company")).unwrap();
            assert_eq!(got.problem, SETTINGS, "{name}={value:?}");
            assert!(got.help.contains("`env`"));
        }
    }

    #[test]
    fn the_company_folder_is_the_one_claude_code_uses() {
        let wanted = if cfg!(target_os = "macos") {
            "/Library/Application Support/ClaudeCode"
        } else if cfg!(windows) {
            r"C:\Program Files\ClaudeCode"
        } else {
            "/etc/claude-code"
        };
        assert_eq!(COMPANY_DIR, wanted);
    }
}
