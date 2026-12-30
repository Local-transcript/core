//! Judging a look: tolerant reading, strict writing, and the readability rule.
use serde_json::{json, Map, Value};

use super::{fields, read, standard, write, Kind, COLOURS, GROUPS};

/// Why a change is not made. `Shape` means the sender does not speak the format.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Refusal {
    /// An unknown field or a wrong JSON type. From the agent this ends the reply.
    Shape(String),
    /// A value outside what is allowed: `exact` names the field for the agent,
    /// `plain` says it for the person.
    Value { exact: String, plain: String },
    /// Text would be hard to read: the pairs that fail, in table order.
    Unreadable(Vec<Pair>),
}

/// One pair of text and background below 4.5:1.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pair {
    pub text: String,
    pub on: String,
    /// The ratio, rounded down to two places.
    pub ratio: f64,
}

pub(crate) const NEEDED: f64 = 4.5;

/// What would be hard to read, in everyday words.
fn spot(pair: &Pair) -> String {
    let what = match pair.text.as_str() {
        "muted" | "onBarSoft" => "the secondary text",
        "faint" => "the hint text",
        "link" => "the links",
        "barMark" => "the labels",
        _ => "the text",
    };
    let place = match pair.on.as_str() {
        "page" => "on the page",
        "surface" => "on cards",
        "panel" => "on grey areas",
        "field" => "in input fields",
        "wash" => "in warnings",
        "bar" => "on the title bars",
        "selected" => "in selected items",
        "button" => "on the buttons",
        "accent" => "on the main button",
        "brand" => "on the page heads",
        "dots" if pair.text == "onBar" => "on the recording screen",
        "dots" => "on the page heads",
        _ => "over the dots",
    };
    format!("{what} {place}")
}

impl Refusal {
    /// The line in the chat, and the error the app gets: no ratios and no
    /// internal names.
    pub fn sentence(&self) -> String {
        match self {
            // A shape is only ever told to a program.
            Refusal::Shape(why) | Refusal::Value { plain: why, .. } => format!("Look not changed: {why}."),
            Refusal::Unreadable(pairs) => {
                let first = pairs.first().map_or_else(|| "the text".into(), spot);
                let more = if pairs.len() > 1 { " So would some other text." } else { "" };
                format!("Look not changed: {first} would be too hard to read.{more}")
            }
        }
    }

    /// What the agent hears.
    pub fn data(&self) -> Value {
        match self {
            Refusal::Unreadable(pairs) => json!({
                "error": "unreadable",
                "pairs": pairs.iter().take(3).map(|p| json!({ "text": p.text, "on": p.on, "ratio": p.ratio, "needed": NEEDED })).collect::<Vec<_>>(),
                "more": pairs.len().saturating_sub(3),
            }),
            Refusal::Shape(why) | Refusal::Value { exact: why, .. } => json!({ "error": "refused", "reason": why }),
        }
    }
}

// ------------------------------------------------------------------ reading

/// `value` as stored for a field, or `None` when it is not one of its values.
fn valid(kind: Kind, value: &Value) -> Option<Value> {
    match kind {
        Kind::Bool => value.as_bool().map(Value::from),
        Kind::Choice(words) => value.as_str().filter(|v| words.contains(v)).map(Value::from),
        Kind::Colour => {
            let hex = value.as_str()?.strip_prefix('#')?;
            (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("#{}", hex.to_ascii_lowercase()).into())
        }
        Kind::Number { min, max, step } => {
            let n = value.as_f64().filter(|n| (min..=max).contains(n))?;
            // Two places are enough for every step; this hides 0.8500000000001.
            let n = ((n / step).round() * step * 100.0).round() / 100.0;
            Some(if n.fract() == 0.0 { json!(n as i64) } else { json!(n) })
        }
    }
}

/// The look as it is shown: every field, each missing or unknown value standard.
pub(crate) fn effective(stored: &Value) -> Value {
    let mut look = standard();
    for (path, kind, _) in fields() {
        if let Some(v) = read(stored, &path).and_then(|v| valid(kind, v)) {
            write(&mut look, &path, v);
        }
    }
    look
}

// ------------------------------------------------------------------ writing

fn right_type(kind: Kind, value: &Value) -> bool {
    match kind {
        Kind::Bool => value.is_boolean(),
        Kind::Number { .. } => value.is_number(),
        Kind::Colour | Kind::Choice(_) => value.is_string(),
    }
}

fn expected(path: &str, kind: Kind) -> String {
    let name = path.strip_prefix("colors.").unwrap_or(path);
    match kind {
        Kind::Bool => format!("{name} is yes or no"),
        Kind::Colour => format!("{name} must be a colour like #1a2b3c"),
        Kind::Choice(words) => format!("{name} can be {}", words.join(", ")),
        Kind::Number { min, max, .. } => format!("{name} can be {min} to {max}"),
    }
}

/// [`expected`] for the person.
fn plain(path: &str, kind: Kind) -> String {
    match (path, kind) {
        (_, Kind::Number { min, max, .. }) => {
            let what = match path {
                "frame" => "frames",
                "shadow.depth" => "shadow",
                other => other,
            };
            format!("{what} can be {min} to {max}")
        }
        ("base", _) => "the look can be light or dark".into(),
        ("shadow.kind", _) => "the shadow can be hard, soft or none".into(),
        (_, Kind::Choice(_)) => "the app does not have that font".into(),
        _ => "that is not a colour the app can use".into(),
    }
}

/// `base` (a stored look) with `changes` written over it. All or nothing; a
/// wrong shape wins over a wrong value, wherever it is.
pub(crate) fn merged(base: &Value, changes: &Value) -> Result<Value, Refusal> {
    let shape = |why: String| Err(Refusal::Shape(why));
    let Some(top) = changes.as_object() else { return shape("the changes must be an object".into()) };
    let mut leaves: Vec<(String, &Value)> = Vec::new();
    for (key, value) in top {
        if GROUPS.contains(&key.as_str()) {
            let Some(group) = value.as_object() else { return shape(format!("{key} must be an object")) };
            leaves.extend(group.iter().map(|(k, v)| (format!("{key}.{k}"), v)));
        } else if key.contains('.') {
            return shape("there is no such setting".into());
        } else {
            leaves.push((key.clone(), value));
        }
    }
    let table = fields();
    let mut checked = Vec::new();
    let mut wrong = None;
    for (path, value) in leaves {
        // The version of the format, as a whole look carries it.
        if path == "format" {
            match value.as_u64() {
                Some(super::FORMAT) => continue,
                Some(_) => wrong = wrong.or(Some(("this app's looks have format 1".to_string(), "that look was made for another version of the app".to_string()))),
                None => return shape("format must be a number".into()),
            }
            continue;
        }
        let Some((_, kind, _)) = table.iter().find(|(p, ..)| *p == path) else { return shape("there is no such setting".into()) };
        if !right_type(*kind, value) {
            return shape(expected(&path, *kind));
        }
        match valid(*kind, value) {
            Some(v) => checked.push((path, v)),
            None => wrong = wrong.or(Some((expected(&path, *kind), plain(&path, *kind)))),
        }
    }
    if let Some((exact, plain)) = wrong {
        return Err(Refusal::Value { exact, plain });
    }
    let mut look = if base.is_object() { base.clone() } else { Value::Object(Map::new()) };
    for (path, value) in checked {
        write(&mut look, &path, value);
    }
    Ok(look)
}

// -------------------------------------------------------------- readability

type Rgb = [u8; 3];

pub(super) fn rgb(hex: &str) -> Rgb {
    let n = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0);
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

fn lightness(c: Rgb) -> f64 {
    let [r, g, b] = c.map(|byte| {
        let v = f64::from(byte) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

pub(super) fn ratio(a: Rgb, b: Rgb) -> f64 {
    let (a, b) = (lightness(a), lightness(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The contrast of two `#rrggbb` colours.
pub(super) fn contrast(a: &str, b: &str) -> f64 {
    ratio(rgb(a), rgb(b))
}

fn mix(top: Rgb, below: Rgb, share: f64) -> Rgb {
    [0, 1, 2].map(|i| (f64::from(top[i]) * share + f64::from(below[i]) * (1.0 - share)).round() as u8)
}

/// Text and what it stands on, in the order they are reported.
const PAIRS: &[(&str, &str)] = &[
    ("text", "page"),
    ("text", "surface"),
    ("text", "panel"),
    ("text", "field"),
    ("text", "wash"),
    ("muted", "page"),
    ("muted", "surface"),
    ("muted", "panel"),
    ("muted", "wash"),
    ("faint", "surface"),
    ("faint", "panel"),
    ("faint", "field"),
    ("faint", "wash"),
    ("link", "page"),
    ("link", "surface"),
    ("link", "panel"),
    ("link", "wash"),
    ("onBar", "bar"),
    ("onBarSoft", "bar"),
    ("barMark", "bar"),
    ("onSelected", "selected"),
    ("onBarSoft", "selected"),
    ("barMark", "selected"),
    ("onButton", "button"),
    ("onBrand", "brand"),
    ("onAccent", "accent"),
];
/// Only while dots are on.
const DOT_PAIRS: &[(&str, &str)] = &[("onBrand", "dots"), ("text", "dotsQuiet")];

/// One required pair of an [`effective`] look.
struct Judged {
    text: &'static str,
    on: &'static str,
    /// The colours it is made of.
    colours: Vec<String>,
    ratio: f64,
    /// Both colours are the standard ones: never refused.
    standard: bool,
}

/// The required pairs of an [`effective`] look, in table order.
fn judged(look: &Value) -> Vec<Judged> {
    let colour = |name: &str| look["colors"][name].as_str().unwrap_or("#000000").to_string();
    let standard = |names: &[&str]| names.iter().all(|name| COLOURS.iter().any(|(n, v)| n == name && *v == colour(name)));
    let dots = look["dots"] == true;
    let mut out: Vec<Judged> = PAIRS
        .iter()
        .chain(DOT_PAIRS.iter().filter(|_| dots))
        .map(|&(text, on)| Judged {
            text,
            on,
            colours: vec![colour(text), colour(on)],
            ratio: ratio(rgb(&colour(text)), rgb(&colour(on))),
            standard: standard(&[text, on]),
        })
        .collect();
    // The recording screen: accent dots at 55 % behind the text on the bar.
    if dots {
        let behind = mix(rgb(&colour("accent")), rgb(&colour("bar")), 0.55);
        out.push(Judged {
            text: "onBar",
            on: "dots",
            colours: vec![colour("onBar"), colour("accent"), colour("bar")],
            ratio: ratio(rgb(&colour("onBar")), behind),
            standard: standard(&["onBar", "accent", "bar"]),
        });
    }
    out
}

fn failing(j: &Judged) -> Pair {
    Pair { text: j.text.into(), on: j.on.into(), ratio: (j.ratio * 100.0).floor() / 100.0 }
}

/// The pairs of an [`effective`] look below 4.5:1. A pair is skipped only if
/// both of its colours are the standard ones.
pub(crate) fn unreadable(look: &Value) -> Vec<Pair> {
    judged(look).iter().filter(|j| !j.standard && j.ratio < NEEDED).map(failing).collect()
}

/// What refuses the change from `before` to `after`: a pair the change alters
/// (one of its colours, or dots switched on) that is then below 4.5:1 and not
/// better than it was. A weak pair that is already on screen refuses nothing.
pub(crate) fn worsened(before: &Value, after: &Value) -> Vec<Pair> {
    let was = judged(before);
    judged(after)
        .iter()
        .filter(|j| !j.standard && j.ratio < NEEDED)
        .filter(|j| match was.iter().find(|w| (w.text, w.on) == (j.text, j.on)) {
            Some(w) => w.colours != j.colours && j.ratio <= w.ratio,
            // A dot pair that was not there.
            None => true,
        })
        .map(failing)
        .collect()
}

// ------------------------------------------------------------------- words

/// What differs between two effective looks, in the chat's words.
pub(crate) fn words(before: &Value, after: &Value) -> Vec<&'static str> {
    let changed = |path: &str| read(before, path) != read(after, path);
    let mut out = Vec::new();
    if changed("base") {
        out.push(if after["base"] == "dark" { "dark" } else { "light" });
    }
    if before["colors"] != after["colors"] || changed("shadow.color") {
        out.push("colours");
    }
    for (path, word) in [("corners", "corners"), ("frame", "frames")] {
        if changed(path) {
            out.push(word);
        }
    }
    if changed("shadow.kind") || changed("shadow.depth") {
        out.push("shadow");
    }
    for (path, word) in [("spacing", "spacing"), ("caps", "capitals"), ("dots", "dots"), ("motion", "motion")] {
        if changed(path) {
            out.push(word);
        }
    }
    if before["fonts"] != after["fonts"] {
        out.push("fonts");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_readability_examples() {
        let rows: Vec<Value> = serde_json::from_str(include_str!("readability-examples.json")).unwrap();
        assert!(rows.len() >= 13);
        for row in rows {
            let r = ratio(rgb(row["text"].as_str().unwrap()), rgb(row["on"].as_str().unwrap()));
            assert_eq!(format!("{:.2}", (r * 100.0).floor() / 100.0), row["shown"].as_str().unwrap(), "{row}");
            assert_eq!(r >= NEEDED, row["ok"].as_bool().unwrap(), "{row}");
        }
    }

    #[test]
    fn standard_passes_and_only_changed_pairs_count() {
        let look = standard();
        assert_eq!(unreadable(&look), []);
        let only_button = merged(&look, &json!({ "colors": { "button": "#0000FF" } })).unwrap();
        assert_eq!(only_button["colors"]["button"], "#0000ff");
        assert_eq!(unreadable(&only_button), []);
        // White on yellow: every card pair, the first one named.
        let yellow = merged(&look, &json!({ "colors": { "surface": "#ffff00", "text": "#ffffff" } })).unwrap();
        let pairs = unreadable(&yellow);
        assert_eq!(pairs.len(), 5, "{pairs:?}");
        let why = Refusal::Unreadable(pairs);
        assert_eq!(why.sentence(), "Look not changed: the text on the page would be too hard to read. So would some other text.");
        assert_eq!(why.data()["pairs"][0]["ratio"], json!(1.07));
        assert_eq!(why.data()["pairs"].as_array().unwrap().len(), 3);
        // The dot pairs count only while dots are on.
        let pale = merged(&look, &json!({ "dots": true, "colors": { "dots": "#101010" } })).unwrap();
        assert_eq!(unreadable(&pale).len(), 1);
        assert_eq!(unreadable(&merged(&pale, &json!({ "dots": false })).unwrap()), []);
    }

    #[test]
    fn only_a_pair_the_change_makes_no_better_refuses() {
        let with = |base: &Value, changes: Value| merged(base, &changes).unwrap();
        // Already weak (as after converting an earlier preset).
        let weak = with(&standard(), json!({ "colors": { "wash": "#c8c8c0" } }));
        assert_eq!(unreadable(&weak).len(), 2);
        assert_eq!(worsened(&weak, &with(&weak, json!({ "corners": 5 }))), []);
        // Weaker or the same is refused, better is not, even below 4.5.
        assert_eq!(worsened(&weak, &with(&weak, json!({ "colors": { "faint": "#999999" } }))).len(), 4);
        let better = with(&weak, json!({ "colors": { "faint": "#5a584c" } }));
        assert!(unreadable(&better).iter().any(|p| p.on == "wash"));
        assert_eq!(worsened(&weak, &better), []);
        // Switching dots on alters the dot pairs.
        let off = with(&standard(), json!({ "dots": false, "colors": { "dots": "#101010" } }));
        assert_eq!(worsened(&standard(), &off), []);
        assert_eq!(worsened(&off, &with(&off, json!({ "dots": true })))[0].on, "dots");
    }

    #[test]
    fn writing_is_strict_and_all_or_nothing() {
        let look = standard();
        let shape = |changes: Value| assert!(matches!(merged(&look, &changes), Err(Refusal::Shape(_))), "{changes}");
        shape(json!([]));
        shape(json!({ "css": "body{}" }));
        shape(json!({ "colors": { "nothing": "#000000" } }));
        shape(json!({ "colors": "#000000" }));
        shape(json!({ "colors.page": "#000000" }));
        shape(json!({ "corners": "4" }));
        shape(json!({ "caps": 1 }));
        // A wrong shape wins over a wrong value.
        shape(json!({ "base": "blue", "extra": 1 }));
        let value = |changes: Value, says: &str| {
            let out = merged(&look, &changes);
            assert!(matches!(&out, Err(Refusal::Value { exact, .. }) if exact.contains(says)), "{changes} {out:?}");
        };
        value(json!({ "corners": 21 }), "corners can be 0 to 20");
        value(json!({ "corners": 4, "frame": 0.5 }), "frame can be 1 to 4");
        value(json!({ "colors": { "page": "red" } }), "page must be a colour");
        value(json!({ "colors": { "page": "#fff" } }), "page must be a colour");
        value(json!({ "base": "url(x)" }), "base can be light, dark");
        value(json!({ "fonts": { "text": "archivo" } }), "fonts.text can be");
        let rounded = merged(&look, &json!({ "corners": 3.6, "spacing": 0.83, "frame": 2.2, "format": 1 })).unwrap();
        assert_eq!((&rounded["corners"], &rounded["spacing"], &rounded["frame"]), (&json!(4), &json!(0.85), &json!(2)));
    }

    #[test]
    fn reading_is_tolerant_and_keeps_what_it_does_not_know() {
        let newer = json!({ "format": 2, "corners": 99, "glow": 3, "colors": { "page": "#123456", "halo": "x" } });
        let shown = effective(&newer);
        assert_eq!((&shown["format"], &shown["corners"], &shown["colors"]["page"]), (&json!(1), &json!(12), &json!("#123456")));
        assert!(shown.get("glow").is_none());
        let changed = merged(&newer, &json!({ "corners": 8 })).unwrap();
        assert_eq!((&changed["glow"], &changed["colors"]["halo"]), (&json!(3), &json!("x")));
    }

    #[test]
    fn the_words_name_what_changed() {
        let look = standard();
        let changes = json!({ "base": "dark", "corners": 14, "shadow": { "kind": "none" }, "fonts": { "text": "jetbrains" } });
        assert_eq!(words(&look, &merged(&look, &changes).unwrap()), ["dark", "corners", "shadow", "fonts"]);
        assert_eq!(words(&look, &look), [""; 0]);
    }
}
