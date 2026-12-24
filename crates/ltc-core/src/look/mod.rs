//! The look of the app, as data (contract: agent-actions step 1). This file is
//! the format and its one table of fields; `check` judges a change, `store`
//! keeps the current look, the history and the saved looks (`look.*`).
//!
//! A look is a JSON object:
//! `{format: 1, base, colors: {26 names}, corners, frame,
//!   shadow: {kind, depth, color}, spacing, caps, dots, motion,
//!   fonts: {titles, text}}`
//! Reading is tolerant (a missing or unknown value means its default, unknown
//! fields are kept), writing is strict.
use serde_json::{json, Map, Value};

pub(crate) const FORMAT: u64 = 1;

/// What a field holds.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// `#rrggbb`, kept in lower case.
    Colour,
    /// A JSON number in `min..=max`, rounded to `step`.
    Number { min: f64, max: f64, step: f64 },
    /// One of these words.
    Choice(&'static [&'static str]),
    Bool,
}

pub(crate) const BASES: &[&str] = &["light", "dark"];
pub(crate) const SHADOWS: &[&str] = &["hard", "soft", "none"];
pub(crate) const TITLE_FONTS: &[&str] = &["archivo", "jetbrains", "system", "system-serif", "system-mono"];
pub(crate) const TEXT_FONTS: &[&str] = &["jetbrains", "system", "system-serif", "system-mono"];

/// Every colour and its value in the standard look. `fieldLine` = frame of input fields.
pub(crate) const COLOURS: [(&str, &str); 26] = [
    ("page", "#ffffff"),
    ("surface", "#ffffff"),
    ("panel", "#eeedef"),
    ("field", "#ffffff"),
    ("fieldLine", "#000000"),
    ("wash", "#fff3f6"),
    ("text", "#000000"),
    ("muted", "#5c5a60"),
    ("faint", "#8a8790"),
    ("link", "#c2185b"),
    ("line", "#000000"),
    ("rule", "#d6d3d9"),
    ("bar", "#000000"),
    ("onBar", "#ffffff"),
    ("onBarSoft", "#d8d6db"),
    ("barMark", "#f48ca8"),
    ("selected", "#000000"),
    ("onSelected", "#ffffff"),
    ("button", "#000000"),
    ("onButton", "#ffffff"),
    ("brand", "#f48ca8"),
    ("onBrand", "#000000"),
    ("accent", "#ff4e7e"),
    ("onAccent", "#000000"),
    ("dots", "#d6336c"),
    ("dotsQuiet", "#c9c6cc"),
];

/// The groups of fields; everything else is at the top.
pub(crate) const GROUPS: [&str; 3] = ["colors", "shadow", "fonts"];

/// Every field: its path (`colors.page`, `shadow.depth`, `corners`), what it
/// holds and its standard value.
pub(crate) fn fields() -> Vec<(String, Kind, Value)> {
    let number = |min, max, step| Kind::Number { min, max, step };
    let mut all = vec![("base".to_string(), Kind::Choice(BASES), json!("light"))];
    all.extend(COLOURS.iter().map(|(name, value)| (format!("colors.{name}"), Kind::Colour, json!(value))));
    all.extend(
        [
            ("corners", number(0.0, 20.0, 1.0), json!(0)),
            ("frame", number(1.0, 4.0, 0.5), json!(2)),
            ("shadow.kind", Kind::Choice(SHADOWS), json!("hard")),
            ("shadow.depth", number(0.0, 2.0, 0.25), json!(1)),
            ("shadow.color", Kind::Colour, json!("#000000")),
            ("spacing", number(0.8, 1.25, 0.05), json!(1)),
            ("caps", Kind::Bool, json!(true)),
            ("dots", Kind::Bool, json!(true)),
            ("motion", Kind::Bool, json!(true)),
            ("fonts.titles", Kind::Choice(TITLE_FONTS), json!("archivo")),
            ("fonts.text", Kind::Choice(TEXT_FONTS), json!("jetbrains")),
        ]
        .map(|(path, kind, value)| (path.to_string(), kind, value)),
    );
    all
}

pub(crate) fn read<'a>(look: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(look, |v, key| v.get(key))
}

pub(crate) fn write(look: &mut Value, path: &str, value: Value) {
    if !look.is_object() {
        *look = Value::Object(Map::new());
    }
    match path.split_once('.') {
        Some((group, rest)) => write(&mut look[group], rest, value),
        None => look[path] = value,
    }
}

/// The standard look.
pub(crate) fn standard() -> Value {
    let mut look = json!({ "format": FORMAT });
    for (path, _, value) in fields() {
        write(&mut look, &path, value);
    }
    look
}

mod check;
mod methods;
mod ready;
pub(crate) mod store;

pub(crate) use check::{effective, merged, unreadable, words, worsened, Refusal};
