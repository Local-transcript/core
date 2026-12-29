//! The core's work with the host system, all read-only or reversible:
//! - the sound-server log while recording (Linux `pactl subscribe` + default
//!   device / card profile snapshots: explains Bluetooth call-mode switches
//!   and devices dropping out); started and stopped with each recording, kept
//!   on the meeting as `soundServerLog`;
//! - keeping the computer awake while recording (setting `recording-prefs`
//!   keepAwake, or `power.keepAwake`);
//! - storage usage of the data, models and meeting folders;
//! - Thunderbird calendar settings for calendar auto-detection (only the
//!   calendar-registry and mail-server lines of prefs.js; never passwords).
// Ported from local-transcript-ui src-tauri/src/{audio_diag,system,calendar_detect}.rs.
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ltc_protocol::RpcError;
use serde::Serialize;
use serde_json::{json, Value};

use crate::core::Core;
use crate::util::lock;

/// Bounded log: a pathological sound server must not grow it without limit.
const MAX_EVENTS: usize = 300;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CardState {
    pub name: String,
    pub description: String,
    pub profile: String,
    pub codec: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioSnapshot {
    pub default_sink: Option<String>,
    pub default_source: Option<String>,
    pub cards: Vec<CardState>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDiagEvent {
    pub at_ms: u64,
    pub event: String,
    pub snapshot: Option<AudioSnapshot>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDiagLog {
    pub server: Option<String>,
    pub start: AudioSnapshot,
    pub events: Vec<AudioDiagEvent>,
    pub dropped: usize,
}

struct SoundLog {
    child: Child,
    log: Arc<Mutex<AudioDiagLog>>,
}

#[derive(Default)]
pub struct HostState {
    sound: Mutex<Option<SoundLog>>,
    /// The log of the recording that just stopped (a client asks after Stop).
    last_sound: Mutex<Option<AudioDiagLog>>,
    awake: Mutex<Option<Child>>,
}

fn pactl(args: &[&str]) -> Option<String> {
    let out = crate::proc::command("pactl").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn parse_info(info: &str) -> (Option<String>, Option<String>, Option<String>) {
    let field = |key: &str| {
        info.lines()
            .find_map(|l| l.trim().strip_prefix(key).map(|v| v.trim().to_string()))
            .filter(|v| !v.is_empty())
    };
    (field("Server Name:"), field("Default Sink:"), field("Default Source:"))
}

/// Cards from `pactl list cards` (text: `-f json` needs PulseAudio 16+).
pub fn parse_cards(list: &str) -> Vec<CardState> {
    let mut cards: Vec<CardState> = Vec::new();
    for raw in list.lines() {
        let line = raw.trim();
        if line.starts_with("Card #") {
            cards.push(CardState { name: String::new(), description: String::new(), profile: String::new(), codec: None });
            continue;
        }
        let Some(card) = cards.last_mut() else { continue };
        let prop = |key: &str| {
            line.strip_prefix(key)
                .map(|v| v.trim().trim_start_matches('=').trim().trim_matches('"').to_string())
        };
        if let Some(v) = line.strip_prefix("Name:") {
            card.name = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Active Profile:") {
            card.profile = v.trim().to_string();
        } else if let Some(v) = prop("device.description") {
            if card.description.is_empty() {
                card.description = v;
            }
        } else if let Some(v) = prop("api.bluez5.codec") {
            card.codec = Some(v);
        }
    }
    cards.retain(|c| !c.name.is_empty());
    cards
}

fn snapshot() -> AudioSnapshot {
    let (_, default_sink, default_source) = pactl(&["info"]).map(|i| parse_info(&i)).unwrap_or((None, None, None));
    let cards = pactl(&["list", "cards"]).map(|l| parse_cards(&l)).unwrap_or_default();
    AudioSnapshot { default_sink, default_source, cards }
}

/// Events worth logging: default-device changes (server), profile switches
/// (card), and outputs/inputs appearing or disappearing.
pub fn interesting(line: &str) -> bool {
    line.contains(" on server")
        || line.contains(" on card ")
        || ((line.contains("'new'") || line.contains("'remove'")) && (line.contains(" on sink #") || line.contains(" on source #")))
}




fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Thunderbird roots that hold `profiles.ini` on each OS (incl. Snap/Flatpak).
fn thunderbird_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".thunderbird"));
        roots.push(home.join("snap/thunderbird/common/.thunderbird"));
        roots.push(home.join(".var/app/org.mozilla.Thunderbird/.thunderbird"));
        roots.push(home.join("Library/Thunderbird"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(appdata).join("Thunderbird"));
    }
    roots
}

/// Profile dirs listed in `profiles.ini` (`Path=` + `IsRelative=`).
fn profiles_from_ini(root: &Path, ini: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut path: Option<String> = None;
    let mut relative = true;
    let flush = |path: &mut Option<String>, relative: bool, out: &mut Vec<PathBuf>| {
        if let Some(p) = path.take() {
            let p = p.replace('/', std::path::MAIN_SEPARATOR_STR);
            out.push(if relative { root.join(p) } else { PathBuf::from(p) });
        }
    };
    for line in ini.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            flush(&mut path, relative, &mut out);
            relative = true;
        } else if let Some(v) = line.strip_prefix("Path=") {
            path = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("IsRelative=") {
            relative = v.trim() != "0";
        }
    }
    flush(&mut path, relative, &mut out);
    out
}

fn wanted_pref(line: &str) -> bool {
    let l = line.trim_start();
    l.starts_with("user_pref(\"calendar.registry.")
        || (l.starts_with("user_pref(\"mail.server.server")
            && (l.contains(".hostname\"") || l.contains(".userName\"") || l.contains(".type\"")))
}

/// Filter `prefs.js` down to the lines detection needs.
pub fn filter_prefs(prefs: &str) -> Vec<String> {
    prefs
        .lines()
        .filter(|l| wanted_pref(l))
        .map(|l| l.trim().to_string())
        .collect()
}

fn scan_profiles() -> Vec<ThunderbirdProfile> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut out = Vec::new();
    for root in thunderbird_roots() {
        let mut dirs = match fs::read_to_string(root.join("profiles.ini")) {
            Ok(ini) => profiles_from_ini(&root, &ini),
            Err(_) => Vec::new(),
        };
        // Fallback: any `Profiles/*` dir with a prefs.js.
        if let Ok(entries) = fs::read_dir(root.join("Profiles")) {
            dirs.extend(entries.flatten().map(|e| e.path()));
        }
        for dir in dirs {
            let canonical = fs::canonicalize(&dir).unwrap_or(dir.clone());
            if seen.contains(&canonical) {
                continue;
            }
            let Ok(prefs) = fs::read_to_string(dir.join("prefs.js")) else {
                continue;
            };
            seen.push(canonical);
            let lines = filter_prefs(&prefs);
            if lines.is_empty() {
                continue;
            }
            let profile = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push(ThunderbirdProfile { profile, lines });
        }
    }
    out
}


#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThunderbirdProfile {
    pub profile: String,
    pub lines: Vec<String>,
}


fn start_sound_log(state: &HostState) -> Option<AudioSnapshot> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    stop_sound_log(state);
    let info = pactl(&["info"])?;
    let (server, _, _) = parse_info(&info);
    let start = snapshot();
    let mut child = crate::proc::command("pactl").arg("subscribe").stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let stdout = child.stdout.take()?;
    let log = Arc::new(Mutex::new(AudioDiagLog { server, start: start.clone(), events: Vec::new(), dropped: 0 }));
    let sink = Arc::clone(&log);
    let began = Instant::now();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if !interesting(&line) {
                continue;
            }
            let needs_state = line.contains(" on server") || line.contains(" on card ");
            let state = needs_state.then(snapshot);
            let mut log = lock(&sink);
            if log.events.len() >= MAX_EVENTS {
                log.dropped += 1;
                continue;
            }
            // Snapshots that did not change are noise (servers emit many 'change's).
            let last = log.events.iter().rev().find_map(|e| e.snapshot.as_ref()).unwrap_or(&log.start);
            if needs_state && state.as_ref() == Some(last) {
                continue;
            }
            log.events.push(AudioDiagEvent { at_ms: began.elapsed().as_millis() as u64, event: line.trim().to_string(), snapshot: state });
        }
    });
    *lock(&state.sound) = Some(SoundLog { child, log });
    *lock(&state.last_sound) = None;
    Some(start)
}

fn stop_sound_log(state: &HostState) -> Option<AudioDiagLog> {
    let mut session = lock(&state.sound).take()?;
    let _ = session.child.kill();
    let _ = session.child.wait();
    let log = lock(&session.log).clone();
    *lock(&state.last_sound) = Some(log.clone());
    Some(log)
}

fn peek_sound_log(state: &HostState) -> Option<AudioDiagLog> {
    match lock(&state.sound).as_ref() {
        Some(s) => Some(lock(&s.log).clone()),
        None => lock(&state.last_sound).clone(),
    }
}

/// While on, the OS does not sleep (or suspend on lid close). Best-effort.
fn keep_awake(state: &HostState, on: bool) -> Result<bool, String> {
    let mut slot = lock(&state.awake);
    if let Some(mut child) = slot.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if !on {
        return Ok(false);
    }
    let child = if cfg!(target_os = "linux") {
        crate::proc::command("systemd-inhibit")
            .args(["--what=idle:sleep:handle-lid-switch", "--who=Local Transcribe", "--why=Recording a meeting", "--mode=block", "sleep", "infinity"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    } else if cfg!(target_os = "macos") {
        crate::proc::command("caffeinate").args(["-dims"]).spawn()
    } else {
        crate::proc::command("powershell")
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "$s='[DllImport(\"kernel32.dll\")] public static extern uint SetThreadExecutionState(uint f);';\
                 $t=Add-Type -MemberDefinition $s -Name P -Namespace W -PassThru;\
                 while($true){ [void]$t::SetThreadExecutionState(0x80000041); Start-Sleep 30 }",
            ])
            .spawn()
    };
    match child {
        Ok(c) => {
            *slot = Some(c);
            Ok(true)
        }
        Err(e) => Err(format!("Could not keep the computer awake: {e}")),
    }
}

fn dir_size(dir: &Path, filter: &dyn Fn(&Path) -> bool) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut total = 0;
    for e in entries.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        let path = e.path();
        if meta.is_dir() {
            total += dir_size(&path, filter);
        } else if filter(&path) {
            total += meta.len();
        }
    }
    total
}

fn is_audio(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("ogg" | "opus" | "webm" | "mp4" | "m4a" | "wav" | "mp3" | "flac" | "aac")
    )
}

/// `df -Pk` → available bytes (4th column of the last line).
pub fn parse_df(text: &str) -> Option<u64> {
    let line = text.lines().rfind(|l| !l.trim().is_empty())?;
    let kb: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024)
}

fn free_space(path: &Path) -> Option<u64> {
    // The folder may not exist yet: measure the nearest existing parent.
    let mut p = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    if cfg!(windows) {
        let drive = p.to_string_lossy().chars().next()?;
        let out = crate::proc::command("powershell").args(["-NoProfile", "-Command", &format!("(Get-PSDrive -Name {drive}).Free")]).output().ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    } else {
        let out = crate::proc::command("df").arg("-Pk").arg(&p).output().ok()?;
        parse_df(&String::from_utf8_lossy(&out.stdout))
    }
}

impl Core {
    /// recording.start: the sound-server log, and keep-awake when the user asked for it.
    pub(crate) async fn host_recording_started(&self) {
        let settings = self.settings_map().await;
        let prefs = match &settings["recording-prefs"] {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            v => v.clone(),
        };
        let awake = prefs["keepAwake"] == true;
        let host = self.host.clone();
        let _ = tokio::task::spawn_blocking(move || {
            start_sound_log(&host);
            if awake {
                let _ = keep_awake(&host, true);
            }
        })
        .await;
    }

    /// recording.stop: end both; the log is returned (and kept for clients).
    pub(crate) async fn host_recording_stopped(&self) -> Option<AudioDiagLog> {
        let host = self.host.clone();
        tokio::task::spawn_blocking(move || {
            let _ = keep_awake(&host, false);
            stop_sound_log(&host)
        })
        .await
        .ok()
        .flatten()
    }

    pub fn host_shutdown(&self) {
        stop_sound_log(&self.host);
        let _ = keep_awake(&self.host, false);
    }

    pub(crate) async fn host_methods(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let host = self.host.clone();
        let blocking = |f: Box<dyn FnOnce() -> Value + Send>| async move { tokio::task::spawn_blocking(f).await.map_err(|e| RpcError::failed(e.to_string())) };
        match method {
            // The log runs with every recording; start/stop exist for clients that
            // record elsewhere (the webview fallback).
            "audio.soundLogStart" => blocking(Box::new(move || json!(start_sound_log(&host)))).await,
            "audio.soundLogPeek" => Ok(json!(peek_sound_log(&host))),
            "audio.soundLogStop" => blocking(Box::new(move || json!(stop_sound_log(&host).or_else(|| lock(&host.last_sound).clone())))).await,
            "power.keepAwake" => {
                let on = params["on"] == true;
                tokio::task::spawn_blocking(move || keep_awake(&host, on)).await.map_err(|e| RpcError::failed(e.to_string()))?.map(|v| json!(v)).map_err(RpcError::failed)
            }
            "storage.usage" => {
                let (data, models, folder) = (self.ctx.user_dir.clone(), self.engine.models_dir(), self.mirror_root().await);
                blocking(Box::new(move || {
                    let audio = dir_size(&crate::recordings::root(&data), &|_| true)
                        + dir_size(&crate::notetaker::audio_root(&data), &|_| true);
                    json!({
                        "audioBytes": audio,
                        "modelBytes": dir_size(&models, &|p| p.extension().is_some_and(|e| e == "bin" || e == "onnx")),
                        "textBytes": dir_size(&folder, &|p| !is_audio(p)),
                        "freeBytes": free_space(&folder).or_else(|| free_space(&data)),
                        "folder": folder.to_string_lossy(),
                        "dataFolder": data.to_string_lossy(),
                    })
                }))
                .await
            }
            "calendar.thunderbird" => blocking(Box::new(|| json!(scan_profiles()))).await,
            _ => Err(RpcError::new(ltc_protocol::codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cards_info_and_events() {
        let cards = parse_cards("Card #77\n\tName: bluez_card.AA\n\tProperties:\n\t\tdevice.description = \"WH-1000XM4\"\n\t\tapi.bluez5.codec = \"msbc\"\n\tActive Profile: headset-head-unit\n");
        assert_eq!(cards[0].profile, "headset-head-unit");
        assert_eq!(cards[0].codec.as_deref(), Some("msbc"));
        let info = "Server Name: PulseAudio (on PipeWire 1.6.8)\nDefault Sink: a\nDefault Source: b\n";
        assert_eq!(parse_info(info), (Some("PulseAudio (on PipeWire 1.6.8)".into()), Some("a".into()), Some("b".into())));
        assert!(interesting("Event 'change' on card #77"));
        assert!(!interesting("Event 'change' on sink #60"));
        assert_eq!(parse_df("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 100 50 40 50% /\n"), Some(40 * 1024));
    }

    #[test]
    fn thunderbird_prefs_are_filtered() {
        let prefs = "user_pref(\"calendar.registry.abc.uri\", \"https://cal\");\nuser_pref(\"mail.server.server1.hostname\", \"imap.x\");\nuser_pref(\"mail.server.server1.password\", \"no\");\nuser_pref(\"other\", 1);\n";
        let lines = filter_prefs(prefs);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| !l.contains("password")));
        let root = Path::new("/tb");
        assert_eq!(profiles_from_ini(root, "[Profile0]\nPath=Profiles/a.default\nIsRelative=1\n[Profile1]\nPath=/abs/b\nIsRelative=0\n"), vec![root.join("Profiles/a.default".replace('/', std::path::MAIN_SEPARATOR_STR)), PathBuf::from("/abs/b")]);
    }
}
