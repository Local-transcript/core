//! Where the core keeps things on this computer.
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}

fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The core's own data: `meetings.db`, `recordings/`, `settings.enc`, `secret.key`.
pub fn data_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        home().join("Library/Application Support/Local Transcript Core")
    } else if cfg!(windows) {
        env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData/Local")).join("Local Transcript Core")
    } else {
        env_dir("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local/share")).join("local-transcript-core")
    }
}

/// The desktop app's model folder, shared so a 550 MB model is downloaded once.
pub fn desktop_models_dir() -> Option<PathBuf> {
    let dir = if cfg!(target_os = "macos") {
        home().join("Library/Application Support/Local Transcribe/models")
    } else if cfg!(windows) {
        env_dir("LOCALAPPDATA")?.join("Local Transcribe").join("models")
    } else {
        home().join(".local/share/local-transcribe/models")
    };
    Some(dir)
}

/// The key that encrypts settings at rest: `<data_dir>/secret.key` (0600),
/// created on first use. Losing it loses saved tokens, never meetings.
pub fn secret_key(data_dir: &Path) -> Result<[u8; 32], String> {
    use base64::Engine as _;
    use chacha20poly1305::aead::{KeyInit, OsRng};
    let path = data_dir.join("secret.key");
    let engine = base64::engine::general_purpose::STANDARD;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let bytes = engine.decode(text.trim()).map_err(|_| format!("{} is damaged", path.display()))?;
            bytes.try_into().map_err(|_| format!("{} is damaged", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = chacha20poly1305::ChaCha20Poly1305::generate_key(&mut OsRng);
            crate::util::write_atomic(&path, engine.encode(key).as_bytes(), Some(0o600))?;
            restrict(&path);
            Ok(key.into())
        }
        Err(e) => Err(format!("Could not read {}: {e}", path.display())),
    }
}

/// Owner-only permissions (Unix); a no-op elsewhere.
pub fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = path;
}
