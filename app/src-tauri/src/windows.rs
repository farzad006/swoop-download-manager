//! Swoop's windows. Building a WebView2 window and loading the page takes about
//! a second, so one hidden window is always kept loaded (the "spare") and
//! becomes the next pop-up, whatever it is: file info, video qualities, link
//! list or progress.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// What each open window shows (`progress-12`, `capture-<token>`, …) → its
/// label. The two differ once a spare is used or a window changes its content.
static SHOWING: std::sync::LazyLock<Mutex<HashMap<String, String>>> = std::sync::LazyLock::new(Default::default);
static SPARE: Mutex<Option<String>> = Mutex::new(None);

struct Look {
    title: &'static str,
    size: (f64, f64),
    /// As small as it can be made.
    min: (f64, f64),
    on_top: bool,
}

/// Its page makes it smaller when the details are hidden (Progress.tsx).
const PROGRESS: Look = Look { title: "Download progress", size: (560.0, 430.0), min: (460.0, 240.0), on_top: false };

fn look(kind: &str) -> Look {
    match kind {
        "capture" => Look { title: "Download file info", size: (600.0, 296.0), min: (520.0, 280.0), on_top: true },
        "video" => Look { title: "Download video", size: (600.0, 500.0), min: (480.0, 400.0), on_top: true },
        _ => Look { title: "Download links", size: (860.0, 600.0), min: (640.0, 400.0), on_top: true },
    }
}

fn window_showing(app: &AppHandle, what: &str) -> Option<WebviewWindow> {
    let label = SHOWING.lock().unwrap().get(what).cloned()?;
    app.get_webview_window(&label)
}

/// Shows a window in front. Windows only lets the program being used put its
/// windows on top, and that's the browser; one that was "always on top" for a
/// moment stays in front of it.
fn bring_up(w: &WebviewWindow, on_top: bool) {
    let _ = w.set_always_on_top(true);
    let _ = w.show();
    let _ = w.set_focus();
    if !on_top {
        let _ = w.set_always_on_top(false);
    }
}

/// Several pop-ups at once: each a little further down and right, so none
/// hides the one before.
fn step_aside(w: &WebviewWindow) {
    let others = SHOWING.lock().unwrap().values().filter(|l| *l != w.label()).count() as i32;
    if others > 0 {
        if let (Ok(at), Ok(scale)) = (w.outer_position(), w.scale_factor()) {
            let by = (f64::from(others % 8) * 28.0 * scale) as i32;
            let _ = w.set_position(PhysicalPosition::new(at.x + by, at.y + by));
        }
    }
}

/// Call only from async commands or spawned tasks: on Windows, building a
/// webview window from a synchronous command or event handler deadlocks.
fn open(app: &AppHandle, what: &str, route: &str, look: Look) -> tauri::Result<()> {
    if let Some(w) = window_showing(app, what) {
        let _ = w.unminimize();
        bring_up(&w, look.on_top);
        return Ok(());
    }
    if use_spare(app, what, route, &look) {
        return Ok(());
    }
    let w = WebviewWindowBuilder::new(app, what, WebviewUrl::App(format!("index.html#{route}").into()))
        .title(look.title)
        .inner_size(look.size.0, look.size.1)
        .min_inner_size(look.min.0, look.min.1)
        .always_on_top(true)
        .center()
        .focused(true)
        .build()?;
    SHOWING.lock().unwrap().insert(what.into(), w.label().into());
    step_aside(&w);
    if !look.on_top {
        let _ = w.set_always_on_top(false);
    }
    Ok(())
}

pub fn open_progress(app: &AppHandle, id: i64) -> tauri::Result<()> {
    open(app, &format!("progress-{id}"), &format!("/progress/{id}"), PROGRESS)
}

/// The same window for a download that's done, which has to stay open even
/// when "Download complete" windows are switched off.
pub fn open_finished(app: &AppHandle, id: i64) -> tauri::Result<()> {
    open(app, &format!("progress-{id}"), &format!("/progress/{id}/finished"), PROGRESS)
}

/// Capture, video and link-grabber dialogs, keyed by their pending token.
pub fn open_dialog(app: &AppHandle, route: &str, token: &str) -> tauri::Result<()> {
    open(app, &format!("{route}-{token}"), &format!("/{route}/{token}"), look(route))
}

/// The window that asked about a download carries on as its progress window
/// (the page switches itself over).
pub fn turn_into_progress(w: &WebviewWindow, id: i64) {
    let mut showing = SHOWING.lock().unwrap();
    showing.retain(|_, label| label != w.label());
    showing.insert(format!("progress-{id}"), w.label().into());
    drop(showing);
    let _ = w.set_title(PROGRESS.title);
    let _ = w.set_min_size(Some(LogicalSize::new(PROGRESS.min.0, PROGRESS.min.1)));
    let _ = w.set_size(LogicalSize::new(PROGRESS.size.0, PROGRESS.size.1));
    let _ = w.set_always_on_top(false);
}

/// A window is gone: returns the token of the dialog it was still showing.
pub fn closed(label: &str) -> Option<String> {
    SPARE.lock().unwrap().take_if(|l| l == label);
    let mut showing = SHOWING.lock().unwrap();
    let what = showing.iter().find(|(_, l)| *l == label).map(|(what, _)| what.clone())?;
    showing.remove(&what);
    let (kind, token) = what.split_once('-')?;
    (kind != "progress").then(|| token.to_string())
}

/// Starts loading a spare window (call from async code, like `open`).
pub fn warm_spare(app: &AppHandle) {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let label = format!("spare-{}", SEQ.fetch_add(1, Ordering::Relaxed));
    let built = WebviewWindowBuilder::new(app, &label, WebviewUrl::App("index.html#/spare".into()))
        .title("Swoop")
        .visible(false)
        .focused(false)
        .always_on_top(true)
        .build();
    if let Err(e) = built {
        log::warn!("couldn't prepare a spare window: {e}");
    }
}

/// The spare window reports in once it's listening for its content.
pub fn spare_ready(label: &str) {
    *SPARE.lock().unwrap() = Some(label.to_string());
}

fn use_spare(app: &AppHandle, what: &str, route: &str, look: &Look) -> bool {
    let Some(label) = SPARE.lock().unwrap().take() else { return false };
    let Some(w) = app.get_webview_window(&label) else { return false };
    if app.emit_to(label.as_str(), "spare-open", (label.as_str(), route)).is_err() {
        return false;
    }
    SHOWING.lock().unwrap().insert(what.into(), label);
    let _ = w.set_title(look.title);
    let _ = w.set_min_size(Some(LogicalSize::new(look.min.0, look.min.1)));
    let _ = w.set_size(LogicalSize::new(look.size.0, look.size.1));
    let _ = w.center();
    step_aside(&w);
    bring_up(&w, look.on_top);
    // The next one right after this one has drawn itself.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        warm_spare(&app);
    });
    true
}

/// "Connect your browsers" — `selected` are the ones ticked in the installer.
pub fn open_browsers(app: &AppHandle, selected: &[String]) -> tauri::Result<()> {
    let look = Look { title: "Connect Swoop to your browsers", size: (700.0, 640.0), min: (560.0, 440.0), on_top: false };
    open(app, "browsers", &format!("/browsers/{}", selected.join(",")), look)
}

pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}
