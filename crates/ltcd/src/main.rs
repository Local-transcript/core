//! `ltcd` — local-transcript-core, the background service.
//!
//! Serves the core API (`ltc_protocol`) on a local socket that only this user
//! can open. No TCP port: nothing on the network can reach it. One instance per
//! user; a second one exits at once. Normally started by the service manager
//! (`ltc service install`), or by a client that finds no core running.
use std::sync::Arc;

use ltc_core::core::{Core, CoreConfig};
use ltc_protocol::{codes, read_frame, write_frame, Frame, RpcError};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, Notify};

mod listener;

/// The answer to `core.shutdown {whenIdle}` while busy. Clients look for "busy".
const SHUTDOWN_REFUSED: &str = "The core is busy (transcribing or downloading); try again when it is idle.";

fn log(message: impl AsRef<str>) {
    eprintln!("ltcd: {}", message.as_ref());
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(pos) = args.iter().position(|a| a == "--mcp-look") {
        let Some(socket) = args.get(pos + 1) else {
            log("--mcp-look requires a socket path");
            std::process::exit(1);
        };
        if let Err(e) = ltc_core::run_mcp_look_bridge(std::path::Path::new(socket)) {
            log(e);
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("ltcd {}", ltc_core::core::VERSION);
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "ltcd {} — local-transcript-core service\n\n\
             Usage: ltcd            run in the foreground (the service manager does this)\n\n\
             Environment: LTC_SOCKET (socket path), LTC_DATA_DIR, LTC_MODELS_DIR,\n\
             WHISPER_CLI_PATH, LT_DIARIZE_DIR, LTC_MIRROR_DIR (meeting folders), LTC_CALENDAR_ALLOWED_HOSTS (restrict calendar hosts).\nManage the service with `ltc service install|status|uninstall`.",
            ltc_core::core::VERSION
        );
        return;
    }
    if let Err(e) = run().await {
        log(e);
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let socket = ltc_protocol::socket_path();
    let core = Core::open(CoreConfig::from_env())?;
    core.start_background();
    let listener = listener::Listener::bind(&socket).await?;
    log(format!("{} listening on {} (data: {})", ltc_core::core::VERSION, socket.display(), core.data_dir().display()));

    // `notify_one` keeps the signal until the loop below waits again;
    // `notify_waiters` would lose one that arrives between two waits.
    let shutdown = Arc::new(Notify::new());
    let stop = shutdown.clone();
    tokio::spawn(async move {
        wait_for_signal().await;
        stop.notify_one();
    });

    loop {
        tokio::select! {
            conn = listener.accept() => match conn {
                Ok((read, write)) => {
                    let (core, shutdown) = (core.clone(), shutdown.clone());
                    tokio::spawn(async move { serve(core, read, write, shutdown).await });
                }
                Err(e) => log(format!("accept failed: {e}")),
            },
            _ = shutdown.notified() => break,
        }
    }
    // A running recording is saved, never lost, when the core stops.
    core.finish_recording().await;
    // A running agent reply ends with the core and is kept as stopped.
    core.agent_shutdown().await;
    // Never leave `pactl subscribe` or the keep-awake helper behind.
    core.host_shutdown();
    core.emit("core.stopping", json!({}));
    // Let subscribers receive core.stopping.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    listener.close();
    log("stopped");
    Ok(())
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// One client connection: requests run concurrently, replies go out in the order they finish.
async fn serve<R, W>(core: Arc<Core>, read: R, mut write: W, shutdown: Arc<Notify>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let writer = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut write, &frame).await.is_err() {
                break;
            }
        }
    });

    let mut reader = BufReader::new(read);
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                let _ = tx.send(Frame::error(Value::Null, &RpcError::new(codes::PARSE_ERROR, e.to_string()))).await;
                break;
            }
        };
        let id = frame.header.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = frame.header.get("method").and_then(Value::as_str).map(str::to_string) else {
            let _ = tx.send(Frame::error(id, &RpcError::new(codes::INVALID_REQUEST, "missing method"))).await;
            continue;
        };
        let params = frame.header.get("params").cloned().unwrap_or(Value::Null);

        match method.as_str() {
            "events.subscribe" => {
                let types: Vec<String> = params
                    .get("types")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                let mut events = core.subscribe();
                let _ = tx.send(Frame::result(id, Value::Null)).await;
                let _ = tx.send(Frame::event(&json!({ "type": "core.started", "version": ltc_core::core::VERSION }))).await;
                let tx = tx.clone();
                tokio::spawn(async move {
                    loop {
                        match events.recv().await {
                            Ok(event) => {
                                let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
                                let wanted = types.is_empty() || types.iter().any(|t| kind == t || (t.ends_with('.') && kind.starts_with(t.as_str())));
                                if wanted && tx.send(Frame::event(&event)).await.is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                let _ = tx.send(Frame::event(&json!({ "type": "events.lagged", "missed": n }))).await;
                            }
                            Err(_) => break,
                        }
                    }
                });
            }
            "core.shutdown" => {
                let when_idle = params.get("whenIdle").and_then(Value::as_bool).unwrap_or(true);
                if when_idle && core.is_busy() {
                    let _ = tx.send(Frame::error(id, &RpcError::new(codes::BUSY, SHUTDOWN_REFUSED))).await;
                } else {
                    let _ = tx.send(Frame::result(id, Value::Null)).await;
                    shutdown.notify_one();
                }
            }
            _ => {
                let (core, tx) = (core.clone(), tx.clone());
                tokio::spawn(async move {
                    let reply = match core.call(&method, params, frame.binary).await {
                        Ok((result, Some(bytes))) => Frame::result(id, result).with_binary(bytes),
                        Ok((result, None)) => Frame::result(id, result),
                        Err(e) => Frame::error(id, &e),
                    };
                    let _ = tx.send(reply).await;
                });
            }
        }
    }
    drop(tx);
    let _ = writer.await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refused_shutdown_says_busy() {
        assert!(super::SHUTDOWN_REFUSED.contains("busy"));
    }
}
