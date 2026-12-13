//! The per-user background service: systemd --user (Linux), a launchd agent
//! (macOS) or a logon task (Windows). It keeps the core running with no window
//! open, and restarts it after a crash.
use std::path::PathBuf;

use clap::Subcommand;
use ltc_core::proc::command;
use serde_json::json;

use crate::{output, CliError};

const UNIT: &str = "local-transcript-core.service";
const LABEL: &str = "io.localtranscript.core";
const TASK: &str = "Local Transcript Core";

#[derive(Subcommand)]
pub enum ServiceCmd {
    /// Install and start the service (runs at login from now on).
    Install,
    /// Stop and remove the service.
    Uninstall,
    /// Whether the service is installed and running.
    Status,
    /// Start the installed service.
    Start,
    /// Stop the service now (it starts again at the next login).
    Stop,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}

fn ltcd() -> Result<PathBuf, CliError> {
    let p = crate::autostart::ltcd_path();
    let p = if p.is_absolute() { p } else { which(&p).ok_or_else(|| CliError::Failed("ltcd was not found next to ltc or on PATH.".into()))? };
    std::fs::canonicalize(&p).map_err(|e| CliError::Failed(format!("{}: {e}", p.display())))
}

fn which(name: &std::path::Path) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

fn run_quiet(program: &str, args: &[&str]) -> Result<String, CliError> {
    let out = command(program)
        .args(args)
        .output()
        .map_err(|e| CliError::Failed(format!("Could not run {program}: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(CliError::Failed(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

fn definition_path() -> PathBuf {
    if cfg!(target_os = "macos") {
        home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
    } else {
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
        config.join("systemd/user").join(UNIT)
    }
}

pub fn systemd_unit(ltcd: &std::path::Path) -> String {
    format!(
        "[Unit]\nDescription=local-transcript-core (records and transcribes meetings)\n\
         After=pipewire.service pipewire-pulse.service pulseaudio.service\n\n\
         [Service]\nType=simple\nExecStart={}\nRestart=on-failure\nRestartSec=2\n\
         # Never kill a recording mid-write: let ltcd finish on SIGTERM.\nTimeoutStopSec=30\n\n\
         [Install]\nWantedBy=default.target\n",
        ltcd.display()
    )
}

pub fn launchd_plist(ltcd: &std::path::Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>Label</key><string>{LABEL}</string>\n\
         <key>ProgramArguments</key><array><string>{}</string></array>\n\
         <key>RunAtLoad</key><true/>\n\
         <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
         <key>ProcessType</key><string>Interactive</string>\n\
         </dict></plist>\n",
        ltcd.display()
    )
}

fn uid() -> String {
    command("id").arg("-u").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

pub fn run(cmd: ServiceCmd, json_out: bool) -> Result<(), CliError> {
    match cmd {
        ServiceCmd::Install => install(),
        ServiceCmd::Uninstall => uninstall(),
        ServiceCmd::Start => {
            if start_if_installed() { Ok(()) } else { Err(CliError::Failed("The service is not installed: run `ltc service install`.".into())) }
        }
        ServiceCmd::Stop => stop(),
        ServiceCmd::Status => {
            let (installed, running) = status();
            if json_out {
                output::print_json(&json!({ "installed": installed, "running": running, "definition": definition_path() }));
            } else {
                println!("service: {}{}", if installed { "installed" } else { "not installed" }, if running { ", running" } else { "" });
            }
            Ok(())
        }
    }
}

fn install() -> Result<(), CliError> {
    let ltcd = ltcd()?;
    if cfg!(windows) {
        let tr = format!("\"{}\"", ltcd.display());
        run_quiet("schtasks", &["/Create", "/TN", TASK, "/TR", &tr, "/SC", "ONLOGON", "/RL", "LIMITED", "/F"])?;
        run_quiet("schtasks", &["/Run", "/TN", TASK])?;
        return Ok(());
    }
    let path = definition_path();
    let text = if cfg!(target_os = "macos") { launchd_plist(&ltcd) } else { systemd_unit(&ltcd) };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| CliError::Failed(format!("{}: {e}", dir.display())))?;
    }
    std::fs::write(&path, text).map_err(|e| CliError::Failed(format!("Could not write {}: {e}", path.display())))?;
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", uid());
        let _ = run_quiet("launchctl", &["bootout", &domain, &path.to_string_lossy()]);
        run_quiet("launchctl", &["bootstrap", &domain, &path.to_string_lossy()])?;
    } else {
        run_quiet("systemctl", &["--user", "daemon-reload"])?;
        run_quiet("systemctl", &["--user", "enable", "--now", UNIT])?;
    }
    eprintln!("ltc: service installed ({}); the core now runs at login.", path.display());
    Ok(())
}

fn uninstall() -> Result<(), CliError> {
    if cfg!(windows) {
        let _ = run_quiet("schtasks", &["/End", "/TN", TASK]);
        return run_quiet("schtasks", &["/Delete", "/TN", TASK, "/F"]).map(|_| ());
    }
    let path = definition_path();
    if cfg!(target_os = "macos") {
        let _ = run_quiet("launchctl", &["bootout", &format!("gui/{}", uid()), &path.to_string_lossy()]);
    } else {
        let _ = run_quiet("systemctl", &["--user", "disable", "--now", UNIT]);
    }
    let _ = std::fs::remove_file(&path);
    if !cfg!(target_os = "macos") {
        let _ = run_quiet("systemctl", &["--user", "daemon-reload"]);
    }
    Ok(())
}

fn stop() -> Result<(), CliError> {
    if cfg!(windows) {
        return run_quiet("schtasks", &["/End", "/TN", TASK]).map(|_| ());
    }
    if cfg!(target_os = "macos") {
        return run_quiet("launchctl", &["kill", "SIGTERM", &format!("gui/{}/{LABEL}", uid())]).map(|_| ());
    }
    run_quiet("systemctl", &["--user", "stop", UNIT]).map(|_| ())
}

fn status() -> (bool, bool) {
    if cfg!(windows) {
        let out = run_quiet("schtasks", &["/Query", "/TN", TASK, "/FO", "CSV", "/NH"]);
        return (out.is_ok(), out.map(|o| o.contains("Running")).unwrap_or(false));
    }
    let installed = definition_path().is_file();
    let running = if cfg!(target_os = "macos") {
        run_quiet("launchctl", &["print", &format!("gui/{}/{LABEL}", uid())]).map(|o| o.contains("state = running")).unwrap_or(false)
    } else {
        run_quiet("systemctl", &["--user", "is-active", UNIT]).map(|o| o.trim() == "active").unwrap_or(false)
    };
    (installed, running)
}

/// Start the service if one is installed; false = none installed.
pub fn start_if_installed() -> bool {
    if cfg!(windows) {
        return run_quiet("schtasks", &["/Run", "/TN", TASK]).is_ok();
    }
    if !definition_path().is_file() {
        return false;
    }
    if cfg!(target_os = "macos") {
        run_quiet("launchctl", &["kickstart", &format!("gui/{}/{LABEL}", uid())]).is_ok()
    } else {
        run_quiet("systemctl", &["--user", "start", UNIT]).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_point_at_ltcd() {
        let p = std::path::Path::new("/opt/lt/ltcd");
        assert!(systemd_unit(p).contains("ExecStart=/opt/lt/ltcd\n"));
        assert!(systemd_unit(p).contains("WantedBy=default.target"));
        assert!(launchd_plist(p).contains("<string>/opt/lt/ltcd</string>"));
    }
}
