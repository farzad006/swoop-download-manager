//! Named-pipe server the native-messaging host (`swoop-host.exe`) talks to.
//! Protocol: one JSON object per line in each direction. After
//! `{"type": "subscribe"}` a connection only carries what Swoop has to tell
//! the browser, as it happens: `{"event": "app" | "config" | "video", …}`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::broadcast::error::RecvError;

use crate::capture::handle_browser;
use crate::manager::Manager;

pub const PIPE_NAME: &str = r"\\.\pipe\swoop";

pub async fn serve(mgr: Arc<Manager>) {
    let closing = mgr.closing.clone();
    tokio::select! {
        _ = closing.cancelled() => {}
        _ = accept(mgr) => {}
    }
}

async fn accept(mgr: Arc<Manager>) {
    let mut server = listen(true).await;
    loop {
        if server.connect().await.is_err() {
            // Somebody came and was gone again before the line was up.
            let _ = server.disconnect();
            continue;
        }
        // The next line is there before this one is served: one without any
        // would look like Swoop isn't running.
        let next = listen(false).await;
        let conn = std::mem::replace(&mut server, next);
        tauri::async_runtime::spawn(handle(conn, mgr.clone()));
    }
}

/// Opens a line for the next browser, and doesn't give up on it: the last Swoop
/// may still be closing down and hold the name, or every line may be taken.
async fn listen(first: bool) -> NamedPipeServer {
    let mut told = false;
    loop {
        match ServerOptions::new().first_pipe_instance(first).create(PIPE_NAME) {
            Ok(s) => return s,
            Err(e) => {
                if !std::mem::replace(&mut told, true) {
                    log::warn!("browser pipe unavailable: {e}");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn handle(conn: NamedPipeServer, mgr: Arc<Manager>) {
    let (r, mut w) = tokio::io::split(conn);
    let mut lines = BufReader::new(r).lines();
    loop {
        // What came too late stays unread, and the helper sees that nobody took it.
        let line = tokio::select! {
            biased;
            _ = mgr.closing.cancelled() => return,
            l = lines.next_line() => l,
        };
        let Ok(Some(line)) = line else { return };
        let reply = match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(v) if v["type"] == "subscribe" => break,
            Ok(v) => handle_browser(&mgr, v).await,
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        if w.write_all(format!("{reply}\n").as_bytes()).await.is_err() {
            return;
        }
    }
    let mut events = mgr.events.subscribe();
    let mut line = json!({ "event": "app", "running": true, "version": env!("CARGO_PKG_VERSION"), "config": mgr.browser_config() }).to_string();
    loop {
        if w.write_all(format!("{line}\n").as_bytes()).await.is_err() {
            return;
        }
        line = loop {
            tokio::select! {
                _ = mgr.closing.cancelled() => return,
                l = lines.next_line() => if !matches!(l, Ok(Some(_))) { return },
                e = events.recv() => match e {
                    Ok(e) => break e,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
        };
    }
}
