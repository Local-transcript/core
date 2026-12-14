//! Summary action items ("Owner: task (due)", the summary prompt's format),
//! shared by the GitLab issue and calendar event flows.
// Ported from local-transcript-ui src/domain/action-items.ts.
use chrono::{Datelike, NaiveDate};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionItem {
    /// The line as the summary has it.
    pub text: String,
    pub task: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// `due` as YYYY-MM-DD when it names a calendar day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_date: Option<String>,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

fn ymd(y: i32, m: u32, d: u32) -> String {
    format!("{y}-{m:02}-{d:02}")
}

/// Runs of ASCII digits / letters with their byte offsets.
fn tokens(s: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        if b[i].is_ascii_digit() {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
        } else if b[i].is_ascii_alphabetic() {
            while i < b.len() && b[i].is_ascii_alphabetic() {
                i += 1;
            }
        } else {
            i += 1;
            continue;
        }
        out.push((start, &s[start..i]));
    }
    out
}

fn month_of(word: &str) -> Option<u32> {
    if word.len() < 3 {
        return None;
    }
    MONTHS.iter().position(|m| word.starts_with(m)).map(|i| i as u32 + 1)
}

/// A written due date as YYYY-MM-DD, when it names a calendar day.
pub fn parse_due_date(due: &str, today: NaiveDate) -> Option<String> {
    let lower = due.to_ascii_lowercase();
    let t = tokens(&lower);
    let num = |s: &str| s.parse::<u32>().ok();
    let between = |a: usize, b: usize| &lower[t[a].0 + t[a].1.len()..t[b].0];
    // 2026-10-20
    for w in 0..t.len().saturating_sub(2) {
        let (y, m, d) = (t[w].1, t[w + 1].1, t[w + 2].1);
        if y.len() == 4 && y.bytes().all(|c| c.is_ascii_digit()) && between(w, w + 1) == "-" && between(w + 1, w + 2) == "-" {
            if let (Some(m), Some(d)) = (num(m).filter(|_| m.len() <= 2), num(d).filter(|_| d.len() <= 2)) {
                return Some(ymd(y.parse().ok()?, m, d));
            }
        }
    }
    // 20.10.2026 / 20/10/2026
    for w in 0..t.len().saturating_sub(2) {
        let (d, m, y) = (t[w].1, t[w + 1].1, t[w + 2].1);
        let sep = between(w, w + 1);
        if (sep == "." || sep == "/") && between(w + 1, w + 2) == sep && d.len() <= 2 && m.len() <= 2 && y.len() == 4 {
            if let (Some(d), Some(m), Some(y)) = (num(d), num(m), y.parse::<i32>().ok()) {
                return Some(ymd(y, m, d));
            }
        }
    }
    // "3 Oct [2026]" or "Oct 3rd, [2026]"
    for w in 0..t.len() {
        let year_after = |k: usize| t.get(k).filter(|x| x.1.len() == 4).and_then(|x| x.1.parse::<i32>().ok());
        let found = if let (Some(d), Some(m)) = (num(t[w].1).filter(|_| t[w].1.len() <= 2), t.get(w + 1).and_then(|x| month_of(x.1))) {
            Some((d, m, year_after(w + 2)))
        } else if let (Some(m), Some(next)) = (month_of(t[w].1), t.get(w + 1)) {
            num(next.1).filter(|_| next.1.len() <= 2).map(|d| {
                let k = if t.get(w + 2).is_some_and(|x| matches!(x.1, "st" | "nd" | "rd" | "th")) { w + 3 } else { w + 2 };
                (d, m, year_after(k))
            })
        } else {
            None
        };
        if let Some((day, month, year)) = found {
            if !(1..=31).contains(&day) {
                return None;
            }
            let mut y = year.unwrap_or(today.year());
            // "Oct 3" said in December means next year.
            if year.is_none() && NaiveDate::from_ymd_opt(y, month, day).is_some_and(|d| d < today) {
                y += 1;
            }
            return Some(ymd(y, month, day));
        }
    }
    None
}

fn is_unassigned(owner: &str) -> bool {
    matches!(owner.to_ascii_lowercase().as_str(), "unassigned" | "none" | "nobody" | "tbd" | "n/a" | "-")
}

/// Split "Owner: task (due)"; tolerant of plain tasks.
pub fn parse_action_item(text: &str, today: NaiveDate) -> ActionItem {
    let mut rest = text.trim();
    for p in ["- ", "* ", "• ", "☐ ", "-", "*", "•", "☐"] {
        if let Some(r) = rest.strip_prefix(p) {
            rest = r.trim_start();
            break;
        }
    }
    for p in ["[ ]", "[]"] {
        if let Some(r) = rest.strip_prefix(p) {
            rest = r.trim_start();
        }
    }
    let mut rest = rest.to_string();
    let mut owner = None;
    if let Some(i) = rest.find(':') {
        let (head, tail) = (&rest[..i], &rest[i + 1..]);
        if !head.is_empty() && head.chars().count() <= 60 && tail.starts_with(char::is_whitespace) && !tail.trim().is_empty() {
            owner = Some(head.replace("**", "").trim().to_string());
            rest = tail.trim().to_string();
        }
    }
    let mut due = None;
    let trimmed = rest.trim_end().trim_end_matches('.').trim_end();
    if trimmed.ends_with(')') {
        if let Some(open) = trimmed.rfind('(') {
            let inner = &trimmed[open + 1..trimmed.len() - 1];
            let before = trimmed[..open].trim_end();
            if !inner.contains(['(', ')']) && !inner.trim().is_empty() && !before.is_empty() {
                let lower = inner.trim().to_ascii_lowercase();
                let cut = if lower.starts_with("due:") { 4 } else if lower.starts_with("due") { 3 } else { 0 };
                due = Some(inner.trim()[cut..].trim().to_string());
                rest = before.to_string();
            }
        }
    }
    let task = rest.trim_end_matches('.').trim().to_string();
    let due_date = due.as_deref().and_then(|d| parse_due_date(d, today));
    ActionItem {
        text: text.to_string(),
        task: if task.is_empty() { text.trim().to_string() } else { task },
        owner: owner.filter(|o| !is_unassigned(o)),
        due,
        due_date,
    }
}

/// Action items worth an issue or event (the summary may say "None").
pub fn action_items_of(meeting: &Value, today: NaiveDate) -> Vec<ActionItem> {
    meeting["summary"]["actionItems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|a| {
            let t = a.trim().trim_end_matches('.').to_ascii_lowercase();
            !t.is_empty() && !matches!(t.as_str(), "none" | "n/a" | "-")
        })
        .map(|a| parse_action_item(a, today))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn due_dates_match_the_ui() {
        let today = d("2026-12-14");
        assert_eq!(parse_due_date("2026-1-5", today).as_deref(), Some("2026-01-05"));
        assert_eq!(parse_due_date("by 20.10.2027", today).as_deref(), Some("2027-10-20"));
        assert_eq!(parse_due_date("3 Oct", today).as_deref(), Some("2027-10-03"));
        assert_eq!(parse_due_date("December 20th", today).as_deref(), Some("2026-12-20"));
        assert_eq!(parse_due_date("Jan 5, 2027", today).as_deref(), Some("2027-01-05"));
        assert_eq!(parse_due_date("Friday", today), None);
    }

    #[test]
    fn items_split_like_the_ui() {
        let today = d("2026-12-14");
        let a = parse_action_item("- **Anna**: send the budget (2026-12-20).", today);
        assert_eq!((a.owner.as_deref(), a.task.as_str(), a.due.as_deref(), a.due_date.as_deref()), (Some("Anna"), "send the budget", Some("2026-12-20"), Some("2026-12-20")));
        let b = parse_action_item("Unassigned: book a room (due: Friday)", today);
        assert_eq!((b.owner, b.task.as_str(), b.due.as_deref(), b.due_date), (None, "book a room", Some("Friday"), None));
        let c = parse_action_item("Write the notes", today);
        assert_eq!((c.owner, c.task.as_str(), c.due), (None, "Write the notes", None));
        let m = serde_json::json!({ "summary": { "actionItems": ["None.", "Bob: ship it"] } });
        assert_eq!(action_items_of(&m, today).len(), 1);
    }
}
