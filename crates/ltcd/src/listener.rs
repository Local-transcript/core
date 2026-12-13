//! The local socket: a Unix domain socket (0600, in a 0700 folder) or, on
//! Windows, a named pipe that only this user can open.
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
pub struct Listener {
    inner: tokio::net::UnixListener,
    path: PathBuf,
}

#[cfg(unix)]
impl Listener {
    pub async fn bind(path: &Path) -> Result<Self, String> {
        use std::os::unix::fs::PermissionsExt;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        if path.exists() {
            // Another core answering here? Then this one is not needed.
            if tokio::net::UnixStream::connect(path).await.is_ok() {
                return Err(format!("A core is already running on {}", path.display()));
            }
            std::fs::remove_file(path).map_err(|e| format!("Could not remove the stale socket {}: {e}", path.display()))?;
        }
        let inner = tokio::net::UnixListener::bind(path).map_err(|e| format!("Could not listen on {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Could not protect {}: {e}", path.display()))?;
        Ok(Self { inner, path: path.to_owned() })
    }

    pub async fn accept(&self) -> std::io::Result<(tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf)> {
        let (stream, _) = self.inner.accept().await?;
        Ok(stream.into_split())
    }

    pub fn close(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(windows)]
pub struct Listener {
    name: String,
    next: tokio::sync::Mutex<tokio::net::windows::named_pipe::NamedPipeServer>,
}

#[cfg(windows)]
impl Listener {
    pub async fn bind(path: &Path) -> Result<Self, String> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let name = path.to_string_lossy().into_owned();
        // first_pipe_instance fails when another core owns the name.
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)
            .map_err(|e| format!("Could not open the pipe {name} (is a core already running?): {e}"))?;
        Ok(Self { name, next: tokio::sync::Mutex::new(server) })
    }

    pub async fn accept(
        &self,
    ) -> std::io::Result<(
        tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeServer>,
        tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeServer>,
    )> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let mut next = self.next.lock().await;
        next.connect().await?;
        let fresh = ServerOptions::new().reject_remote_clients(true).create(&self.name)?;
        let connected = std::mem::replace(&mut *next, fresh);
        Ok(tokio::io::split(connected))
    }

    pub fn close(&self) {}
}
