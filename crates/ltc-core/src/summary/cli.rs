use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const RUN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct RunSpec<'a> {
    pub bin: &'a Path,
    pub args: &'a [&'a str],
    pub stdin: Option<&'a str>,
    pub current_dir: Option<PathBuf>,
    pub env_remove: &'a [&'a str],
    pub timeout: Duration,
}

pub(super) struct RunOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(super) enum RunError {
    Spawn(std::io::Error),
    Wait(std::io::Error),
    Timeout,
}

pub(super) fn discover_binary(
    env_var: &str,
    bin_name: &str,
    home_fallbacks: &[&[&str]],
) -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(env_var) {
        let pb = PathBuf::from(raw);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Some(pb) = crate::models::which(bin_name) {
        return Some(pb);
    }
    let home = crate::models::home_dir()?;
    home_fallbacks
        .iter()
        .map(|parts| parts.iter().fold(home.clone(), |p, part| p.join(part)))
        .find(|pb| pb.is_file())
}

pub(super) fn run_process(spec: RunSpec<'_>) -> Result<RunOutput, RunError> {
    let mut cmd = crate::proc::command(spec.bin);
    cmd.args(spec.args)
        .stdin(if spec.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = spec.current_dir {
        cmd.current_dir(dir);
    }
    for var in spec.env_remove {
        cmd.env_remove(var);
    }

    let mut child = cmd.spawn().map_err(RunError::Spawn)?;

    // Pipe I/O runs on dedicated threads to avoid filling OS pipe buffers and deadlocking.
    let stdin_handle = match (child.stdin.take(), spec.stdin) {
        (Some(mut pipe), Some(data)) => {
            let bytes = data.as_bytes().to_vec();
            Some(std::thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            }))
        }
        _ => None,
    };
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = pipe.read_to_string(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = pipe.read_to_string(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + spec.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(exit)) => break exit,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Wait(e));
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();

    Ok(RunOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

pub(super) fn probe_output(bin: &Path, args: &[&str]) -> Result<RunOutput, RunError> {
    run_process(RunSpec {
        bin,
        args,
        stdin: None,
        current_dir: None,
        env_remove: &[],
        timeout: PROBE_TIMEOUT,
    })
}

pub(super) struct TempTranscript {
    path: PathBuf,
}

impl TempTranscript {
    pub(super) fn create(prefix: &str, content: &str) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "local-transcribe-{prefix}-{}-{nanos}-{seq}.md",
            std::process::id(),
        ));
        std::fs::write(&path, content)
            .map_err(|e| format!("Failed to write transcript temp file: {e}"))?;
        Ok(Self { path })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTranscript {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some(&'[') => {
                    chars.next();
                    while let Some(&next) = chars.peek() {
                        chars.next();
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(&']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{07}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub(super) fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(String::from)
}

pub(super) fn error_snippet(text: &str) -> String {
    strip_ansi(text).trim().chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_sequences() {
        assert_eq!(strip_ansi("\u{1b}[32mok\u{1b}[0m"), "ok");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{07}plain"), "plain");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn first_line_skips_blanks() {
        assert_eq!(first_line("\n  \nopencode 1.2.3\nmore").as_deref(), Some("opencode 1.2.3"));
        assert_eq!(first_line("   \n"), None);
    }

    #[test]
    fn temp_transcript_roundtrip_and_cleanup() {
        let path;
        {
            let tmp = TempTranscript::create("test", "hello").expect("create");
            path = tmp.path().to_path_buf();
            assert_eq!(std::fs::read_to_string(&path).expect("read"), "hello");
        }
        assert!(!path.exists(), "temp file must be removed on drop");
    }
}
