use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_opener::OpenerExt;

use crate::background;
use crate::browsers;
use crate::capture::{self, MediaStream, Pending, VideoCapture};
use crate::manager::Manager;
use crate::model::{DownloadRecord, Kind, NewDownload, Queue, Settings};
use crate::prompt::Decision;
use crate::video::{self, VideoInfo};

type Mgr<'a> = State<'a, Arc<Manager>>;
type Res<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

#[tauri::command]
pub fn list_downloads(mgr: Mgr) -> Res<Vec<DownloadRecord>> {
    mgr.list().map_err(err)
}

#[tauri::command]
pub fn get_download(mgr: Mgr, id: i64) -> Res<Option<DownloadRecord>> {
    let rec = mgr.db().get(id).map_err(err)?;
    Ok(rec.map(|d| DownloadRecord { hidden: mgr.is_hidden(d.id), ..d }))
}

/// Links picked in the link grabber. Their names come from the addresses, so
/// the server's own win; and one window per file would be too many.
#[tauri::command]
pub fn add_many(mgr: Mgr, downloads: Vec<NewDownload>, start: bool) -> Res<Vec<i64>> {
    let show = downloads.len() == 1;
    downloads.into_iter().map(|d| mgr.add_as(d, true, start, show).map_err(err)).collect()
}

/// The answer to "Download file info". Returns the download this window goes
/// on to show, or nothing when it can close.
#[tauri::command]
pub async fn decide_download(window: tauri::WebviewWindow, mgr: Mgr<'_>, token: String, decision: Decision) -> Res<Option<i64>> {
    // Taken out first: a window closed from here on doesn't mean "cancel".
    let asked = mgr.pending.lock().unwrap().remove(&token);
    let Some(Pending::Download(capture::DownloadCapture { download_id: Some(id), .. })) = asked else {
        return Err("This request has expired.".into());
    };
    let goes_on = decision.start && mgr.settings().show_progress_window;
    if let Err(e) = mgr.decide(id, decision).await {
        mgr.pending.lock().unwrap().insert(token, asked.expect("just matched"));
        return Err(err(e));
    }
    if goes_on {
        crate::windows::turn_into_progress(&window, id);
    }
    Ok(goes_on.then_some(id))
}

/// "More options" for a video that couldn't be downloaded: a window with every
/// quality and file of its page. What's picked there takes its place.
#[tauri::command]
pub async fn video_options(mgr: Mgr<'_>, id: i64) -> Res<()> {
    let rec = mgr.db().get(id).map_err(err)?.ok_or("This download is gone.")?;
    let cap = VideoCapture { choice: Some("ask".into()), replaces: Some(id), ..mgr.capture_of(&rec) };
    capture::capture(&mgr, Pending::Video(cap))
}

#[tauri::command]
pub fn start_download(mgr: Mgr, id: i64) -> Res<()> {
    mgr.start(id, true).map_err(err)
}

/// A download's own window: how it's going, or where it went.
#[tauri::command]
pub async fn show_download(app: AppHandle, mgr: Mgr<'_>, id: i64) -> Res<()> {
    let rec = mgr.db().get(id).map_err(err)?.ok_or("This download is gone.")?;
    let open = if rec.status == swoop_engine::Status::Completed { crate::windows::open_finished } else { crate::windows::open_progress };
    open(&app, id).map_err(err)
}

/// The web page a download came from, in the default browser.
#[tauri::command]
pub fn open_page(app: AppHandle, mgr: Mgr, id: i64) -> Res<()> {
    let rec = mgr.db().get(id).map_err(err)?.ok_or("This download is gone.")?;
    let page = rec.page_url.filter(|p| url::Url::parse(p).is_ok_and(|u| matches!(u.scheme(), "http" | "https")));
    app.opener().open_url(page.ok_or("Swoop doesn't know which page this came from.")?, None::<&str>).map_err(err)
}

#[tauri::command]
pub fn quit(app: AppHandle, mgr: Mgr) {
    crate::quit_gracefully(app, mgr.inner().clone());
}

#[tauri::command]
pub fn pause_download(mgr: Mgr, id: i64) {
    mgr.pause(id);
}

#[tauri::command]
pub fn pause_all(mgr: Mgr) {
    mgr.pause_all();
}

#[tauri::command]
pub fn delete_download(mgr: Mgr, id: i64, delete_file: bool) -> Res<()> {
    mgr.delete(id, delete_file).map_err(err)
}

#[tauri::command]
pub fn delete_completed(mgr: Mgr) -> Res<()> {
    for d in mgr.list().map_err(err)? {
        if d.status == swoop_engine::Status::Completed {
            mgr.delete(d.id, false).map_err(err)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn refresh_address(mgr: Mgr, id: i64, url: String) -> Res<()> {
    mgr.refresh_address(id, &url, None).map_err(err)
}

fn record_path(mgr: &Manager, id: i64) -> Res<PathBuf> {
    let d = mgr.db().get(id).map_err(err)?.ok_or("download not found")?;
    Ok(Path::new(&d.dest_dir).join(d.file_name))
}

#[tauri::command]
pub fn open_file(app: AppHandle, mgr: Mgr, id: i64) -> Res<()> {
    let p = record_path(&mgr, id)?;
    app.opener().open_path(p.to_string_lossy(), None::<&str>).map_err(err)
}

#[tauri::command]
pub fn open_folder(app: AppHandle, mgr: Mgr, id: i64) -> Res<()> {
    let p = record_path(&mgr, id)?;
    if p.exists() {
        app.opener().reveal_item_in_dir(p).map_err(err)
    } else {
        let dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
        app.opener().open_path(dir.to_string_lossy(), None::<&str>).map_err(err)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    pub category: String,
    pub dest_dir: String,
}

#[tauri::command]
pub fn placement_for(mgr: Mgr, file_name: String) -> Placement {
    let (category, dir) = mgr.placement_for(&file_name);
    Placement { category, dest_dir: dir.to_string_lossy().into_owned() }
}

#[tauri::command]
pub fn get_settings(mgr: Mgr) -> Settings {
    mgr.settings()
}

#[tauri::command]
pub fn save_settings(app: AppHandle, mgr: Mgr, mut settings: Settings) -> Res<()> {
    // Maintained by the backend; the UI's copy may be stale.
    settings.connected_browsers = mgr.settings().connected_browsers;
    let autostart = app.autolaunch();
    if settings.start_with_windows != autostart.is_enabled().unwrap_or(false) {
        let r = if settings.start_with_windows { autostart.enable() } else { autostart.disable() };
        r.map_err(err)?;
    }
    mgr.save_settings(settings).map_err(err)
}

#[tauri::command]
pub fn list_queues(mgr: Mgr) -> Res<Vec<Queue>> {
    mgr.queues().map_err(err)
}

#[tauri::command]
pub fn save_queue(mgr: Mgr, queue: Queue) -> Res<i64> {
    let id = mgr.db().save_queue(&queue).map_err(err)?;
    Ok(id)
}

#[tauri::command]
pub fn delete_queue(mgr: Mgr, id: i64) -> Res<()> {
    mgr.stop_queue(id);
    mgr.db().delete_queue(id).map_err(err)
}

#[tauri::command]
pub fn start_queue(mgr: Mgr, id: i64) {
    mgr.start_queue(id);
}

#[tauri::command]
pub fn stop_queue(mgr: Mgr, id: i64) {
    mgr.stop_queue(id);
}

#[tauri::command]
pub fn set_download_queue(mgr: Mgr, id: i64, queue_id: Option<i64>) -> Res<()> {
    let db = mgr.db();
    db.set_queue(id, queue_id).map_err(err)?;
    if let (Some(_), Ok(Some(d))) = (queue_id, db.get(id)) {
        if matches!(d.status, swoop_engine::Status::Paused | swoop_engine::Status::Failed) {
            db.set_status(id, swoop_engine::Status::Queued, None).map_err(err)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn get_pending(mgr: Mgr, token: String) -> Res<Pending> {
    mgr.pending.lock().unwrap().get(&token).cloned().ok_or_else(|| "This request has expired.".into())
}

#[tauri::command]
pub fn close_pending(mgr: Mgr, token: String) {
    mgr.dismiss(&token);
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfoResult {
    pub info: Option<VideoInfo>,
    /// URL yt-dlp could read: the page, or one of the sniffed manifests.
    pub source_url: Option<String>,
    pub error: Option<String>,
    pub title: Option<String>,
    pub page_url: String,
    pub streams: Vec<MediaStream>,
}

fn video_capture(mgr: &Manager, token: &str) -> Res<capture::VideoCapture> {
    match mgr.pending.lock().unwrap().get(token) {
        Some(Pending::Video(v)) => Ok(v.clone()),
        _ => Err("This request has expired.".into()),
    }
}

#[tauri::command]
pub async fn video_info(mgr: Mgr<'_>, token: String) -> Res<VideoInfoResult> {
    let cap = video_capture(&mgr, &token)?;
    // The download later copies this token's cookie file (see add_video).
    let cookies_file = mgr.cookies_file(&token, &cap.cookies);
    // Usually instant: the lookup ran in advance when the video button appeared.
    let (info, source_url, error) = match mgr.video_info(&cap, cookies_file.as_deref()).await {
        Ok((info, url)) => (Some(info), Some(url), None),
        Err(e) => (None, None, Some(e)),
    };
    let mut streams = cap.streams.clone();
    if error.is_some() {
        // yt-dlp couldn't read the page: offer the video files it links to.
        for s in capture::videos_on_page(&mgr, &cap).await {
            if !streams.iter().any(|x| x.url == s.url) {
                streams.push(s);
            }
        }
    }
    Ok(VideoInfoResult { info, source_url, error, title: cap.title, page_url: cap.page_url, streams })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn add_video(
    mgr: Mgr,
    token: String,
    source_url: Option<String>,
    choice: String,
    file_name: String,
    dest_dir: String,
    start: bool,
    queue_id: Option<i64>,
) -> Res<i64> {
    let cap = video_capture(&mgr, &token)?;
    // Each download gets its own copy; the token's file goes when the dialog closes.
    let cookies_file = {
        let src = mgr.data_dir.join("cookies").join(format!("{token}.txt"));
        src.is_file()
            .then(|| {
                let dst = mgr.data_dir.join("cookies").join(format!("dl-{}-{token}.txt", chrono::Utc::now().timestamp_millis()));
                std::fs::copy(&src, &dst).ok().map(|_| dst.to_string_lossy().into_owned())
            })
            .flatten()
    };
    let category = if choice == "audio" { "Music" } else { "Video" };
    let known = mgr.video_cache.peek(&cap.page_url);
    // Not looked up yet: that's the download's first step (see `run_captured`).
    let to_find = source_url.is_none();
    let new = NewDownload {
        url: source_url.unwrap_or_else(|| cap.page_url.clone()),
        page_url: Some(cap.page_url.clone()),
        file_name: swoop_engine::sanitize_file_name(&file_name),
        dest_dir,
        category: category.into(),
        size: known.and_then(|(info, _)| video::choice_for(&info, &choice).and_then(|c| c.size)),
        headers: cap.headers(),
        kind: Kind::Video,
        video_format: Some(choice),
        cookies_file,
        queue_id,
        description: cap.title.clone().unwrap_or_default(),
        resumable: true,
    };
    mgr.add_captured(new, cap, to_find, start).map_err(err)
}

/// Downloads a sniffed media file directly with the segmented engine.
#[tauri::command]
pub fn add_stream_direct(mgr: Mgr, token: String, url: String, file_name: String, dest_dir: String, start: bool) -> Res<i64> {
    let cap = video_capture(&mgr, &token)?;
    let mut headers = cap.headers();
    if let Some(c) = capture::cookie_header_for(&url, &cap.cookies) {
        headers.push(("Cookie".into(), c));
    }
    let file_name = swoop_engine::sanitize_file_name(&file_name);
    let (category, _) = mgr.placement_for(&file_name);
    if let Some(old) = cap.replaces {
        let _ = mgr.delete(old, true);
    }
    let size = cap.streams.iter().find(|s| s.url == url).and_then(|s| s.size);
    mgr.add(
        NewDownload {
            url,
            page_url: Some(cap.page_url),
            file_name,
            dest_dir,
            category,
            size,
            headers,
            kind: Kind::Http,
            video_format: None,
            cookies_file: None,
            queue_id: None,
            description: cap.title.unwrap_or_default(),
            resumable: false,
        },
        start,
    )
    .map_err(err)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatus {
    pub ytdlp: Option<String>,
    pub ffmpeg: Option<String>,
    pub native_host: Option<String>,
    /// Folder holding `chrome-mv3` and `firefox-mv2` extension builds.
    pub extension_dir: Option<String>,
    pub chrome_extension_id: &'static str,
    pub firefox_extension_id: &'static str,
    pub version: &'static str,
}

/// Folder with the `chrome-mv3` / `firefox-mv2` builds: bundled resources when
/// installed, the repo's build output in development.
pub fn extension_dir(app: &AppHandle) -> Option<PathBuf> {
    use tauri::Manager as _;
    [
        app.path().resource_dir().ok().map(|d| d.join("extension")),
        std::env::current_exe().ok().and_then(|e| Some(e.parent()?.parent()?.parent()?.join("extension").join(".output"))),
    ]
    .into_iter()
    .flatten()
    .find(|d| d.join("chrome-mv3").join("manifest.json").is_file())
}

#[tauri::command]
pub fn tool_status(app: AppHandle) -> ToolStatus {
    let s = |p: Option<PathBuf>| p.map(|p| p.to_string_lossy().into_owned());
    // Installed: bundled resources. Development: the repo's build output.
    let extension_dir = extension_dir(&app);
    ToolStatus {
        ytdlp: s(video::find_binary("yt-dlp")),
        ffmpeg: s(video::find_binary("ffmpeg")),
        native_host: s(background::host_exe()),
        extension_dir: s(extension_dir),
        chrome_extension_id: background::CHROME_EXTENSION_ID,
        firefox_extension_id: background::FIREFOX_EXTENSION_ID,
        version: env!("CARGO_PKG_VERSION"),
    }
}

/// "Add URL": the address of a file or of a page with a video, a numbered
/// series (`…/img[001-120].jpg`), or several of them, a line each. More than
/// one are picked from in the link grabber.
#[tauri::command]
pub async fn capture_url(mgr: Mgr<'_>, url: String) -> Res<()> {
    let typed: Vec<&str> = url.split_whitespace().collect();
    let urls: Vec<String> = typed.iter().flat_map(|u| capture::expand_batch(u).unwrap_or_else(|| vec![u.to_string()])).take(capture::BATCH_LIMIT).collect();
    if urls.len() > 1 {
        let origin = |u: &String| url::Url::parse(u).map(|u| format!("{}/", u.origin().ascii_serialization())).unwrap_or_default();
        let site = origin(&urls[0]);
        // Files of different sites have no page in common.
        let page_url = if urls.iter().all(|u| origin(u) == site) { site } else { String::new() };
        let links = urls.into_iter().map(|url| capture::Link { url, text: String::new() }).collect();
        return capture::capture(&mgr, Pending::Links(capture::LinksCapture { page_url, typed: true, links, cookies: None, user_agent: None }));
    }
    let url = urls.into_iter().next().ok_or("There's no address to download.")?;
    if video::is_video_page(&url) || video::locked_site(&url).is_some() {
        return find_videos(mgr, url).await;
    }
    let d = capture::DownloadCapture {
        url,
        referrer: None,
        page_url: None,
        cookies: None,
        user_agent: None,
        file_name: None,
        file_size: None,
        mime: None,
        force_dialog: true,
        copied: false,
        download_id: None,
    };
    capture::capture(&mgr, Pending::Download(d))
}

/// The window with every quality and file of the videos on a page.
#[tauri::command]
pub async fn find_videos(mgr: Mgr<'_>, url: String) -> Res<()> {
    let cap = VideoCapture { page_url: url, choice: Some("ask".into()), wanted: true, ..Default::default() };
    // Look right away; the window asks for the same when it's there.
    mgr.prefetch_video(cap.clone());
    capture::capture(&mgr, Pending::Video(cap))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserStatus {
    #[serde(flatten)]
    pub browser: browsers::Browser,
    /// Unix time the extension last reported in from this browser.
    pub connected_at: Option<i64>,
    /// Folder (or signed .xpi) to load into this browser.
    pub extension_path: Option<String>,
    /// Firefox only: a Mozilla-signed add-on that installs permanently in one click.
    pub signed_xpi: bool,
}

fn signed_xpi(app: &AppHandle) -> Option<PathBuf> {
    extension_dir(app).map(|d| d.join("swoop-firefox.xpi")).filter(|p| p.is_file())
}

#[tauri::command]
pub fn list_browsers(app: AppHandle, mgr: Mgr) -> Vec<BrowserStatus> {
    let connected = mgr.settings().connected_browsers;
    let ext = extension_dir(&app);
    let xpi = signed_xpi(&app);
    browsers::detect()
        .into_iter()
        .map(|b| {
            let extension_path = match b.engine {
                browsers::Engine::Chromium => ext.as_ref().map(|d| d.join("chrome-mv3")),
                browsers::Engine::Firefox => xpi.clone().or_else(|| ext.as_ref().map(|d| d.join("firefox-mv2").join("manifest.json"))),
            };
            BrowserStatus {
                connected_at: connected.get(&b.id).copied(),
                extension_path: extension_path.map(|p| p.to_string_lossy().into_owned()),
                signed_xpi: b.engine == browsers::Engine::Firefox && xpi.is_some(),
                browser: b,
            }
        })
        .collect()
}

fn find_browser(id: &str) -> Res<browsers::Browser> {
    browsers::detect().into_iter().find(|b| b.id == id).ok_or_else(|| format!("{id} isn't installed"))
}

/// Brings the browser up and puts its extensions-page address on the clipboard
/// (browsers won't open those pages for other programs). Returns the address,
/// or `None` when a signed Firefox add-on was handed over instead.
#[tauri::command]
pub fn open_browser_setup(app: AppHandle, id: String) -> Res<Option<String>> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    let b = find_browser(&id)?;
    let xpi = signed_xpi(&app).filter(|_| b.engine == browsers::Engine::Firefox);
    let page = xpi.is_none().then(|| browsers::extensions_page(&b).to_string());
    if let Some(p) = &page {
        app.clipboard().write_text(p.clone()).map_err(err)?;
    }
    browsers::launch(&b, xpi.as_deref()).map_err(err)?;
    Ok(page)
}

/// Shows the extension folder in Explorer, selected, ready to drag onto the page.
#[tauri::command]
pub fn reveal_extension(app: AppHandle, id: String) -> Res<()> {
    let b = find_browser(&id)?;
    let dir = extension_dir(&app).ok_or("The extension files weren't found.")?;
    let target = match b.engine {
        browsers::Engine::Chromium => dir.join("chrome-mv3"),
        browsers::Engine::Firefox => signed_xpi(&app).unwrap_or_else(|| dir.join("firefox-mv2").join("manifest.json")),
    };
    browsers::reveal(&target).map_err(err)
}

/// Must stay `async`: creating a window from a synchronous command deadlocks
/// WebView2 on Windows, leaving an empty white window.
#[tauri::command]
pub async fn open_browser_setup_window(app: AppHandle, selected: Vec<String>) -> Res<()> {
    crate::windows::open_browsers(&app, &selected).map_err(err)
}

/// A hidden spare window has loaded and can host the next dialog.
#[tauri::command]
pub fn spare_ready(window: tauri::WebviewWindow) {
    crate::windows::spare_ready(window.label());
}

/// Browsers ticked in the installer (for the welcome screen), handed out once.
#[tauri::command]
pub fn take_browser_selection(mgr: Mgr) -> Vec<String> {
    std::mem::take(&mut *mgr.browser_selection.lock().unwrap())
}

/// The clipboard's text if it's a single http(s) link, for the "you copied a link" hint.
#[tauri::command]
pub fn clipboard_link(app: AppHandle) -> Option<String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    let text = app.clipboard().read_text().ok()?;
    let t = text.trim();
    let ok = t.len() < 4096 && !t.contains(char::is_whitespace) && url::Url::parse(t).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    ok.then(|| t.to_string())
}

pub const PROJECT_URL: &str = "https://github.com/farzad006/swoop-download-manager";
/// Amazon Pay eGift Card (amazon.in), delivered by email to SUPPORT_EMAIL.
pub const SUPPORT_URL: &str = "https://www.amazon.in/Amazon-Pay-E-mail-Gift-Card/dp/B01LTHZYN0";
pub const SUPPORT_EMAIL: &str = "farzad006@gmail.com";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AboutInfo {
    pub version: &'static str,
    pub project_url: &'static str,
    pub support_url: &'static str,
    pub support_email: &'static str,
}

#[tauri::command]
pub fn about() -> AboutInfo {
    AboutInfo { version: env!("CARGO_PKG_VERSION"), project_url: PROJECT_URL, support_url: SUPPORT_URL, support_email: SUPPORT_EMAIL }
}

/// Opens one of Swoop's own links in the default browser (fixed list, no arbitrary URLs).
#[tauri::command]
pub fn open_link(app: AppHandle, which: String) -> Res<()> {
    let url = match which.as_str() {
        "project" => PROJECT_URL.to_string(),
        "issues" => format!("{PROJECT_URL}/issues"),
        "releases" => format!("{PROJECT_URL}/releases"),
        "support" => SUPPORT_URL.to_string(),
        _ => return Err("unknown link".into()),
    };
    app.opener().open_url(url, None::<&str>).map_err(err)
}
