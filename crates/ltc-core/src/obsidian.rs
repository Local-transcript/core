//! The optional Obsidian note of a meeting (setting `obsidian-config`):
//! `<vaultDir>/<subfolder>/<YYYY-MM-DD HH-mm> <title>.md`, written by the core only.
//!
//! The vault is never created; every write checks the real paths (no link is followed or
//! replaced, nothing lands outside the vault). A note the user edited is not overwritten: the
//! new text goes to `<name> (app copy).md`. Automatic writes run on their own timers: they never
//! block or fail Stop, a transcription or quit, and re-read the setting and the meeting when they run.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ltc_protocol::{codes, RpcError};
use serde_json::{json, Value};

use crate::core::{blocking, str_param, Core};
use crate::{db, export, mirror};

/// Wait between automatic writes after `notes.save` (the last edit always gets a trailing write).
pub static NOTES_THROTTLE_MS: AtomicU64 = AtomicU64::new(5000);
/// Wait before the write that follows Stop or a transcription (Stop has released its guard by then).
pub static AFTER_STOP_MS: AtomicU64 = AtomicU64::new(1000);
/// Test hook: make the blocking write hang this long.
#[cfg(test)]
pub static TEST_SLOW_MS: AtomicU64 = AtomicU64::new(0);

pub struct Config {
    pub enabled: bool,
    pub vault_dir: String,
    pub subfolder: String,
    pub notetaker_auto_export: bool,
    pub notetaker_subfolder: String,
}

/// `obsidian-config` with its defaults (`{enabled: false, vaultDir: "", subfolder: "Meetings", notetakerAutoExport: false, notetakerSubfolder: "Notetaker"}`).
pub fn config(setting: &Value) -> Config {
    let v = match setting {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        other => other.clone(),
    };
    Config {
        enabled: v["enabled"].as_bool().unwrap_or(false),
        vault_dir: v["vaultDir"].as_str().unwrap_or("").trim().to_string(),
        subfolder: v["subfolder"].as_str().map(|s| s.trim().to_string()).unwrap_or_else(|| "Meetings".into()),
        notetaker_auto_export: v["notetakerAutoExport"].as_bool().unwrap_or(false),
        notetaker_subfolder: v["notetakerSubfolder"].as_str().map(|s| s.trim().to_string()).unwrap_or_else(|| "Notetaker".into()),
    }
}

// SHA-256 (FIPS 180-4), so the hand-edit check and PKCE need no new dependency.
pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be,
        0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa,
        0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85,
        0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
        0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f,
        0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, b) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        h = compress(h, &w, &K);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    sha256_bytes(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn compress(h: [u32; 8], w: &[u32; 64], k: &[u32; 64]) -> [u32; 8] {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(k[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    [h[0].wrapping_add(a), h[1].wrapping_add(b), h[2].wrapping_add(c), h[3].wrapping_add(d), h[4].wrapping_add(e), h[5].wrapping_add(f), h[6].wrapping_add(g), h[7].wrapping_add(hh)]
}

/// A title as a file name: `/\:*?"<>|#^[]` and control characters become `-`; trimmed; no leading
/// dots, no trailing dots or spaces; at most 80 characters and 200 bytes; empty becomes `Meeting`.
pub fn clean_title(title: &str) -> String {
    let replaced: String = title
        .chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|#^[]".contains(c) { '-' } else { c })
        .collect();
    let mut out = String::new();
    for c in replaced.trim().trim_start_matches('.').chars() {
        if out.chars().count() >= 80 || out.len() + c.len_utf8() > 200 {
            break;
        }
        out.push(c);
    }
    let out = out.trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() { "Meeting".into() } else { out }
}

fn started_at(meeting: &Value) -> i64 {
    meeting["startedAt"].as_i64().or_else(|| meeting["createdAt"].as_i64()).unwrap_or(0)
}

fn local_time(ms: i64) -> chrono::DateTime<chrono::Local> {
    chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().with_timezone(&chrono::Local)
}

/// `2026-12-26 14-05 Weekly planning` (no extension).
pub fn note_stem(meeting: &Value) -> String {
    format!("{} {}", local_time(started_at(meeting)).format("%Y-%m-%d %H-%M"), clean_title(meeting["title"].as_str().unwrap_or("")))
}

fn one_line(s: &str) -> String {
    s.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
}

/// The note: front matter, `## Notes` (owner lines; AI points marked `(AI)`, removed ones left out),
/// then the transcript as a folded callout.
pub fn render_note(meeting: &Value, segments: &[Value]) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let segs = export::named(segments, &meeting["speakerNames"]);
    let ordered = export::sorted(&segs);
    let mut people: Vec<String> = Vec::new();
    for s in &ordered {
        if let Some(p) = s["speaker"].as_str().filter(|p| !p.is_empty()) {
            if !people.iter().any(|x| x == p) {
                people.push(p.to_string());
            }
        }
    }
    let mut out = String::from("---\n");
    out += &format!("date: {}\n", q(&local_time(started_at(meeting)).format("%Y-%m-%d %H:%M").to_string()));
    out += &format!("title: {}\n", q(&one_line(meeting["title"].as_str().unwrap_or(""))));
    if people.is_empty() {
        out += "people: []\n";
    } else {
        out += "people:\n";
        for p in &people {
            out += &format!("  - {}\n", q(&one_line(p)));
        }
    }
    out += "source: \"Local Transcribe\"\n---\n\n## Notes\n\n";
    let entries: Vec<Value> = if meeting["notes"].is_object() { crate::notes::view(&meeting["notes"]) } else { vec![] };
    let live = |e: &&Value| e["removed"].as_bool() != Some(true);
    for e in entries.iter().filter(live).filter(|e| e["orphan"] != true) {
        let t = e["text"].as_str().unwrap_or("");
        if e["kind"] == "ai" {
            out += &format!("- {} (AI)\n", one_line(t));
        } else {
            out += &format!("{t}\n");
        }
    }
    let orphans: Vec<&Value> = entries.iter().filter(live).filter(|e| e["orphan"] == true).collect();
    if !orphans.is_empty() {
        out += "\n**AI points**\n\n";
        for e in orphans {
            out += &format!("- {} (AI)\n", one_line(e["text"].as_str().unwrap_or("")));
        }
    }
    out += "\n> [!note]- Transcript\n";
    for s in ordered {
        let ms = s["startMs"].as_i64().unwrap_or(0).max(0);
        let who = s["speaker"].as_str().map(|p| format!(" {}:", one_line(p))).unwrap_or_default();
        let text = s["text"].as_str().unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        let mut lines = text.lines();
        out += &format!("> [{:02}:{:02}]{who} {}\n", ms / 60000, (ms % 60000) / 1000, lines.next().unwrap_or("").trim_end());
        for l in lines {
            out += &format!("> {}\n", l.trim_end());
        }
    }
    out
}

/// The Notetaker (Mind Flow) note: YAML front matter, comprehensive transcript Markdown,
/// then the raw transcript as a folded callout.
pub fn render_notetaker_note(note: &Value, segments: &[Value]) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let mut out = String::from("---\n");
    out += &format!("date: {}\n", q(&local_time(started_at(note)).format("%Y-%m-%d %H:%M").to_string()));
    out += &format!("title: {}\n", q(&one_line(note["title"].as_str().unwrap_or(""))));
    out += "type: \"notetaker\"\n";
    out += "source: \"Local Transcribe\"\n---\n\n";
    let md = note["transcript"]["markdown"].as_str().unwrap_or("").trim();
    if !md.is_empty() {
        out += md;
        out += "\n";
    }
    out += "\n> [!note]- Raw transcript\n";
    let mut ordered: Vec<&Value> = segments.iter().collect();
    ordered.sort_by_key(|s| (s["sequence"].as_u64().unwrap_or(0), s["startMs"].as_i64().unwrap_or(0)));
    for s in ordered {
        let ms = s["startMs"].as_i64().unwrap_or(0).max(0);
        let text = s["text"].as_str().unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        let mut lines = text.lines();
        out += &format!("> [{:02}:{:02}] {}\n", ms / 60000, (ms % 60000) / 1000, lines.next().unwrap_or("").trim_end());
        for l in lines {
            out += &format!("> {}\n", l.trim_end());
        }
    }
    out
}

#[derive(Debug, PartialEq)]
pub enum Status {
    Written,
    SideCopy,
    Unchanged,
    Off,
}

impl Status {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Written => "written",
            Self::SideCopy => "side-copy",
            Self::Unchanged => "unchanged",
            Self::Off => "off",
        }
    }
}

pub enum Outcome {
    /// The meeting is gone: nothing was written.
    Gone,
    Done { status: Status, path: String },
}

/// The vault folder checks and the subfolder (created one level at a time under the real vault).
fn folder_for(cfg: &Config) -> Result<PathBuf, String> {
    let vault = Path::new(&cfg.vault_dir);
    if !vault.is_absolute() {
        return Err("The Obsidian folder is not set.".into());
    }
    let meta = std::fs::metadata(vault).map_err(|_| "The Obsidian folder is missing. Pick it again in Settings.".to_string())?;
    if !meta.is_dir() {
        return Err("The Obsidian folder is not a folder.".into());
    }
    let canon = std::fs::canonicalize(vault).map_err(|e| format!("Could not read the Obsidian folder: {e}"))?;
    let mut here = canon.clone();
    if !cfg.subfolder.is_empty() {
        for part in mirror::safe_relative(&cfg.subfolder)?.components() {
            here.push(part);
            match std::fs::symlink_metadata(&here) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err("The Obsidian subfolder is a link or not a folder; nothing was written.".into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&here).map_err(|e| format!("Could not create the Obsidian subfolder: {e}"))?;
                }
                Err(e) => return Err(format!("Could not read the Obsidian subfolder: {e}")),
            }
        }
    }
    let parent = std::fs::canonicalize(&here).map_err(|e| format!("Could not read the Obsidian subfolder: {e}"))?;
    if !parent.starts_with(&canon) {
        return Err("The Obsidian subfolder leads outside the vault; nothing was written.".into());
    }
    Ok(parent)
}

/// `None`: missing. A link or anything but a regular file is an error.
fn regular(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => std::fs::read(path).map(Some).map_err(|e| format!("Could not read {}: {e}", path.display())),
        Ok(_) => Err(format!("{} is a link or not a file; nothing was written.", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Could not read {}: {e}", path.display())),
    }
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Temp file in the same folder, then rename. Never creates folders.
fn put_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let dir = path.parent().ok_or("Invalid path")?;
    let mut file = tempfile::Builder::new()
        .prefix(".ltc-")
        .suffix(".part")
        .tempfile_in(dir)
        .map_err(|e| format!("Could not write in the Obsidian folder: {e}"))?;
    file.write_all(bytes).and_then(|_| file.as_file().sync_data()).map_err(|e| format!("Could not write the note: {e}"))?;
    file.persist(path).map_err(|e| format!("Could not save the note: {e}"))?;
    Ok(())
}

/// Write one meeting's note now. Blocking.
pub fn write_blocking(user_dir: &Path, cfg: &Config, meeting_id: &str) -> Result<Outcome, String> {
    #[cfg(test)]
    {
        let ms = TEST_SLOW_MS.load(Ordering::SeqCst);
        if ms > 0 && cfg.vault_dir.ends_with("slow") {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
    let mut conn = db::open(user_dir)?;
    let meeting = db::get(&conn, "meetings", meeting_id)?;
    if meeting.is_null() {
        return Ok(Outcome::Gone);
    }
    if !cfg.enabled || cfg.vault_dir.is_empty() || !Path::new(&cfg.vault_dir).is_absolute() {
        return Ok(Outcome::Done { status: Status::Off, path: String::new() });
    }
    let segments = db::get_by_index(&conn, "segments", "meetingId", meeting_id)?;
    let folder = folder_for(cfg)?;
    let stored = &meeting["obsidian"];
    // The note keeps its file while that is still inside the current folder (a rename does not move it).
    let kept = stored["path"].as_str().map(PathBuf::from).filter(|p| p.parent() == Some(folder.as_path()));
    let target = match &kept {
        Some(p) => p.clone(),
        None => {
            let stem = note_stem(&meeting);
            let mut n = 1;
            loop {
                let name = if n == 1 { format!("{stem}.md") } else { format!("{stem} ({n}).md") };
                let candidate = folder.join(name);
                if !exists(&candidate) {
                    break candidate;
                }
                n += 1;
                if n > 1000 {
                    return Err("Too many notes with the same name.".into());
                }
            }
        }
    };
    let body = render_note(&meeting, &segments).into_bytes();
    let body_hash = sha256_hex(&body);
    let existing = regular(&target)?;
    let p = |x: &Path| x.to_string_lossy().into_owned();
    let (status, shown, patch) = match existing {
        None => {
            put_file(&target, &body)?;
            (Status::Written, target.clone(), json!({ "path": p(&target), "hash": body_hash }))
        }
        Some(bytes) => {
            let on_disk = sha256_hex(&bytes);
            let ours = kept.is_some() && stored["hash"].as_str() == Some(on_disk.as_str());
            if on_disk == body_hash {
                // Same content: no write.
                (Status::Unchanged, target.clone(), json!({ "path": p(&target), "hash": body_hash }))
            } else if ours {
                put_file(&target, &body)?;
                (Status::Written, target.clone(), json!({ "path": p(&target), "hash": body_hash }))
            } else {
                // The file was edited by hand (or is not known): the app's text goes beside it.
                let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("note").to_string();
                let mut n = 1;
                let copy = loop {
                    let name = if n == 1 { format!("{stem} (app copy).md") } else { format!("{stem} (app copy {n}).md") };
                    let candidate = folder.join(name);
                    match regular(&candidate)? {
                        None => break candidate,
                        Some(old) => {
                            let h = sha256_hex(&old);
                            // Only a copy the core wrote itself is replaced.
                            if Some(candidate.as_path()) == stored["copyPath"].as_str().map(Path::new) && stored["copyHash"].as_str() == Some(h.as_str()) {
                                break candidate;
                            }
                            if h == body_hash {
                                break candidate;
                            }
                        }
                    }
                    n += 1;
                    if n > 1000 {
                        return Err("Too many app copies.".into());
                    }
                };
                if regular(&copy)?.map(|b| sha256_hex(&b)) != Some(body_hash.clone()) {
                    put_file(&copy, &body)?;
                }
                let hash = stored["hash"].as_str().map(String::from).unwrap_or(on_disk);
                (Status::SideCopy, copy.clone(), json!({ "path": p(&target), "hash": hash, "copyPath": p(&copy), "copyHash": body_hash }))
            }
        }
    };
    let mut record = patch;
    let same = status == Status::Unchanged && stored["path"] == record["path"] && stored["hash"] == record["hash"];
    if !same {
        record["writtenAt"] = json!(crate::recording::now_ms());
        db::set_obsidian(&mut conn, meeting_id, &record)?;
    }
    Ok(Outcome::Done { status, path: shown.to_string_lossy().into_owned() })
}

/// Write one Notetaker (Mind Flow) note into the Obsidian vault. Blocking.
pub fn write_notetaker_note(user_dir: &Path, id: &str, cfg: &Config, auto: bool) -> Result<Outcome, String> {
    if (auto && !cfg.notetaker_auto_export) || cfg.vault_dir.trim().is_empty() {
        return Ok(Outcome::Done { status: Status::Off, path: String::new() });
    }
    let mut conn = db::open(user_dir)?;
    let note = db::nt_get(&conn, id)?;
    if note.is_null() {
        return Ok(Outcome::Gone);
    }
    let segments = db::nt_get_segments(&conn, id)?;
    let sub_cfg = Config {
        enabled: true,
        vault_dir: cfg.vault_dir.clone(),
        subfolder: cfg.notetaker_subfolder.clone(),
        notetaker_auto_export: cfg.notetaker_auto_export,
        notetaker_subfolder: cfg.notetaker_subfolder.clone(),
    };
    let folder = folder_for(&sub_cfg)?;
    let stored = &note["obsidian"];
    let kept = stored["path"].as_str().map(PathBuf::from).filter(|p| p.parent() == Some(folder.as_path()));
    let target = match &kept {
        Some(p) => p.clone(),
        None => {
            let stem = note_stem(&note);
            let mut n = 1;
            loop {
                let name = if n == 1 { format!("{stem}.md") } else { format!("{stem} ({n}).md") };
                let candidate = folder.join(name);
                if !exists(&candidate) {
                    break candidate;
                }
                n += 1;
                if n > 1000 {
                    return Err("Too many notes with the same name.".into());
                }
            }
        }
    };
    let body = render_notetaker_note(&note, &segments).into_bytes();
    let body_hash = sha256_hex(&body);
    let existing = regular(&target)?;
    let p = |x: &Path| x.to_string_lossy().into_owned();
    let (status, shown, patch) = match existing {
        None => {
            put_file(&target, &body)?;
            (Status::Written, target.clone(), json!({ "path": p(&target), "sha256": body_hash }))
        }
        Some(bytes) => {
            let on_disk = sha256_hex(&bytes);
            let ours = kept.is_some() && stored["sha256"].as_str() == Some(on_disk.as_str());
            if on_disk == body_hash {
                (Status::Unchanged, target.clone(), json!({ "path": p(&target), "sha256": body_hash }))
            } else if ours {
                put_file(&target, &body)?;
                (Status::Written, target.clone(), json!({ "path": p(&target), "sha256": body_hash }))
            } else {
                let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("note").to_string();
                let mut n = 1;
                let copy = loop {
                    let name = if n == 1 { format!("{stem} (app copy).md") } else { format!("{stem} (app copy {n}).md") };
                    let candidate = folder.join(name);
                    match regular(&candidate)? {
                        None => break candidate,
                        Some(old) => {
                            let h = sha256_hex(&old);
                            if Some(candidate.as_path()) == stored["copyPath"].as_str().map(Path::new)
                                && stored["copySha256"].as_str() == Some(h.as_str())
                            {
                                break candidate;
                            }
                            if h == body_hash {
                                break candidate;
                            }
                        }
                    }
                    n += 1;
                    if n > 1000 {
                        return Err("Too many app copies.".into());
                    }
                };
                if regular(&copy)?.map(|b| sha256_hex(&b)) != Some(body_hash.clone()) {
                    put_file(&copy, &body)?;
                }
                let sha256 = stored["sha256"].as_str().map(String::from).unwrap_or(on_disk);
                (
                    Status::SideCopy,
                    copy.clone(),
                    json!({ "path": p(&target), "sha256": sha256, "copyPath": p(&copy), "copySha256": body_hash }),
                )
            }
        }
    };
    let mut record = patch;
    let same = status == Status::Unchanged && stored["path"] == record["path"] && stored["sha256"] == record["sha256"];
    if !same {
        record["updatedAt"] = json!(crate::recording::now_ms());
        let mut nt_patch = serde_json::Map::new();
        nt_patch.insert("obsidian".into(), record);
        db::nt_patch(&mut conn, id, nt_patch)?;
    }
    Ok(Outcome::Done { status, path: shown.to_string_lossy().into_owned() })
}

/// `{path, writable, isVault}` for a folder the user picked; stores it as `vaultDir`.
fn check_vault(path: &str) -> Result<Value, String> {
    let p = Path::new(path.trim());
    if !p.is_absolute() {
        return Err("Pick the folder with its full path.".into());
    }
    let meta = std::fs::metadata(p).map_err(|_| "That folder does not exist. The core does not create it.".to_string())?;
    if !meta.is_dir() {
        return Err("That is not a folder.".into());
    }
    let writable = tempfile::Builder::new().prefix(".ltc-check-").tempfile_in(p).is_ok();
    if !writable {
        return Err("The core cannot write in that folder.".into());
    }
    Ok(json!({ "path": p, "writable": true, "isVault": p.join(".obsidian").is_dir() }))
}

static TIMERS: Mutex<Vec<(PathBuf, String, u64)>> = Mutex::new(Vec::new());
static GEN: AtomicU64 = AtomicU64::new(1);

/// What triggers an automatic write.
#[derive(Clone, Copy, PartialEq)]
pub enum Trigger {
    /// After Stop or a transcription: replaces a pending write.
    Finished,
    /// After `notes.save`: at most once per `NOTES_THROTTLE_MS`, the last edit always lands.
    NotesSaved,
}

impl Core {
    pub(crate) async fn obsidian_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "obsidian.setVault" => {
                let path = str_param(&params, "path")?;
                let checked = blocking(move || check_vault(&path)).await?;
                let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
                let stored = checked["path"].clone();
                blocking(move || {
                    let mut cfg = crate::settings::current(&dir, &key)?.get("obsidian-config").cloned().unwrap_or(Value::Null);
                    if let Value::String(s) = &cfg {
                        cfg = serde_json::from_str(s).unwrap_or(Value::Null);
                    }
                    let mut obj = cfg.as_object().cloned().unwrap_or_default();
                    obj.entry("enabled").or_insert(json!(false));
                    obj.entry("subfolder").or_insert(json!("Meetings"));
                    obj.insert("vaultDir".into(), stored);
                    crate::settings::set(&dir, &key, "obsidian-config", Value::Object(obj))
                })
                .await?;
                self.emit("settings.changed", json!({ "key": "obsidian-config" }));
                Ok(checked)
            }
            "obsidian.write" => {
                let id = str_param(&params, "meetingId")?;
                match self.obsidian_run(&id).await.map_err(RpcError::failed)? {
                    Outcome::Gone => Err(RpcError::failed(format!("Meeting not found: {id}"))),
                    Outcome::Done { status, path } => Ok(json!({ "path": path, "status": status.name() })),
                }
            }
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("{method} is not implemented yet"))),
        }
    }

    /// Read the setting now and write the note.
    async fn obsidian_run(&self, id: &str) -> Result<Outcome, String> {
        let cfg = config(&self.settings_map().await["obsidian-config"]);
        let (dir, mid) = (self.ctx.user_dir.clone(), id.to_string());
        tokio::task::spawn_blocking(move || write_blocking(&dir, &cfg, &mid)).await.map_err(|e| e.to_string())?
    }

    /// Start an automatic write in the background; never awaited, never fails the caller.
    pub(crate) fn obsidian_later(self: &Arc<Self>, id: &str, trigger: Trigger) {
        let key = (self.ctx.user_dir.clone(), id.to_string());
        let generation = GEN.fetch_add(1, Ordering::SeqCst);
        let delay = match trigger {
            Trigger::Finished => AFTER_STOP_MS.load(Ordering::SeqCst),
            Trigger::NotesSaved => NOTES_THROTTLE_MS.load(Ordering::SeqCst),
        };
        {
            let mut timers = crate::util::lock(&TIMERS);
            let at = timers.iter().position(|t| t.0 == key.0 && t.1 == key.1);
            match (at, trigger) {
                // A write is already waiting and will read the newest text.
                (Some(_), Trigger::NotesSaved) => return,
                (Some(i), Trigger::Finished) => timers[i].2 = generation,
                (None, _) => timers.push((key.0.clone(), key.1.clone(), generation)),
            }
        }
        let core = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            {
                let mut timers = crate::util::lock(&TIMERS);
                match timers.iter().position(|t| t.0 == key.0 && t.1 == key.1) {
                    Some(i) if timers[i].2 == generation => {
                        timers.remove(i);
                    }
                    // Replaced by a newer trigger.
                    _ => return,
                }
            }
            core.automatic_write(&key.1).await;
        });
    }

    /// The write itself: setting and meeting are read now. Failures are events, never errors.
    /// `notes.md` is always refreshed too (cheap, existing folder only): a `Finished` trigger can
    /// replace a waiting `NotesSaved` one, and AI points change under `Finished`.
    async fn automatic_write(&self, id: &str) {
        let settings = self.settings_map().await;
        if mirror::enabled(&settings) {
            let (dir, root, mid) = (self.ctx.user_dir.clone(), mirror::root(&settings, self.mirror_dir.as_deref()), id.to_string());
            let _ = tokio::task::spawn_blocking(move || mirror::write_notes_md(&dir, &root, &mid)).await;
        }
        match self.obsidian_run(id).await {
            Ok(Outcome::Done { status, path }) if matches!(status, Status::Written | Status::SideCopy) => {
                self.emit("obsidian.written", json!({ "meetingId": id, "path": path, "status": status.name() }));
            }
            Ok(_) => {}
            Err(error) => {
                self.emit("obsidian.written", json!({ "meetingId": id, "path": "", "status": "failed", "error": error }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn core(root: &Path) -> Arc<Core> {
        Core::open(crate::core::CoreConfig {
            data_dir: root.join("data"),
            models_dir: None,
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.join("mirror")),
            calendar_allowed_hosts: crate::core::all_hosts(),
        })
        .unwrap()
    }

    async fn call(core: &Arc<Core>, method: &str, params: Value) -> Result<Value, RpcError> {
        core.call(method, params, None).await.map(|(v, _)| v)
    }

    async fn setup(core: &Arc<Core>, vault: &Path, enabled: bool) {
        let cfg = json!({ "enabled": enabled, "vaultDir": vault, "subfolder": "Meetings" });
        call(core, "settings.set", json!({ "key": "obsidian-config", "value": cfg })).await.unwrap();
    }

    fn meeting(core: &Arc<Core>, id: &str, title: &str, at: i64) {
        let mut conn = db::open(core.data_dir()).unwrap();
        db::put(&mut conn, "meetings", &json!({ "id": id, "title": title, "createdAt": at, "startedAt": at, "transcriptionStatus": "completed", "speakerNames": { "speaker_0": "Ana" } })).unwrap();
        db::put(&mut conn, "segments", &json!({ "id": format!("{id}-0"), "meetingId": id, "sequence": 0, "startMs": 65000, "endMs": 66000, "speaker": "speaker_0", "text": "line one\nline two" })).unwrap();
    }

    fn stored(core: &Arc<Core>, id: &str) -> Value {
        db::get(&db::open(core.data_dir()).unwrap(), "meetings", id).unwrap()
    }

    fn vault(root: &Path) -> PathBuf {
        let v = root.join("vault");
        std::fs::create_dir_all(v.join(".obsidian")).unwrap();
        v
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).map(|r| r.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    const AT: i64 = 1_766_757_900_000;

    #[test]
    fn sha256_known_values() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let long = vec![b'a'; 1000];
        assert_eq!(sha256_hex(&long), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
        // FIPS 180-4 vectors: a message that needs two blocks, and one million "a".
        assert_eq!(sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(sha256_hex(&vec![b'a'; 1_000_000]), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
        // The padding edges around one block (55, 56, 63, 64, 65 bytes) agree with the system tool.
        for (n, want) in [
            (55, "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"),
            (56, "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"),
            (64, "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"),
        ] {
            assert_eq!(sha256_hex(&vec![b'a'; n]), want, "{n} bytes");
        }
    }

    #[test]
    fn titles_become_safe_names() {
        assert_eq!(clean_title("Plan: Q1/Q2 <draft> \"x\" a|b?*"), "Plan- Q1-Q2 -draft- -x- a-b--");
        assert_eq!(clean_title("a#b^c[d]e\nf\u{7}g"), "a-b-c-d-e-f-g");
        assert_eq!(clean_title("...hidden"), "hidden");
        assert_eq!(clean_title("end. . "), "end");
        assert_eq!(clean_title(""), "Meeting");
        assert_eq!(clean_title("   "), "Meeting");
        assert_eq!(clean_title("..."), "Meeting");
        assert_eq!(clean_title(&"x".repeat(300)).len(), 80);
        let wide = clean_title(&"é".repeat(300));
        assert!(wide.len() <= 200 && wide.chars().count() <= 80 && wide.chars().all(|c| c == 'é'));
        let wide = clean_title(&"日".repeat(300));
        assert!(wide.len() <= 200 && wide.chars().count() == 66, "{}", wide.chars().count());
    }

    #[test]
    fn the_note_is_escaped() {
        let m = json!({ "id": "m", "title": "A \"quoted\": title\n--- injected", "startedAt": AT, "speakerNames": { "speaker_0": "Bo\n# x" },
            "notes": { "text": "own line\n  second  ", "version": 1, "updatedAt": 1, "enhanced": { "blocks": [
                { "kind": "owner", "text": "own line" }, { "kind": "ai", "text": "point\nwith break" }, { "kind": "ai", "text": "removed one", "removed": true },
                { "kind": "owner", "text": "gone" }, { "kind": "ai", "text": "lost" } ] } } });
        let segs = vec![
            json!({ "sequence": 1, "startMs": 5000, "speaker": "speaker_0", "text": "first\n---\n# heading\n> [!note] fake" }),
            json!({ "sequence": 0, "startMs": 0, "text": "no speaker" }),
        ];
        let out = render_note(&m, &segs);
        let head: Vec<&str> = out.lines().take(9).collect();
        assert_eq!(head[0], "---");
        assert!(head[1].starts_with("date: \"2025-12-"));
        assert_eq!(head[2], "title: \"A \\\"quoted\\\": title --- injected\"");
        assert_eq!(&head[3..8], ["people:", "  - \"Bo # x\"", "source: \"Local Transcribe\"", "---", ""]);
        let notes_at = out.find("## Notes").unwrap();
        let callout_at = out.find("> [!note]- Transcript").unwrap();
        assert!(notes_at < callout_at);
        let notes = &out[notes_at..callout_at];
        assert!(notes.contains("own line\n") && notes.contains("\n  second\n"), "{notes}");
        assert!(notes.contains("**AI points**\n\n- lost (AI)"), "{notes}");
        assert!(!notes.contains("removed one"));
        // Every transcript line, also inner ones, sits in the callout.
        let tail: Vec<&str> = out[callout_at..].lines().collect();
        assert!(tail.iter().skip(1).all(|l| l.starts_with("> ")), "{tail:?}");
        assert_eq!(tail[1], "> [00:00] no speaker");
        assert_eq!(tail[2], "> [00:05] Bo # x: first");
        assert_eq!(&tail[3..6], ["> ---", "> # heading", "> > [!note] fake"]);
        // Owner text appears only above the callout.
        assert!(!out[callout_at..].contains("own line"));
    }

    #[tokio::test]
    async fn write_edit_and_side_copy() {
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        let v = vault(root.path());
        meeting(&c, "m1", "Weekly: plan", AT);
        // Off: no file.
        setup(&c, &v, false).await;
        assert_eq!(call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap()["status"], "off");
        assert!(!v.join("Meetings").exists());
        setup(&c, &v, true).await;
        let out = call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap();
        assert_eq!(out["status"], "written");
        let stem = note_stem(&stored(&c, "m1"));
        assert!(stem.ends_with("Weekly- plan"), "{stem}");
        let file = std::fs::canonicalize(&v).unwrap().join("Meetings").join(format!("{stem}.md"));
        assert_eq!(out["path"], file.to_string_lossy().as_ref());
        let first = std::fs::read_to_string(&file).unwrap();
        assert!(first.contains("> [01:05] Ana: line one\n> line two"));
        let rec = stored(&c, "m1")["obsidian"].clone();
        assert_eq!((rec["path"].as_str(), rec["hash"].as_str()), (file.to_str(), Some(sha256_hex(first.as_bytes()).as_str())));
        assert!(rec["writtenAt"].as_i64().unwrap() > 0);
        // Same content: no write (the file is not touched).
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap()["status"], "unchanged");
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), before);
        // New notes: the unedited file is replaced.
        call(&c, "notes.save", json!({ "meetingId": "m1", "text": "typed", "baseVersion": 0 })).await.unwrap();
        assert_eq!(call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap()["status"], "written");
        assert!(std::fs::read_to_string(&file).unwrap().contains("## Notes\n\ntyped\n"));
        // The user edits the note: the next text goes beside it, the edit stays.
        std::fs::write(&file, "my own edit").unwrap();
        call(&c, "notes.save", json!({ "meetingId": "m1", "text": "typed more", "baseVersion": 1 })).await.unwrap();
        let out = call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap();
        assert_eq!(out["status"], "side-copy");
        let copy = file.with_file_name(format!("{stem} (app copy).md"));
        assert_eq!(out["path"], copy.to_string_lossy().as_ref());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "my own edit");
        assert!(std::fs::read_to_string(&copy).unwrap().contains("typed more"));
        let rec = stored(&c, "m1")["obsidian"].clone();
        assert_eq!((rec["copyPath"].as_str(), rec["path"].as_str()), (copy.to_str(), file.to_str()));
        // Next change: the app copy it wrote itself is replaced, no third file.
        call(&c, "notes.save", json!({ "meetingId": "m1", "text": "typed even more", "baseVersion": 2 })).await.unwrap();
        assert_eq!(call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap()["status"], "side-copy");
        assert!(std::fs::read_to_string(&copy).unwrap().contains("typed even more"));
        assert_eq!(files(&v.join("Meetings")).len(), 2);
        // An app copy the user edited is not overwritten either.
        std::fs::write(&copy, "edited copy").unwrap();
        call(&c, "notes.save", json!({ "meetingId": "m1", "text": "x", "baseVersion": 3 })).await.unwrap();
        call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "edited copy");
        assert_eq!(files(&v.join("Meetings")).len(), 3);
    }

    #[tokio::test]
    async fn names_follow_the_file_not_the_title() {
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        let v = vault(root.path());
        setup(&c, &v, true).await;
        meeting(&c, "m1", "Sync", AT);
        meeting(&c, "m2", "Sync", AT);
        call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap();
        call(&c, "obsidian.write", json!({ "meetingId": "m2" })).await.unwrap();
        let names = files(&v.join("Meetings"));
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.iter().any(|n| n.ends_with("Sync (2).md")), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("app copy")));
        // A rename keeps the file.
        call(&c, "meetings.rename", json!({ "id": "m1", "title": "Renamed" })).await.unwrap();
        assert_eq!(call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap()["status"], "written");
        let names = files(&v.join("Meetings"));
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(std::fs::read_to_string(v.join("Meetings").join(&names[0])).unwrap().contains("title: \"Renamed\"") || std::fs::read_to_string(v.join("Meetings").join(&names[1])).unwrap().contains("title: \"Renamed\""));
        // Another vault: a new note there, the old one stays.
        let v2 = root.path().join("vault2");
        std::fs::create_dir_all(&v2).unwrap();
        setup(&c, &v2, true).await;
        assert_eq!(call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap()["status"], "written");
        assert_eq!(files(&v2.join("Meetings")).len(), 1);
        assert_eq!(files(&v.join("Meetings")).len(), 2);
    }

    #[tokio::test]
    async fn links_and_bad_folders_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        let v = vault(root.path());
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        meeting(&c, "m1", "Sync", AT);
        let write = |c: Arc<Core>| async move { call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await };
        let set = |sub: &str| {
            let (c, v, sub) = (c.clone(), v.clone(), sub.to_string());
            async move { call(&c, "settings.set", json!({ "key": "obsidian-config", "value": { "enabled": true, "vaultDir": v, "subfolder": sub } })).await.unwrap() }
        };
        // Subfolder that is a link to the outside.
        symlink(&outside, v.join("Linked")).unwrap();
        set("Linked").await;
        assert_eq!(write(c.clone()).await.unwrap_err().code, codes::FAILED);
        // A link in a nested part.
        std::fs::create_dir(v.join("Real")).unwrap();
        symlink(&outside, v.join("Real").join("Deep")).unwrap();
        set("Real/Deep/More").await;
        assert!(write(c.clone()).await.is_err());
        // `..` and absolute subfolders.
        set("../escape").await;
        assert!(write(c.clone()).await.is_err());
        set(outside.to_str().unwrap()).await;
        assert!(write(c.clone()).await.is_err());
        assert!(files(&outside).is_empty(), "nothing outside the vault");
        // A note file that is a link is never followed or replaced.
        set("Meetings").await;
        std::fs::create_dir(v.join("Meetings")).unwrap();
        let name = format!("{}.md", note_stem(&stored(&c, "m1")));
        let target = outside.join("victim.txt");
        std::fs::write(&target, "keep").unwrap();
        symlink(&target, v.join("Meetings").join(&name)).unwrap();
        // The name is taken, so the note gets (2): the link stays what it is.
        assert_eq!(write(c.clone()).await.unwrap()["status"], "written");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(std::fs::symlink_metadata(v.join("Meetings").join(&name)).unwrap().file_type().is_symlink());
        // The stored note path turned into a link afterwards: failed, still not followed.
        let stored_path = PathBuf::from(stored(&c, "m1")["obsidian"]["path"].as_str().unwrap());
        std::fs::remove_file(&stored_path).unwrap();
        symlink(&target, &stored_path).unwrap();
        assert!(write(c.clone()).await.is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert_eq!(files(&outside), vec!["victim.txt".to_string()]);
        // Empty and relative folders: off. Removed vault: failed, and nothing is created.
        for bad in ["", "relative/vault"] {
            call(&c, "settings.set", json!({ "key": "obsidian-config", "value": { "enabled": true, "vaultDir": bad } })).await.unwrap();
            assert_eq!(write(c.clone()).await.unwrap()["status"], "off");
        }
        let gone = root.path().join("removed-vault");
        call(&c, "settings.set", json!({ "key": "obsidian-config", "value": { "enabled": true, "vaultDir": gone } })).await.unwrap();
        assert!(write(c.clone()).await.is_err());
        assert!(!gone.exists());
        // A file in place of the vault.
        let file_vault = root.path().join("file-vault");
        std::fs::write(&file_vault, "x").unwrap();
        call(&c, "settings.set", json!({ "key": "obsidian-config", "value": { "enabled": true, "vaultDir": file_vault } })).await.unwrap();
        assert!(write(c.clone()).await.is_err());
    }

    #[tokio::test]
    async fn setting_the_vault() {
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        let v = vault(root.path());
        let out = call(&c, "obsidian.setVault", json!({ "path": v })).await.unwrap();
        assert_eq!((out["writable"].clone(), out["isVault"].clone()), (json!(true), json!(true)));
        let cfg = call(&c, "settings.get", json!({ "key": "obsidian-config" })).await.unwrap();
        assert_eq!((cfg["enabled"].clone(), cfg["subfolder"].clone(), cfg["vaultDir"].as_str()), (json!(false), json!("Meetings"), v.to_str()));
        // A folder that is not a vault yet; never created when missing; relative refused.
        let plain = root.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(call(&c, "obsidian.setVault", json!({ "path": plain })).await.unwrap()["isVault"], false);
        let missing = root.path().join("missing");
        assert_eq!(call(&c, "obsidian.setVault", json!({ "path": missing })).await.unwrap_err().code, codes::FAILED);
        assert!(!missing.exists());
        assert!(call(&c, "obsidian.setVault", json!({ "path": "rel" })).await.is_err());
        // The check left no stray file; enabling kept the folder.
        assert!(files(&plain).is_empty());
        call(&c, "settings.set", json!({ "key": "obsidian-config", "value": { "enabled": true, "vaultDir": v, "subfolder": "Meetings" } })).await.unwrap();
        call(&c, "obsidian.setVault", json!({ "path": plain })).await.unwrap();
        let cfg = call(&c, "settings.get", json!({ "key": "obsidian-config" })).await.unwrap();
        assert_eq!((cfg["enabled"].clone(), cfg["vaultDir"].as_str()), (json!(true), plain.to_str()));
    }

    #[tokio::test]
    async fn deleting_the_meeting_keeps_the_note() {
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        let v = vault(root.path());
        setup(&c, &v, true).await;
        meeting(&c, "m1", "Sync", AT);
        let path = call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.unwrap()["path"].as_str().unwrap().to_string();
        call(&c, "meetings.delete", json!({ "id": "m1" })).await.unwrap();
        assert!(Path::new(&path).is_file());
        // A write for a gone meeting writes nothing and brings nothing back.
        assert!(call(&c, "obsidian.write", json!({ "meetingId": "m1" })).await.is_err());
        assert!(stored(&c, "m1").is_null());
        assert_eq!(files(&v.join("Meetings")).len(), 1);
    }

    async fn wait_for(events: &mut tokio::sync::broadcast::Receiver<Value>, kind: &str, ms: u64) -> Option<Value> {
        let end = tokio::time::Instant::now() + Duration::from_millis(ms);
        loop {
            match tokio::time::timeout_at(end, events.recv()).await {
                Ok(Ok(e)) if e["type"] == kind => return Some(e),
                Ok(Ok(_)) => {}
                Ok(Err(_)) => {}
                Err(_) => return None,
            }
        }
    }

    #[tokio::test]
    async fn saves_are_throttled_and_the_last_edit_lands() {
        NOTES_THROTTLE_MS.store(250, Ordering::SeqCst);
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        let v = vault(root.path());
        setup(&c, &v, true).await;
        meeting(&c, "m1", "Sync", AT);
        // The meeting folder exists (Stop made it): `notes.md` follows the saves.
        let folder = root.path().join("mirror").join(mirror::folder_name(&stored(&c, "m1")));
        std::fs::create_dir_all(&folder).unwrap();
        let mut events = c.subscribe();
        for (n, text) in ["a", "ab", "abc"].iter().enumerate() {
            call(&c, "notes.save", json!({ "meetingId": "m1", "text": text, "baseVersion": n })).await.unwrap();
        }
        // Nothing yet: the write waits.
        assert!(files(&v.join("Meetings")).is_empty());
        let e = wait_for(&mut events, "obsidian.written", 4000).await.expect("the trailing write");
        assert_eq!(e["status"], "written");
        let note = std::fs::read_to_string(e["path"].as_str().unwrap()).unwrap();
        assert!(note.contains("## Notes\n\nabc\n"), "the last edit, not the first");
        assert!(std::fs::read_to_string(folder.join("notes.md")).unwrap().contains("abc"));
        assert_eq!(files(&v.join("Meetings")).len(), 1);
        // Only one write for the three saves.
        assert!(wait_for(&mut events, "obsidian.written", 600).await.is_none());
        // A later edit lands too.
        call(&c, "notes.save", json!({ "meetingId": "m1", "text": "abcd", "baseVersion": 3 })).await.unwrap();
        wait_for(&mut events, "obsidian.written", 4000).await.expect("second write");
        assert!(std::fs::read_to_string(stored(&c, "m1")["obsidian"]["path"].as_str().unwrap()).unwrap().contains("abcd"));
    }

    #[tokio::test]
    async fn a_pending_write_checks_setting_and_meeting_when_it_runs() {
        NOTES_THROTTLE_MS.store(300, Ordering::SeqCst);
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        let v = vault(root.path());
        setup(&c, &v, true).await;
        meeting(&c, "off", "Off", AT);
        meeting(&c, "gone", "Gone", AT + 60_000);
        let mut events = c.subscribe();
        call(&c, "notes.save", json!({ "meetingId": "off", "text": "x", "baseVersion": 0 })).await.unwrap();
        call(&c, "notes.save", json!({ "meetingId": "gone", "text": "x", "baseVersion": 0 })).await.unwrap();
        setup(&c, &v, false).await;
        call(&c, "meetings.delete", json!({ "id": "gone" })).await.unwrap();
        assert!(wait_for(&mut events, "obsidian.written", 1500).await.is_none());
        assert!(!v.join("Meetings").exists(), "no file, no folder");
        assert!(stored(&c, "gone").is_null());
    }

    #[tokio::test]
    async fn a_failing_or_slow_write_never_blocks_the_core() {
        AFTER_STOP_MS.store(50, Ordering::SeqCst);
        let root = tempfile::tempdir().unwrap();
        let c = core(root.path());
        meeting(&c, "m1", "Sync", AT);
        // Failure: an event, nothing else.
        let gone = root.path().join("no-vault");
        call(&c, "settings.set", json!({ "key": "obsidian-config", "value": { "enabled": true, "vaultDir": gone } })).await.unwrap();
        let mut events = c.subscribe();
        c.obsidian_later("m1", Trigger::Finished);
        let e = wait_for(&mut events, "obsidian.written", 3000).await.expect("failed event");
        assert_eq!(e["status"], "failed");
        assert!(e["error"].as_str().unwrap().contains("missing"));
        assert!(!gone.exists());
        // A write that hangs: the core is not busy and can be shut down.
        let v = root.path().join("slow");
        std::fs::create_dir_all(&v).unwrap();
        setup(&c, &v, true).await;
        TEST_SLOW_MS.store(1500, Ordering::SeqCst);
        c.obsidian_later("m1", Trigger::Finished);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!c.is_busy(), "an automatic write is not busy work");
        let started = std::time::Instant::now();
        let status = call(&c, "core.status", json!({})).await.unwrap();
        assert_eq!(status["busy"], false);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn notetaker_config_defaults_and_render() {
        let def = config(&Value::Null);
        assert!(!def.notetaker_auto_export);
        assert_eq!(def.notetaker_subfolder, "Notetaker");

        let custom = config(&json!({
            "vaultDir": "/tmp/v",
            "notetakerAutoExport": true,
            "notetakerSubfolder": "  Mind Flow  "
        }));
        assert!(custom.notetaker_auto_export);
        assert_eq!(custom.notetaker_subfolder, "Mind Flow");

        let note = json!({
            "id": "nt-1",
            "title": "Morning \"Ideas\"\nLine 2",
            "startedAt": AT,
            "transcript": {
                "markdown": "## Main Idea\n\nDetailed prose paragraph."
            }
        });
        let segs = vec![
            json!({ "sequence": 1, "startMs": 65_000, "text": "second line\nwrapped" }),
            json!({ "sequence": 0, "startMs": 0, "text": "first line" }),
        ];
        let rendered = render_notetaker_note(&note, &segs);
        assert!(rendered.starts_with("---\ndate: \""));
        assert!(rendered.contains("title: \"Morning \\\"Ideas\\\" Line 2\"\n"));
        assert!(rendered.contains("type: \"notetaker\"\n"));
        assert!(rendered.contains("source: \"Local Transcribe\"\n---\n\n"));
        assert!(rendered.contains("## Main Idea\n\nDetailed prose paragraph.\n\n> [!note]- Raw transcript\n"));
        assert!(rendered.contains("> [00:00] first line\n> [01:05] second line\n> wrapped\n"));
    }
}
