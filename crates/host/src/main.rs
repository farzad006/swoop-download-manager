//! Native-messaging host for the Swoop browser extension.
//!
//! Browsers start this process and talk to it over stdio (4-byte native-endian
//! length + JSON). Each message is relayed as one line to the Swoop app over
//! the `\\.\pipe\swoop` named pipe, and the app's one-line reply goes back,
//! carrying the message's `id` if it had one. The extension keeps one such
//! process running (`connectNative`), so messages are handled side by side: a
//! click that has to wait for Swoop to start doesn't hold up the next one.
//!
//! `{"type": "subscribe"}` turns on the other direction: whatever the app has
//! to tell the browser (changed settings, a video it finished looking up) is
//! passed on as it happens, across restarts of the app.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const PIPE: &str = r"\\.\pipe\swoop";
const MAX_MESSAGE: u32 = 64 * 1024 * 1024;
/// How long Swoop may take to start before a message gives up on it.
const START_LIMIT: Duration = Duration::from_secs(20);

fn read_message(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_ne_bytes(len);
    if len > MAX_MESSAGE {
        return Err(io::Error::other("message too large"));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_message(w: &mut impl Write, v: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(v)?;
    // One write: messages from several threads must not mix.
    let mut out = Vec::with_capacity(bytes.len() + 4);
    out.extend_from_slice(&(bytes.len() as u32).to_ne_bytes());
    out.extend_from_slice(&bytes);
    w.write_all(&out)?;
    w.flush()
}

/// Sends a message to the browser; false when the browser is gone.
fn tell_browser(v: &Value) -> bool {
    static OUT: Mutex<()> = Mutex::new(());
    let _one = OUT.lock().unwrap_or_else(|e| e.into_inner());
    write_message(&mut io::stdout().lock(), v).is_ok()
}

/// Opens the pipe to the app. No pipe means the app isn't running, and that is
/// known at once; a busy one (every line taken for a moment) is tried again.
fn connect() -> io::Result<File> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match OpenOptions::new().read(true).write(true).open(PIPE) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            r => return r,
        }
    }
}

/// Connects to the app, starting it first if `launch` says so.
fn connect_or_launch(launch: bool) -> io::Result<File> {
    match connect() {
        Err(_) if launch => {}
        r => return r,
    }
    let deadline = Instant::now() + START_LIMIT;
    loop {
        keep_starting()?;
        match connect() {
            Ok(f) => return Ok(f),
            Err(e) if Instant::now() > deadline => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn app_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let dirs = [dir.clone(), dir.parent().map(PathBuf::from).unwrap_or(dir)];
    dirs.iter().flat_map(|d| [d.join("Swoop.exe"), d.join("swoop.exe")]).find(|p| p.is_file())
}

/// The Swoop this process started last.
struct Started {
    app: Child,
    at: Instant,
    /// How often in a row.
    times: u32,
}

/// Starts the app, unless the one started for another message is on its way.
/// One that has ended by now met the last Swoop, which was still closing down
/// (there's only ever one): it's started again, each time a little later.
fn keep_starting() -> io::Result<()> {
    static LAST: Mutex<Option<Started>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let mut times = 1;
    if let Some(s) = last.as_mut() {
        let wait = Duration::from_millis(250) * s.times;
        if s.at.elapsed() < wait || matches!(s.app.try_wait(), Ok(None)) {
            return Ok(());
        }
        if s.at.elapsed() < wait * 4 {
            times = s.times + 1;
        }
    }
    *last = Some(Started { app: launch_app()?, at: Instant::now(), times });
    Ok(())
}

fn launch_app() -> io::Result<Child> {
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let exe = app_exe().ok_or_else(|| io::Error::other("Swoop.exe not found next to swoop-host.exe"))?;
    // Browsers run hosts inside a job object; break away so the app outlives us.
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    Command::new(&exe)
        .arg("--background")
        .creation_flags(base | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .or_else(|_| Command::new(&exe).arg("--background").creation_flags(base).spawn())
}

/// Whether a message is worth starting Swoop for: a real download, or the
/// extension asking for it (`launch`, sent when the browser starts so the
/// first click finds Swoop ready). Anything else just reports "not running".
fn starts_app(msg: &Value) -> bool {
    matches!(msg["type"].as_str(), Some("download" | "video" | "links")) || msg["launch"] == true
}

fn relay(msg: &Value) -> Value {
    let line = format!("{msg}\n");
    let starts = starts_app(msg);
    // A Swoop that hangs up without an answer is quitting. What it's worth
    // starting for then goes to the next one.
    let mut again = starts;
    loop {
        let mut pipe = match connect_or_launch(starts) {
            Ok(p) => p,
            Err(e) => return json!({ "ok": false, "running": false, "error": format!("Swoop is not running ({e})") }),
        };
        let sent = pipe.write_all(line.as_bytes()).and_then(|_| pipe.flush());
        let mut reply = String::new();
        match sent.and_then(|_| BufReader::new(pipe).read_line(&mut reply)) {
            Ok(n) if n > 0 => return serde_json::from_str(&reply).unwrap_or_else(|e| json!({ "ok": false, "error": e.to_string() })),
            _ if std::mem::take(&mut again) => {}
            Ok(_) => return json!({ "ok": false, "error": "Swoop closed the connection" }),
            Err(e) => return json!({ "ok": false, "error": e.to_string() }),
        }
    }
}

/// The reply with the message's own `id`, so the extension can tell which of
/// its messages it answers.
fn with_id(mut reply: Value, msg: &Value) -> Value {
    if let (Some(id), Some(r)) = (msg.get("id"), reply.as_object_mut()) {
        r.insert("id".into(), id.clone());
    }
    reply
}

/// Passes the app's own messages on to the browser for as long as both live.
fn watch_app() {
    let mut running = false;
    loop {
        if let Ok(mut pipe) = connect() {
            if pipe.write_all(b"{\"type\":\"subscribe\"}\n").and_then(|_| pipe.flush()).is_ok() {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    // An older app answers with an error instead; ignore it.
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if v.get("event").is_none() {
                        continue;
                    }
                    running = true;
                    if !tell_browser(&v) {
                        return;
                    }
                }
            }
            if std::mem::take(&mut running) && !tell_browser(&json!({ "event": "app", "running": false })) {
                return;
            }
        }
        // Looking for a pipe that isn't there costs next to nothing.
        thread::sleep(Duration::from_millis(500));
    }
}

fn main() {
    let mut stdin = io::stdin().lock();
    let mut busy: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut watching = false;
    // One message per process (sendNativeMessage) or many (connectNative).
    while let Ok(Some(raw)) = read_message(&mut stdin) {
        busy.retain(|t| !t.is_finished());
        let msg = match serde_json::from_slice::<Value>(&raw) {
            Ok(m) => m,
            Err(e) => {
                tell_browser(&json!({ "ok": false, "error": format!("bad message: {e}") }));
                continue;
            }
        };
        if msg["type"] == "subscribe" {
            tell_browser(&with_id(json!({ "ok": true }), &msg));
            if !std::mem::replace(&mut watching, true) {
                thread::spawn(watch_app);
            }
            continue;
        }
        busy.push(thread::spawn(move || {
            tell_browser(&with_id(relay(&msg), &msg));
        }));
    }
    // The browser is closing; a download handed over just now still goes through.
    for t in busy {
        let _ = t.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trip() {
        let mut buf = Vec::new();
        let v = json!({ "type": "ping", "x": "é" });
        write_message(&mut buf, &v).unwrap();
        let len = u32::from_ne_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(len, buf.len() - 4);
        let mut r = io::Cursor::new(buf);
        let back: Value = serde_json::from_slice(&read_message(&mut r).unwrap().unwrap()).unwrap();
        assert_eq!(back, v);
        assert!(read_message(&mut r).unwrap().is_none(), "EOF ends the loop");
    }

    #[test]
    fn replies_carry_the_messages_id() {
        let reply = json!({ "ok": true });
        assert_eq!(with_id(reply.clone(), &json!({ "type": "ping", "id": 7 })), json!({ "ok": true, "id": 7 }));
        assert_eq!(with_id(reply.clone(), &json!({ "type": "ping" })), reply, "one-off messages have none");
    }

    #[test]
    fn only_downloads_and_explicit_requests_start_swoop() {
        for t in ["download", "video", "links"] {
            assert!(starts_app(&json!({ "type": t })), "{t}");
        }
        for t in ["ping", "config", "hello", "video-prefetch"] {
            assert!(!starts_app(&json!({ "type": t })), "{t}");
        }
        assert!(starts_app(&json!({ "type": "hello", "launch": true })), "asked for when the browser starts");
        assert!(!starts_app(&json!({ "type": "hello", "launch": false })));
    }
}
