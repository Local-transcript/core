//! Per-user settings, encrypted at rest.
//!
//! Semantics of `src-tauri/src/settings.rs` (`native_settings_load` /
//! `native_settings_set`: a JSON map, `null` = tombstone, atomic write + `.bak`
//! fallback), but the file is `settings.enc`: `"LTS1" || nonce(12) || ChaCha20-Poly1305(json)`
//! with a fresh random nonce per write, keyed by `EngineConfig.secret_key`.
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde_json::{Map, Value};

use crate::util::{lock, write_atomic};

const FILE_NAME: &str = "settings.enc";
const MAGIC: &[u8; 4] = b"LTS1";

/// Serializes writers (the file is tiny; one lock for all users is plenty).
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) const CANNOT_READ: &str = "Your settings file cannot be read, so nothing was saved. Check that you are allowed to open it, then try again.";

pub fn path(user_dir: &Path) -> PathBuf {
    user_dir.join(FILE_NAME)
}

fn backup(path: &Path) -> PathBuf {
    path.with_extension("enc.bak")
}

pub fn encrypt(key: &[u8; 32], map: &Map<String, Value>) -> Result<Vec<u8>, String> {
    let plain = serde_json::to_vec(map).map_err(|e| format!("Could not encode settings: {e}"))?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let sealed = cipher.encrypt(&nonce, plain.as_ref()).map_err(|_| "Could not encrypt settings.".to_string())?;
    let mut out = Vec::with_capacity(4 + 12 + sealed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

pub fn decrypt(key: &[u8; 32], bytes: &[u8]) -> Option<Map<String, Value>> {
    if bytes.len() < 4 + 12 + 16 || &bytes[..4] != MAGIC {
        return None;
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let plain = cipher.decrypt(Nonce::from_slice(&bytes[4..16]), &bytes[16..]).ok()?;
    match serde_json::from_slice::<Value>(&plain) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn read_file(path: &Path, key: &[u8; 32]) -> Option<Map<String, Value>> {
    decrypt(key, &std::fs::read(path).ok()?)
}

/// Every stored setting. A missing file is empty; a damaged one falls back to
/// the `.bak` written before the last change.
pub fn load(user_dir: &Path, key: &[u8; 32]) -> Map<String, Value> {
    let path = path(user_dir);
    read_file(&path, key).or_else(|| read_file(&backup(&path), key)).unwrap_or_default()
}

/// [`load`] for a step that happens once: an error while a file cannot be read,
/// so that neither the backup nor "nothing" passes for the settings.
pub fn try_load(user_dir: &Path, key: &[u8; 32]) -> std::io::Result<Map<String, Value>> {
    let path = path(user_dir);
    for file in [path.clone(), backup(&path)] {
        match std::fs::read(file) {
            Ok(bytes) => {
                if let Some(map) = decrypt(key, &bytes) {
                    return Ok(map);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Map::new())
}

/// The values as [`load`] gives them and whether [`set`] would take a change,
/// both from one read: false exactly when [`try_load`] is an error.
pub fn load_with_state(user_dir: &Path, key: &[u8; 32]) -> (Map<String, Value>, bool) {
    let path = path(user_dir);
    let mut readable = true;
    for file in [path.clone(), backup(&path)] {
        match std::fs::read(file) {
            Ok(bytes) => {
                if let Some(map) = decrypt(key, &bytes) {
                    return (map, readable);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => readable = false,
        }
    }
    (Map::new(), readable)
}

/// The settings a change builds on, or the sentence that says why none may be
/// saved now.
pub fn current(user_dir: &Path, key: &[u8; 32]) -> Result<Map<String, Value>, String> {
    try_load(user_dir, key).map_err(|e| {
        eprintln!("ltcd: could not read the settings: {e}");
        CANNOT_READ.to_string()
    })
}

fn store(user_dir: &Path, key: &[u8; 32], map: &Map<String, Value>) -> Result<(), String> {
    let path = path(user_dir);
    let bytes = encrypt(key, map)?;
    if path.is_file() {
        if read_file(&path, key).is_some() {
            let _ = std::fs::copy(&path, backup(&path));
        } else {
            // Unreadable (damaged / other key): keep it aside instead of overwriting.
            let _ = std::fs::rename(&path, path.with_extension("enc.unreadable"));
        }
    }
    write_atomic(&path, &bytes, Some(0o600))
}

/// Store one setting (`null` is kept as a tombstone, like the desktop file).
pub fn set(user_dir: &Path, key: &[u8; 32], name: &str, value: Value) -> Result<(), String> {
    if name.is_empty() || name.len() > 256 {
        return Err("Invalid settings key".into());
    }
    let _guard = lock(&WRITE_LOCK);
    // Not `load`: its fallback would write the backup, or nothing, over a file
    // that only cannot be read for now.
    let mut map = current(user_dir, key)?;
    if map.get(name) == Some(&value) {
        return Ok(());
    }
    map.insert(name.to_string(), value);
    store(user_dir, key, &map)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    const KEY: [u8; 32] = [7; 32];

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn colour(dir: &Path, colour: &str) {
        set(dir, &KEY, "appearance", json!(colour)).unwrap();
    }

    /// Saving while `blocked` cannot be read is refused and changes no file;
    /// once it can be read again, saving keeps the old settings.
    fn refused_until_readable(dir: &Path, blocked: &[PathBuf], files: &[PathBuf]) {
        let before: Vec<_> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
        blocked.iter().for_each(|p| mode(p, 0));
        let refused = set(dir, &KEY, "x", json!(1));
        blocked.iter().for_each(|p| mode(p, if p.is_dir() { 0o700 } else { 0o600 }));
        assert_eq!(refused, Err(CANNOT_READ.to_string()));
        for (file, bytes) in files.iter().zip(before) {
            assert_eq!(std::fs::read(file).unwrap(), bytes, "{}", file.display());
        }
        assert!(!path(dir).with_extension("enc.unreadable").exists());
        set(dir, &KEY, "x", json!(1)).unwrap();
        assert_eq!(load(dir, &KEY)["appearance"], json!("#ffd000"));
    }

    #[test]
    fn nothing_is_saved_while_the_settings_cannot_be_read() {
        // Running as root reads anything: nothing to show then.
        let probe = tempfile::NamedTempFile::new().unwrap();
        mode(probe.path(), 0);
        if std::fs::read(probe.path()).is_ok() {
            return;
        }
        // The file alone, the file and its backup, the whole data folder.
        for case in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            colour(dir.path(), "#ffd000");
            set(dir.path(), &KEY, "y", json!(2)).unwrap();
            let file = path(dir.path());
            let files = [file.clone(), backup(&file)];
            let blocked = [vec![file.clone()], files.to_vec(), vec![dir.path().to_path_buf()]];
            refused_until_readable(dir.path(), &blocked[case], &files);
        }
        // A damaged file with a backup that cannot be read.
        let dir = tempfile::tempdir().unwrap();
        let file = path(dir.path());
        std::fs::write(backup(&file), encrypt(&KEY, &Map::from_iter([("appearance".into(), json!("#ffd000"))])).unwrap()).unwrap();
        std::fs::write(&file, b"damaged").unwrap();
        let bak = backup(&file);
        mode(&bak, 0);
        let refused = set(dir.path(), &KEY, "x", json!(1));
        mode(&bak, 0o600);
        assert_eq!(refused, Err(CANNOT_READ.to_string()));
        assert_eq!(std::fs::read(&file).unwrap(), b"damaged");
        set(dir.path(), &KEY, "x", json!(1)).unwrap();
        assert_eq!(load(dir.path(), &KEY)["appearance"], json!("#ffd000"));
    }
}
