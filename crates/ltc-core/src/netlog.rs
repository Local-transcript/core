//! Every network connection the core makes, each one started by the user,
//! kept on this machine (last 30 days, at most 300 entries) in the
//! `network-log` setting the UI shows under Storage & privacy → Network
//! activity. Nothing here is ever sent anywhere.
// Ported from local-transcript-ui src/platform/network-log.ts.
use std::path::PathBuf;
use std::sync::Mutex;

use ltc_protocol::RpcError;
use serde_json::{json, Value};

use crate::core::Core;
use crate::util::lock;

const KEEP_MS: i64 = 30 * 24 * 3600 * 1000;
const MAX: usize = 300;
const NOT_NOTED: &str = "Nothing was sent, because it could not be noted in Network activity. Check that you are allowed to open and change your settings file, and that the disk is not full, then try again.";
/// Finding the calendar server takes many requests in a row: one entry a server.
pub(crate) const CALENDAR_SEARCH: &str = "Looked for your calendar server";

/// Held from reading the log to saving it, so entries made together all stay.
static LOG_LOCK: Mutex<()> = Mutex::new(());

fn save(dir: PathBuf, key: [u8; 32], entry: Value, now: i64) -> Result<(), String> {
    let _guard = lock(&LOG_LOCK);
    let map = crate::settings::load(&dir, &key);
    let repeat = (entry["why"] == CALENDAR_SEARCH).then(|| (entry["host"].clone(), entry["sent"].clone()));
    let mut next = prepend(map.get("network-log").unwrap_or(&Value::Null), entry, now);
    if let (Some((host, sent)), Value::Array(rows)) = (repeat, &mut next) {
        let mut at = 0;
        rows.retain(|r| {
            at += 1;
            at == 1 || !(r["why"] == CALENDAR_SEARCH && r["host"] == host && r["sent"] == sent && now - r["at"].as_i64().unwrap_or(0) < 60_000)
        });
    }
    crate::settings::set(&dir, &key, "network-log", Value::String(next.to_string()))
}

fn entry_for(url_or_host: &str, why: &str, sent: &str) -> (Value, i64) {
    let now = crate::recording::now_ms() as i64;
    (json!({ "at": now, "host": host_of(url_or_host), "why": why, "sent": sent }), now)
}

pub fn host_of(url_or_host: &str) -> String {
    match url::Url::parse(url_or_host) {
        Ok(u) if u.host_str().is_some() => match u.port() {
            Some(p) => format!("{}:{p}", u.host_str().unwrap_or_default()),
            None => u.host_str().unwrap_or_default().to_string(),
        },
        _ => {
            let s = url_or_host.split("://").last().unwrap_or(url_or_host);
            // Without "https://" a login stays in front of the host: never noted.
            let host = s.split(['/', '?', '#']).next().and_then(|a| a.rsplit('@').next()).filter(|h| !h.is_empty());
            host.unwrap_or_else(|| url_or_host.rsplit('@').next().unwrap_or_default()).to_string()
        }
    }
}

fn on_this_computer(url_or_host: &str) -> bool {
    let url = if url_or_host.contains("://") { url_or_host.to_string() } else { format!("https://{url_or_host}") };
    url::Url::parse(&url).is_ok_and(|u| matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
}

/// The log with `entry` first (the setting may hold an array or its JSON text).
pub fn prepend(stored: &Value, entry: Value, now: i64) -> Value {
    let rows: Vec<Value> = match stored {
        Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
        Value::Array(a) => a.clone(),
        _ => Vec::new(),
    };
    let mut out = vec![entry];
    out.extend(rows.into_iter().filter(|r| r["at"].as_i64().is_some_and(|at| now - at < KEEP_MS)));
    out.truncate(MAX);
    Value::Array(out)
}

impl Core {
    /// Record a connection; best-effort. Stored as JSON text (what the UI's prefs expect).
    pub(crate) async fn log_network(&self, url_or_host: &str, why: &str, sent: &str) {
        let (entry, now) = entry_for(url_or_host, why, sent);
        self.emit("network.request", entry.clone());
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        let _ = tokio::task::spawn_blocking(move || save(dir, key, entry, now)).await;
    }

    /// Before a request that carries words or a login: without its entry it is
    /// refused. A server on this computer is used either way.
    pub(crate) async fn note_first(&self, url_or_host: &str, why: &str, sent: &str) -> Result<(), RpcError> {
        if on_this_computer(url_or_host) {
            self.log_network(url_or_host, why, sent).await;
            return Ok(());
        }
        self.record_network(url_or_host, why, sent).await.map_err(|e| {
            eprintln!("ltcd: could not note a network request: {e}");
            RpcError::failed(NOT_NOTED)
        })
    }

    /// Like [`Core::log_network`], for a connection that must not happen without
    /// its entry: an error means nothing was recorded or announced.
    pub(crate) async fn record_network(&self, url_or_host: &str, why: &str, sent: &str) -> Result<(), String> {
        let (entry, now) = entry_for(url_or_host, why, sent);
        let (dir, key, saved) = (self.ctx.user_dir.clone(), self.engine.config.secret_key, entry.clone());
        tokio::task::spawn_blocking(move || save(dir, key, saved, now)).await.map_err(|e| e.to_string())??;
        self.emit("network.request", entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_servers_are_on_this_computer() {
        for here in ["localhost", "localhost:8080/api", "http://127.0.0.1:1/v1", "https://[::1]:2"] {
            assert!(on_this_computer(here), "{here}");
        }
        for away in ["cal.example", "http://localhost.example", "https://127.0.0.1@evil.example", "api.anthropic.com (via Claude Code)", ""] {
            assert!(!on_this_computer(away), "{away}");
        }
    }

    #[test]
    fn hosts_and_retention() {
        assert_eq!(host_of("https://api.openai.com/v1"), "api.openai.com");
        assert_eq!(host_of("http://localhost:8080/api"), "localhost:8080");
        assert_eq!(host_of("api.anthropic.com (via Claude Code)"), "api.anthropic.com (via Claude Code)");
        for typed in ["bob:hunter2@cal.example/dav", "bob@x.example:hunter2@cal.example", "//bob:hunter2@cal.example"] {
            assert!(!host_of(typed).contains("hunter2"), "{typed} -> {}", host_of(typed));
        }
        assert_eq!(host_of("bob:hunter2@cal.example/dav"), "cal.example");
        assert_eq!(host_of("cal.example/dav/bob@x.example/"), "cal.example");
        assert_eq!(host_of("bob:hunter2@"), "");
        let now = KEEP_MS * 2;
        let old = json!([{ "at": 1, "host": "x" }, { "at": now - 5, "host": "y" }]).to_string();
        let out = prepend(&Value::String(old), json!({ "at": now, "host": "z" }), now);
        assert_eq!(out.as_array().unwrap().iter().map(|r| r["host"].as_str().unwrap()).collect::<Vec<_>>(), ["z", "y"]);
    }
}
