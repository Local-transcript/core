//! Start the core when a client finds none: the installed service if there is
//! one, otherwise `ltcd` detached in the background.
use std::path::PathBuf;
use std::time::Duration;

/// `ltcd` next to this executable (bundles, cargo builds), else on PATH.
pub fn ltcd_path() -> PathBuf {
    let name = if cfg!(windows) { "ltcd.exe" } else { "ltcd" };
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) {
        let beside = dir.join(name);
        if beside.is_file() {
            return beside;
        }
    }
    PathBuf::from(name)
}

/// A client pointed at its own core (`LTC_SOCKET` / `LTC_DATA_DIR`, as in
/// tests and scripts) starts `ltcd` with that environment, never the installed
/// service (which serves the default socket and data).
pub fn custom_core() -> bool {
    ["LTC_SOCKET", "LTC_DATA_DIR"].iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

pub async fn start_core() -> Result<(), String> {
    if custom_core() || !crate::service::start_if_installed() {
        let mut cmd = std::process::Command::new(ltcd_path());
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0); // outlive this terminal
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
        }
        cmd.spawn().map_err(|e| format!("Could not start ltcd ({}): {e}", ltcd_path().display()))?;
    }
    let path = ltc_protocol::socket_path();
    for _ in 0..50 {
        if ltc_protocol::client::Client::connect(&path).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("The core did not start within 5 s (socket {}).", path.display()))
}
