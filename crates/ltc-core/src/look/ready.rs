//! The ready-made looks, and the conversion of the older `appearance` setting.
//! Night's colours are still the owner's to change: they are only here.
use serde_json::{json, Value};

use super::{effective, standard, write, COLOURS};

pub(super) const STANDARD_ID: &str = "standard";

/// Night, in [`COLOURS`] order.
const NIGHT: [&str; 26] = [
    "#0b0c0e", "#141518", "#1b1d21", "#0f1012", "#6b707b", "#22252a", "#ececee", "#a3a6ad", "#8a8d95", "#9dbdff",
    "#3d4149", "#26282d", "#141518", "#ececee", "#b4b7be", "#ff8a7a", "#2d3037", "#ffffff", "#ececee", "#0b0c0e",
    "#1b1d21", "#ececee", "#ff8a7a", "#0b0c0e", "#2c2f36", "#2c2f36",
];

/// (id, name, brand, accent) of the app's earlier presets; the first of those,
/// "Halftone", is the standard look.
const PRESETS: [(&str, &str, &str, &str); 3] = [
    ("sunflower", "Sunflower", "#ffd23f", "#ff6a3d"),
    ("harbour", "Harbour", "#9fd3ff", "#2f6bff"),
    ("meadow", "Meadow", "#c9f27c", "#00b37a"),
];

fn night() -> Value {
    let mut look = standard();
    for ((name, _), value) in COLOURS.iter().zip(NIGHT) {
        write(&mut look, &format!("colors.{name}"), value.into());
    }
    for (path, value) in [
        ("base", json!("dark")),
        ("corners", json!(14)),
        ("frame", json!(1)),
        ("shadow.kind", json!("none")),
        ("shadow.depth", json!(0)),
        ("caps", json!(false)),
        ("dots", json!(false)),
        ("fonts.titles", json!("system")),
        ("fonts.text", json!("system")),
    ] {
        write(&mut look, path, value);
    }
    look
}

/// (id, name, look), standard first.
pub(super) fn all() -> Vec<(&'static str, &'static str, Value)> {
    let mut out = vec![(STANDARD_ID, "Standard look", standard()), ("night", "Night", night())];
    out.extend(PRESETS.map(|(id, name, brand, accent)| (id, name, from_appearance(&json!({ "brand": brand, "accent": accent })))));
    out
}

/// Each channel moved towards `target` (0 or 255) by `k`, as the app does it.
fn mix(hex: &str, target: f64, k: f64) -> String {
    let channel = |i: usize| {
        let v = f64::from(u8::from_str_radix(&hex[1 + i * 2..3 + i * 2], 16).unwrap_or(0));
        (v + (target - v) * k).round() as u8
    };
    format!("#{:02x}{:02x}{:02x}", channel(0), channel(1), channel(2))
}

/// Black or white, whichever reads better on `hex`.
fn text_on(hex: &str) -> &'static str {
    let on = |c| super::check::contrast(hex, c);
    if on("#000000") >= on("#ffffff") {
        "#000000"
    } else {
        "#ffffff"
    }
}

/// The standard look with the five values of the older `appearance` setting
/// (`{brand, accent, depth, halftone, motion}`), derived as the app does it.
pub(super) fn from_appearance(raw: &Value) -> Value {
    let mut look = standard();
    let colour = |name: &str| {
        let v = raw.get(name)?.as_str()?;
        let hex = v.strip_prefix('#')?;
        (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| v.to_ascii_lowercase())
    };
    if let Some(brand) = colour("brand").filter(|b| b != "#f48ca8") {
        look["colors"]["dots"] = mix(&brand, 0.0, 0.38).into();
        look["colors"]["wash"] = mix(&brand, 255.0, 0.9).into();
        look["colors"]["barMark"] = brand.clone().into();
        look["colors"]["brand"] = brand.into();
    }
    if let Some(accent) = colour("accent") {
        look["colors"]["onAccent"] = text_on(&accent).into();
        look["colors"]["accent"] = accent.into();
    }
    if let Some(depth) = raw.get("depth").and_then(Value::as_f64) {
        look["shadow"]["depth"] = depth.clamp(0.0, 2.0).into();
    }
    if raw.get("halftone") == Some(&Value::Bool(false)) {
        look["dots"] = false.into();
    }
    if raw.get("motion") == Some(&Value::Bool(false)) {
        look["motion"] = false.into();
    }
    // Onto the format's steps.
    effective(&look)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::look::check::{ratio, rgb};
    use crate::look::unreadable;

    /// The rules the agent is given for a dark or quiet look (skills/about-this-app-look.md).
    #[test]
    fn night_follows_the_rules_the_agent_gets_for_a_dark_look() {
        let night = night();
        let colour = |name: &str| rgb(night["colors"][name].as_str().unwrap());
        assert!(ratio(colour("brand"), colour("panel")) < 1.5, "brand stays close to panel");
        assert!(ratio(colour("brand"), rgb("#000000")) < 2.0, "brand is calm and dark");
        assert!(ratio(colour("accent"), colour("brand")) >= 3.0, "accent stands out from brand");
    }

    #[test]
    fn every_ready_made_look_is_complete() {
        let all = all();
        assert_eq!(all.len(), 5);
        for (id, _, look) in &all {
            assert_eq!(&effective(look), look, "{id}");
            // The earlier presets keep today's colours: their tinted `wash` puts
            // the standard, pale `faint` below 4.5:1. Such a pair refuses nothing
            // while a change leaves it alone.
            let failing: Vec<(String, String)> = unreadable(look).iter().map(|p| (p.text.to_string(), p.on.to_string())).collect();
            let expected = if ["standard", "night"].contains(id) { vec![] } else { vec![("faint".to_string(), "wash".to_string())] };
            assert_eq!(failing, expected, "{id}");
        }
        assert_eq!(all[1].2["colors"]["fieldLine"], "#6b707b");
        assert_eq!(all[1].2["colors"]["dotsQuiet"], "#2c2f36");
    }

    #[test]
    fn appearance_is_converted_as_the_app_draws_it() {
        assert_eq!(from_appearance(&Value::Null), standard());
        let same = from_appearance(&json!({ "brand": "#F48CA8", "accent": "#ff4e7e", "depth": 1, "halftone": true, "motion": true }));
        assert_eq!(same, standard());
        let look = from_appearance(&json!({ "brand": "#9fd3ff", "accent": "#000080", "depth": 0.6, "halftone": false, "motion": false }));
        assert_eq!(look["colors"]["dots"], "#63839e");
        assert_eq!(look["colors"]["wash"], "#f5fbff");
        assert_eq!(look["colors"]["barMark"], "#9fd3ff");
        assert_eq!(look["colors"]["onAccent"], "#ffffff");
        assert_eq!((&look["shadow"]["depth"], &look["dots"], &look["motion"]), (&json!(0.5), &json!(false), &json!(false)));
    }
}
