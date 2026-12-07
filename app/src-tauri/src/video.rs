//! Site video downloads through yt-dlp (+ ffmpeg for merging audio and video).

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Finds a helper executable next to the app (bundled sidecar) or on PATH.
pub fn find_binary(name: &str) -> Option<PathBuf> {
    let file = format!("{name}.exe");
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(dir.join("binaries"));
        dirs.push(dir);
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.into_iter().map(|d| d.join(&file)).find(|p| p.is_file())
}

fn ytdlp() -> Result<PathBuf, String> {
    find_binary("yt-dlp").ok_or_else(|| "yt-dlp was not found. Put yt-dlp.exe next to Swoop or on PATH.".into())
}

pub(crate) fn command(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    c.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).kill_on_drop(true);
    // Python writes to pipes in the Windows code page by default; titles with
    // characters outside it (’ – …) must come through intact.
    c.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    c
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Choice {
    /// `best`, `h<height>` or `audio`.
    pub id: String,
    pub label: String,
    pub height: Option<u32>,
    pub size: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfo {
    pub title: String,
    pub thumbnail: Option<String>,
    pub duration: Option<f64>,
    pub extractor: String,
    pub webpage_url: String,
    pub is_live: bool,
    pub choices: Vec<Choice>,
}

fn has_login(headers: &[(String, String)], cookies_file: Option<&str>) -> bool {
    cookies_file.is_some() || headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
}

/// `signed_in: false` leaves out the browser's cookies (file and header).
fn common_args(headers: &[(String, String)], cookies_file: Option<&str>, signed_in: bool) -> Vec<String> {
    let cookies_file = cookies_file.filter(|_| signed_in);
    let mut a = vec!["--no-playlist".into(), "--no-warnings".into(), "--windows-filenames".into()];
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("cookie") && (cookies_file.is_some() || !signed_in) {
            continue;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            a.extend(["--user-agent".into(), v.clone()]);
        } else {
            a.extend(["--add-header".into(), format!("{k}:{v}")]);
        }
    }
    if let Some(c) = cookies_file {
        a.extend(["--cookies".into(), c.into()]);
    }
    a
}

const BROKEN_INSTALL: &str =
    "The video downloader (yt-dlp) is damaged and couldn't be repaired automatically. Reinstall it with: pip install -U \"yt-dlp[default]\"";

pub fn friendly_error(stderr: &str) -> String {
    let last = stderr.lines().rev().find(|l| l.starts_with("ERROR:")).or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()));
    let msg = last.unwrap_or("yt-dlp failed").trim_start_matches("ERROR:").trim().to_string();
    // Some sites list their files in a second request; when that one drops,
    // yt-dlp only warns and then finds no formats. The warning is the real
    // cause (and worth a retry).
    if msg.contains("No video formats found") {
        if let Some(w) = stderr.lines().find(|l| l.starts_with("WARNING:") && is_transient(l)) {
            return w.trim_start_matches("WARNING:").trim().to_string();
        }
    }
    if msg.contains("DRM") {
        "This video is DRM-protected and can't be downloaded.".into()
    } else if msg.contains("Unsupported URL") {
        "This site isn't supported for video extraction.".into()
    } else {
        msg
    }
}

/// A connection that dropped or stalled mid-request, as opposed to an answer
/// from the site ("video not found", DRM, unsupported, …).
pub fn is_transient(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    [
        "unexpected_eof",
        "eof occurred in violation of protocol",
        "connection reset",
        "connection was reset",
        "recv failure",
        "winerror 10054",
        "connection aborted",
        "remote end closed connection",
        "timed out",
        "temporary failure in name resolution",
        "connection refused",
        "transporterror",
    ]
    .iter()
    .any(|k| e.contains(k))
}

/// The site answered but offered nothing downloadable. YouTube does this to
/// signed-in requests when yt-dlp can't solve its JavaScript challenge (only
/// storyboard images are left), while the same video works without cookies.
pub fn is_missing_formats(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    ["requested format is not available", "only images are available", "no video formats found"].iter().any(|k| e.contains(k))
}

/// Errors where leaving out the browser's cookies may help: missing formats
/// (above), and a site refusing the page outright. Cookies a browser got
/// through its own VPN (Opera's) are tied to that connection, and PornHub
/// answers them with "403 Forbidden" from the PC's own connection.
pub fn signed_out_may_help(err: &str) -> bool {
    is_missing_formats(err) || err.to_ascii_lowercase().contains("http error 403")
}

/// The other side (or something in between) reset the connection.
fn is_reset(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    ["connection reset", "connection was reset", "winerror 10054"].iter().any(|k| e.contains(k))
}

/// Hosts where IPv4 rescued a dropped connection; later requests go straight to IPv4.
static IPV4_HOSTS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Hosts that refused yt-dlp's own connection (403) but answered one made the
/// way Chrome does; later requests start that way.
static BROWSER_HOSTS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Cleared when yt-dlp reports it can't imitate a browser (curl_cffi missing).
static CAN_IMPERSONATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// One yt-dlp run may take this long to look a video up before it's stopped
/// (a search or channel page would otherwise be read for minutes).
const LOOKUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(40);
/// Dropped connections are retried within this long of starting a lookup.
const LOOKUP_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
pub const TOO_SLOW: &str = "The site took too long to answer. Try again in a moment.";

/// Retry policy for connections that drop mid-request. Some sites' IPv6
/// servers cut off a share of connections (seen over VPN tunnels such as
/// Cloudflare WARP) while IPv4 works; browsers hide this by retrying, yt-dlp
/// doesn't. Up to 3 attempts, switching to IPv4 after the first failure and
/// remembering hosts where that helped. Connections that are reset get more
/// attempts: some providers (Jio, seen 2026-11) reset a random quarter of
/// connections to certain sites, and a lookup makes several.
pub struct NetworkRetry {
    host: Option<String>,
    pub ipv4: bool,
    started_ipv4: bool,
    /// Connect the way Chrome does (`--impersonate chrome`): some video
    /// servers answer anything else with "403 Forbidden".
    pub browser: bool,
    started_browser: bool,
    attempt: u32,
    all_reset: bool,
}

impl NetworkRetry {
    pub const MAX_ATTEMPTS: u32 = 3;
    pub const RESET_ATTEMPTS: u32 = 6;

    pub fn new(url: &str) -> Self {
        let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned));
        let ipv4 = host.as_ref().is_some_and(|h| IPV4_HOSTS.lock().unwrap().contains(h));
        let browser = host.as_ref().is_some_and(|h| BROWSER_HOSTS.lock().unwrap().contains(h));
        Self { host, ipv4, started_ipv4: ipv4, browser, started_browser: browser, attempt: 1, all_reset: true }
    }

    /// After a refused request (403): switch to connecting like a browser.
    /// True when something changed and the request is worth repeating.
    pub fn try_browser(&mut self, err: &str) -> bool {
        use std::sync::atomic::Ordering;
        let e = err.to_ascii_lowercase();
        if self.browser && e.contains("impersonate target") {
            // This yt-dlp can't do it (curl_cffi isn't installed): stop asking.
            CAN_IMPERSONATE.store(false, Ordering::Relaxed);
            self.browser = false;
            return true;
        }
        if self.browser || !CAN_IMPERSONATE.load(Ordering::Relaxed) || !e.contains("http error 403") {
            return false;
        }
        self.browser = true;
        true
    }

    /// After a failed attempt: how long to wait before trying again, or `None` to give up.
    pub fn should_retry(&mut self, err: &str) -> Option<std::time::Duration> {
        self.all_reset &= is_reset(err);
        let max = if is_reset(err) { Self::RESET_ATTEMPTS } else { Self::MAX_ATTEMPTS };
        if !is_transient(err) || self.attempt >= max {
            return None;
        }
        self.attempt += 1;
        self.ipv4 = true;
        Some(std::time::Duration::from_millis(400 * self.attempt as u64))
    }

    pub fn succeeded(&self) {
        if self.ipv4 && !self.started_ipv4 {
            if let Some(h) = &self.host {
                IPV4_HOSTS.lock().unwrap().insert(h.clone());
            }
        }
        if self.browser && !self.started_browser {
            if let Some(h) = &self.host {
                BROWSER_HOSTS.lock().unwrap().insert(h.clone());
            }
        }
    }

    pub fn give_up_message(&self, err: String) -> String {
        if !is_transient(&err) {
            return err;
        }
        let site = self.host.as_deref().map(|h| h.trim_start_matches("www.")).unwrap_or("the site");
        if self.all_reset && is_reset(&err) {
            // Cut off at once, every time: in India (and elsewhere) that's how
            // internet providers block sites. A browser can still get through
            // with its own VPN (Opera's, for example), which Swoop can't use.
            return format!(
                "Your internet provider seems to block {site}: the connection was cut off every time ({} tries). If your browser shows the site, it's probably using its own VPN, which Swoop can't use. Turn on a VPN for the whole PC (for example Cloudflare WARP in WARP mode, not DNS-only) or set a proxy in Settings → Advanced, then try again.",
                self.attempt
            );
        }
        format!("The connection to {site} kept dropping (tried {} times). Check your internet or VPN, then try again.", self.attempt)
    }
}

pub async fn info(url: &str, headers: &[(String, String)], cookies_file: Option<&str>) -> Result<VideoInfo, String> {
    let mut retry = NetworkRetry::new(url);
    let started = std::time::Instant::now();
    let (mut signed_in, mut repaired) = (true, false);
    loop {
        match info_once(url, headers, cookies_file, signed_in, &retry).await {
            Ok(i) => {
                retry.succeeded();
                return Ok(i);
            }
            Err(e) if retry.try_browser(&e) => {}
            Err(e) if signed_in && has_login(headers, cookies_file) && signed_out_may_help(&e) => signed_in = false,
            Err(e) if !repaired && is_broken_install(&e) => {
                repaired = true;
                if !repair_ytdlp().await {
                    return Err(BROKEN_INSTALL.into());
                }
            }
            Err(e) => match retry.should_retry(&e) {
                // A lookup someone is waiting for doesn't retry for minutes.
                Some(wait) if started.elapsed() < LOOKUP_RETRY_WINDOW => tokio::time::sleep(wait).await,
                _ => return Err(retry.give_up_message(e)),
            },
        }
    }
}

async fn info_once(url: &str, headers: &[(String, String)], cookies_file: Option<&str>, signed_in: bool, route: &NetworkRetry) -> Result<VideoInfo, String> {
    let mut cmd = command(&ytdlp()?);
    cmd.arg("-J").args(common_args(headers, cookies_file, signed_in)).args(["--socket-timeout", "15"]);
    if route.ipv4 {
        cmd.arg("--force-ipv4");
    }
    if route.browser {
        cmd.args(["--impersonate", "chrome"]);
    }
    let run = cmd.arg("--").arg(url).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    // Stopped (and yt-dlp killed, see `command`) when it takes too long.
    let out = match tokio::time::timeout(LOOKUP_LIMIT, run).await {
        Ok(out) => out.map_err(|e| e.to_string())?,
        Err(_) => return Err(TOO_SLOW.into()),
    };
    if !out.status.success() {
        return Err(friendly_error(&String::from_utf8_lossy(&out.stderr)));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    if misread_page(&v) {
        return Err(MISREAD.into());
    }
    remember_lookup(url, out.stdout);
    Ok(parse_info(&v))
}

/// yt-dlp's full answers to recent lookups (`-J`), by address. A download
/// that starts soon after hands its lookup back (`--load-info-json`) instead
/// of having yt-dlp read the page all over again: seconds saved per video.
static LOOKUPS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, std::sync::Arc<Vec<u8>>)>>> =
    std::sync::LazyLock::new(Default::default);
/// Video addresses in a lookup are signed for a while; well within that.
const LOOKUP_REUSE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

fn remember_lookup(url: &str, json: Vec<u8>) {
    let mut m = LOOKUPS.lock().unwrap();
    m.retain(|_, (at, _)| at.elapsed() < LOOKUP_REUSE);
    if m.len() < 50 {
        m.insert(url.to_string(), (std::time::Instant::now(), std::sync::Arc::new(json)));
    }
}

fn recent_lookup(url: &str) -> Option<std::sync::Arc<Vec<u8>>> {
    LOOKUPS.lock().unwrap().get(url).filter(|(at, _)| at.elapsed() < LOOKUP_REUSE).map(|(_, j)| j.clone())
}

/// A recent lookup of `url` written to a temporary file for yt-dlp; the file
/// goes when this does.
struct SavedLookup(PathBuf);

impl SavedLookup {
    fn for_url(url: &str) -> Option<Self> {
        let json = recent_lookup(url)?;
        let path = std::env::temp_dir().join(format!("swoop-lookup-{}-{:x}.info.json", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos()));
        std::fs::write(&path, json.as_slice()).ok()?;
        Some(Self(path))
    }
}

impl Drop for SavedLookup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn fsize(f: &Value) -> Option<u64> {
    f["filesize"].as_u64().or_else(|| f["filesize_approx"].as_u64())
}

pub fn parse_info(v: &Value) -> VideoInfo {
    let formats = v["formats"].as_array().cloned().unwrap_or_default();
    let is_video = |f: &Value| f["vcodec"].as_str().is_some_and(|c| c != "none");
    let is_audio_only = |f: &Value| f["vcodec"].as_str() == Some("none") && f["acodec"].as_str().is_some_and(|c| c != "none");
    let tbr = |f: &Value| f["tbr"].as_f64().unwrap_or(0.0);

    let best_audio = formats.iter().filter(|f| is_audio_only(f)).max_by(|a, b| tbr(a).total_cmp(&tbr(b)));
    let audio_size = best_audio.and_then(fsize);

    let mut heights: Vec<u32> = formats.iter().filter(|f| is_video(f)).filter_map(|f| f["height"].as_u64().map(|h| h as u32)).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();

    let mut choices = vec![Choice { id: "best".into(), label: "Best quality".into(), height: heights.first().copied(), size: None }];
    for h in heights {
        let best = formats
            .iter()
            .filter(|f| is_video(f) && f["height"].as_u64() == Some(h as u64))
            .max_by(|a, b| tbr(a).total_cmp(&tbr(b)));
        let size = best.and_then(|f| {
            let vs = fsize(f)?;
            let has_audio = f["acodec"].as_str().is_some_and(|c| c != "none");
            Some(if has_audio { vs } else { vs + audio_size.unwrap_or(0) })
        });
        choices.push(Choice { id: format!("h{h}"), label: format!("{h}p"), height: Some(h), size });
    }
    if best_audio.is_some() || formats.is_empty() {
        choices.push(Choice { id: "audio".into(), label: "Audio only (MP3)".into(), height: None, size: audio_size });
    }
    // "Best" resolves to the top resolution.
    choices[0].size = choices.get(1).filter(|c| c.height.is_some()).and_then(|c| c.size);

    VideoInfo {
        title: v["title"].as_str().unwrap_or("video").to_string(),
        thumbnail: v["thumbnail"].as_str().map(str::to_owned),
        duration: v["duration"].as_f64(),
        extractor: v["extractor_key"].as_str().or(v["extractor"].as_str()).unwrap_or("").to_string(),
        webpage_url: v["webpage_url"].as_str().unwrap_or("").to_string(),
        is_live: v["is_live"].as_bool().unwrap_or(false),
        choices,
    }
}

/// What a page's video info lookup produced: the info and the URL yt-dlp could
/// read (the page itself or a sniffed stream manifest).
pub type InfoResult = Result<(VideoInfo, String), String>;

/// Remembers video lookups for a while so the quality dialog opens instantly
/// when the lookup already ran in advance (or is still running: callers wait
/// for that same lookup instead of starting another yt-dlp).
pub struct InfoCache {
    ttl: std::time::Duration,
    entries: std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, std::sync::Arc<tokio::sync::OnceCell<InfoResult>>)>>,
}

impl InfoCache {
    pub fn new(ttl: std::time::Duration) -> Self {
        Self { ttl, entries: Default::default() }
    }

    /// A finished, successful lookup that's still remembered.
    pub fn peek(&self, key: &str) -> Option<VideoInfo> {
        let m = self.entries.lock().unwrap();
        let (_, cell) = m.get(key).filter(|(at, _)| at.elapsed() < self.ttl)?;
        cell.get()?.as_ref().ok().map(|(info, _)| info.clone())
    }

    pub fn is_known(&self, key: &str) -> bool {
        self.entries.lock().unwrap().get(key).is_some_and(|(at, _)| at.elapsed() < self.ttl)
    }

    pub async fn get_or_fetch<F, Fut>(&self, key: &str, fetch: F) -> InfoResult
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = InfoResult>,
    {
        let cell = {
            let mut m = self.entries.lock().unwrap();
            m.retain(|_, (at, _)| at.elapsed() < self.ttl);
            m.entry(key.to_string()).or_insert_with(|| (std::time::Instant::now(), Default::default())).1.clone()
        };
        let result = cell.get_or_init(fetch).await.clone();
        if result.is_err() {
            // Don't remember failures: the next click should try again.
            let mut m = self.entries.lock().unwrap();
            if m.get(key).is_some_and(|(_, c)| std::sync::Arc::ptr_eq(c, &cell)) {
                m.remove(key);
            }
        }
        result
    }
}

/// Looks up a page's video: the page, and any stream manifests the extension
/// spotted. The page and the first stream are looked up at the same time (a
/// page yt-dlp can't read, or one that keeps dropping, then costs no extra
/// wait); a readable page wins. Stops early on DRM (nothing else will work).
/// Sites whose pages yt-dlp couldn't read while the stream they played was
/// fine (embed hosts like vabiou.com, 2026-12): their next videos are looked
/// up from the stream first, without waiting ~8 s for the page to fail.
static STREAM_FIRST: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned))
}

/// A sniffed stream's info: an `.m3u8`'s quality list is read directly (a
/// second or two); anything else, or a stream that can't be read that way,
/// goes to yt-dlp.
async fn stream_info(url: &str, headers: &[(String, String)], cookies_file: Option<&str>) -> Result<VideoInfo, String> {
    if crate::hls::is_hls(url) {
        if let Ok(i) = crate::hls::info(url, headers).await {
            return Ok(i);
        }
    }
    info(url, headers, cookies_file).await
}

pub async fn extract(page_url: &str, manifests: &[String], headers: &[(String, String)], cookies_file: Option<&str>) -> InfoResult {
    let page_host = host_of(page_url);
    if page_host.as_ref().is_some_and(|h| STREAM_FIRST.lock().unwrap().contains(h)) {
        for url in manifests.iter().take(3).filter(|u| crate::hls::is_hls(u)) {
            if let Ok(i) = crate::hls::info(url, headers).await {
                return Ok((i, url.clone()));
            }
        }
    }
    let remember = || {
        if let Some(h) = &page_host {
            STREAM_FIRST.lock().unwrap().insert(h.clone());
        }
    };
    let mut streams = manifests.iter().take(3);
    // yt-dlp rewrites its cookie file when it ends: the second run gets a copy.
    let cookie_copy = cookies_file.map(|c| format!("{c}.stream"));
    let forget_copy = || {
        if let Some(c) = &cookie_copy {
            let _ = std::fs::remove_file(c);
        }
    };
    let first = streams.next().map(|m| {
        let (url, h) = (m.clone(), headers.to_vec());
        let cookies = cookie_copy.clone().filter(|copy| cookies_file.is_some_and(|c| std::fs::copy(c, copy).is_ok()));
        let task = tauri::async_runtime::spawn(async move { stream_info(&url, &h, cookies.as_deref()).await });
        (m.clone(), task)
    });
    let mut error = match info(page_url, headers, cookies_file).await {
        Ok(i) => {
            if let Some((_, task)) = &first {
                task.abort();
            }
            forget_copy();
            return Ok((i, page_url.to_string()));
        }
        Err(e) => e,
    };
    if let Some((url, task)) = first {
        if error.contains("DRM") {
            task.abort();
            forget_copy();
            return Err(error);
        }
        let found = task.await;
        forget_copy();
        match found {
            Ok(Ok(i)) => {
                remember();
                return Ok((i, url));
            }
            Ok(Err(e)) => error = keep_error(Some(error), e),
            Err(_) => {}
        }
    }
    for url in streams {
        if error.contains("DRM") {
            break;
        }
        match stream_info(url, headers, cookies_file).await {
            Ok(i) => {
                remember();
                return Ok((i, url.clone()));
            }
            Err(e) => error = keep_error(Some(error), e),
        }
    }
    Err(error)
}

/// Which error to show when the page and the streams the browser played all
/// fail. The page's own error says most: a stream address often only works
/// for the browser (signed for its connection, or already expired → "410
/// Gone"). A DRM verdict from any of them wins.
fn keep_error(page: Option<String>, next: String) -> String {
    match page {
        Some(p) if !next.contains("DRM") => p,
        _ => next,
    }
}

pub const MISREAD: &str = "The video downloader couldn't make sense of this page's video player.";

/// yt-dlp's generic reader misreads video tags a page writes from a script
/// (`<source src=\"//cdn/720.mp4\">`): the addresses keep the escaped quotes
/// and every download then fails ("The extracted extension ('mp4\"') is
/// unusual"). Seen on mydaddy.cc, 2026-11.
fn misread_page(v: &Value) -> bool {
    let bad = |f: &Value| ["url", "ext"].iter().any(|k| f[*k].as_str().is_some_and(|s| s.contains("\\\"")));
    let any_bad = |e: &Value| e["formats"].as_array().into_iter().flatten().any(bad);
    any_bad(v) || v["entries"].as_array().into_iter().flatten().any(any_bad)
}

/// Video file addresses written into a page: links, `<source>` tags, and
/// ones escaped inside scripts (`\/`, `\"`, `/`). Absolute, without
/// duplicates, best quality (by name) first.
pub fn videos_in_page(html: &str, page: &str) -> Vec<String> {
    let Ok(base) = url::Url::parse(page) else { return vec![] };
    let text = html.replace("\\/", "/").replace("\\u002F", "/").replace("\\u002f", "/").replace("&amp;", "&");
    let lower = text.to_ascii_lowercase();
    let stop = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '<' | '>' | '(' | ')' | '`' | ',' | ';');
    let mut found: Vec<String> = Vec::new();
    for ext in [".mp4", ".webm", ".m4v", ".mov", ".mkv"] {
        for (at, _) in lower.match_indices(ext) {
            let after = at + ext.len();
            // KVS sites end the name with a slash before the signature:
            // "…/4434/4434.mp4/?v-acctoken=…". A slash without one ("/videos/clip.mp4/") is a page.
            let rest = &text[after..];
            match rest.chars().next() {
                None => {}
                Some(c) if stop(c) || c == '?' || c == '#' => {}
                Some('/') if rest[1..].starts_with('?') => {}
                Some(_) => continue, // ".mp4a", ".mp4/…": not the end of a file name
            }
            let start = text[..at].char_indices().rev().find(|&(_, c)| stop(c)).map_or(0, |(i, c)| i + c.len_utf8());
            let end = text[after..].char_indices().find(|&(_, c)| stop(c)).map_or(text.len(), |(i, _)| after + i);
            let raw = &text[start..end];
            if !raw.contains('/') {
                continue; // a bare "clip.mp4" in the page's text
            }
            let Ok(u) = base.join(raw) else { continue };
            if matches!(u.scheme(), "http" | "https") && !found.contains(&u.to_string()) {
                found.push(u.to_string());
            }
        }
    }
    found.sort_by_key(|u| std::cmp::Reverse(height_hint(u).unwrap_or(0)));
    found
}

/// The file name at the end of an address ("…/720.mp4?t=1" and KVS's
/// "…/4434.mp4/?t=1" alike).
fn file_part(url: &str) -> Option<&str> {
    url.split(['?', '#']).next()?.trim_end_matches('/').rsplit('/').next()
}

/// A dead link's replacement among the files a page links to now: the one
/// with the same file name under a different address ("…/6af1/720.mp4" →
/// "…/6b02/720.mp4"). `None` if there's none, or several to choose from.
pub fn same_file_elsewhere(old: &str, found: &[String]) -> Option<String> {
    let name = |u: &str| file_part(u).map(str::to_ascii_lowercase);
    let wanted = name(old).filter(|n| !n.is_empty())?;
    let mut fresh = found.iter().filter(|u| u.as_str() != old && name(u).as_deref() == Some(wanted.as_str()));
    let first = fresh.next()?;
    fresh.next().is_none().then(|| first.clone())
}

/// The height a video file's name gives away ("480P_2000K_123.mp4",
/// "clip-720p.mp4", or just "1080.mp4"), to download the same quality from
/// its page and to list the best file first.
pub fn height_hint(url: &str) -> Option<u32> {
    let name = file_part(url)?;
    let b = name.as_bytes();
    let tagged = (0..b.len()).filter(|&i| b[i] == b'p' || b[i] == b'P').find_map(|i| {
        let start = (0..i).rev().take_while(|&j| b[j].is_ascii_digit()).last()?;
        let ends_word = b.get(i + 1).is_none_or(|c| !c.is_ascii_alphanumeric());
        let starts_word = start == 0 || !b[start - 1].is_ascii_alphanumeric();
        let h: u32 = name[start..i].parse().ok()?;
        (ends_word && starts_word && (144..=4320).contains(&h)).then_some(h)
    });
    // A bare number counts only if it's a usual video height (not "66357155").
    const HEIGHTS: [u32; 10] = [144, 240, 360, 480, 540, 720, 1080, 1440, 2160, 4320];
    tagged.or_else(|| name.split('.').next()?.parse().ok().filter(|h| HEIGHTS.contains(h)))
}

/// yt-dlp arguments selecting the quality the user picked.
pub fn format_args(choice: &str, prefer_mp4: bool) -> Vec<String> {
    let sort = |res: Option<&str>| {
        let mut s = Vec::new();
        if let Some(r) = res {
            s.push(format!("res:{r}"));
        }
        if prefer_mp4 {
            s.push("ext:mp4:m4a".into());
        }
        s
    };
    let mut a: Vec<String> = Vec::new();
    match choice {
        "audio" => a.extend(["-f".into(), "ba/b".into(), "-x".into(), "--audio-format".into(), "mp3".into()]),
        c if c.starts_with('h') => {
            let h = &c[1..];
            a.extend(["-f".into(), format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b")]);
            let s = sort(Some(h));
            a.extend(["-S".into(), s.join(",")]);
        }
        _ => {
            a.extend(["-f".into(), "bv*+ba/b".into()]);
            let s = sort(None);
            if !s.is_empty() {
                a.extend(["-S".into(), s.join(",")]);
            }
        }
    }
    if prefer_mp4 && choice != "audio" {
        a.extend(["--merge-output-format".into(), "mp4".into()]);
    }
    a
}

#[derive(Clone, Debug, Default)]
pub struct VideoProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed: f64,
    pub eta_secs: Option<u64>,
    pub phase: Option<String>,
}

pub struct VideoJob<'a> {
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub cookies_file: Option<&'a str>,
    pub dest_dir: &'a Path,
    /// File name without extension; yt-dlp appends the real one.
    pub stem: &'a str,
    pub choice: &'a str,
    pub prefer_mp4: bool,
    pub connections: usize,
    pub speed_limit_kbps: u64,
    pub proxy: Option<&'a str>,
}

/// Runs a download. Returns the final file path, or `Ok(None)` when cancelled
/// (yt-dlp keeps its `.part` files and resumes next time).
pub async fn download(
    job: VideoJob<'_>,
    cancel: CancellationToken,
    mut on_progress: impl FnMut(VideoProgress),
) -> Result<Option<PathBuf>, String> {
    // A stream (.m3u8) Swoop can fetch itself skips yt-dlp's slow start.
    if crate::hls::takes(&job) {
        match crate::hls::download(&job, &cancel, &mut on_progress).await {
            Ok(r) => return Ok(r),
            Err(e) => log::info!("fetching the stream directly failed ({e}); using yt-dlp"),
        }
    }
    // A dropped connection is retried (over IPv4); yt-dlp resumes its partial files.
    let mut retry = NetworkRetry::new(job.url);
    let (mut signed_in, mut repaired) = (true, false);
    // The lookup made when the video was picked, if recent (see `LOOKUPS`).
    let mut saved = SavedLookup::for_url(job.url);
    loop {
        let from = saved.as_ref().map(|s| s.0.as_path());
        match download_once(&job, signed_in, &cancel, &mut on_progress, retry.ipv4, retry.browser, from).await {
            Ok(r) => {
                retry.succeeded();
                return Ok(r);
            }
            // Anything going wrong with the saved lookup: read the page afresh.
            Err(_) if saved.is_some() => saved = None,
            // Refused (403): try once more connecting the way a browser does.
            Err(e) if retry.try_browser(&e) => {}
            // Nothing downloadable while signed in: try once more without cookies.
            Err(e) if signed_in && has_login(job.headers, job.cookies_file) && signed_out_may_help(&e) => signed_in = false,
            Err(e) if !repaired && is_broken_install(&e) => {
                repaired = true;
                if !repair_ytdlp().await {
                    return Err(BROKEN_INSTALL.into());
                }
            }
            Err(e) => match retry.should_retry(&e) {
                Some(wait) => tokio::select! {
                    _ = cancel.cancelled() => return Ok(None),
                    _ = tokio::time::sleep(wait) => {}
                },
                None => return Err(retry.give_up_message(e)),
            },
        }
    }
}

async fn download_once(
    job: &VideoJob<'_>,
    signed_in: bool,
    cancel: &CancellationToken,
    on_progress: &mut impl FnMut(VideoProgress),
    force_ipv4: bool,
    browser: bool,
    saved_lookup: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    std::fs::create_dir_all(job.dest_dir).map_err(|e| e.to_string())?;
    let template = job.dest_dir.join(format!("{}.%(ext)s", job.stem.replace('%', "%%")));
    let mut cmd = command(&ytdlp()?);
    cmd.args(format_args(job.choice, job.prefer_mp4))
        .args(common_args(job.headers, job.cookies_file, signed_in))
        .args(["-N", &job.connections.clamp(1, 16).to_string()])
        .args(["--newline", "--progress", "--progress-template", "download:IDMP%(progress)j"])
        .args(["--print", "after_move:IDMF%(filepath)j", "--no-mtime", "--continue"])
        .arg("-o")
        .arg(&template);
    if let Some(ff) = find_binary("ffmpeg") {
        cmd.arg("--ffmpeg-location").arg(ff);
    }
    if job.speed_limit_kbps > 0 {
        cmd.args(["-r", &format!("{}K", job.speed_limit_kbps)]);
    }
    if let Some(p) = job.proxy {
        cmd.args(["--proxy", p]);
    }
    if force_ipv4 {
        cmd.arg("--force-ipv4");
    }
    if browser {
        cmd.args(["--impersonate", "chrome"]);
    }
    match saved_lookup {
        Some(info) => cmd.arg("--load-info-json").arg(info),
        None => cmd.arg("--").arg(job.url),
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("couldn't start yt-dlp: {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let err_task = tokio::spawn(async move {
        let mut out = String::new();
        let (mut reader, mut buf) = (BufReader::new(stderr), Vec::new());
        while let Some(l) = next_line(&mut reader, &mut buf).await {
            out.push_str(&l);
            out.push('\n');
        }
        out
    });

    let (mut reader, mut buf) = (BufReader::new(stdout), Vec::new());
    let mut final_path = None;
    let (mut done_bytes, mut cur_file, mut cur_total) = (0u64, String::new(), 0u64);
    loop {
        let line = tokio::select! {
            _ = cancel.cancelled() => {
                kill_tree(pid).await;
                let _ = child.wait().await;
                return Ok(None);
            }
            l = next_line(&mut reader, &mut buf) => l,
        };
        let Some(line) = line else { break };
        if let Some(json) = line.strip_prefix("IDMP") {
            let Ok(p) = serde_json::from_str::<Value>(json) else { continue };
            let file = p["filename"].as_str().unwrap_or("").to_string();
            if file != cur_file {
                if !cur_file.is_empty() {
                    done_bytes += cur_total;
                }
                cur_file = file;
            }
            let total = p["total_bytes"].as_f64().or(p["total_bytes_estimate"].as_f64()).map(|t| t as u64);
            cur_total = total.unwrap_or(cur_total);
            let finished = p["status"].as_str() == Some("finished");
            on_progress(VideoProgress {
                downloaded: done_bytes + p["downloaded_bytes"].as_f64().unwrap_or(0.0) as u64,
                total: total.map(|t| done_bytes + t),
                speed: p["speed"].as_f64().unwrap_or(0.0),
                eta_secs: p["eta"].as_f64().map(|e| e as u64),
                phase: finished.then(|| "Processing".to_string()),
            });
        } else if let Some(path) = line.strip_prefix("IDMF") {
            // A JSON string (`%(filepath)j`): ASCII-only, so any title survives.
            let path = path.trim();
            final_path = Some(PathBuf::from(serde_json::from_str::<String>(path).unwrap_or_else(|_| path.to_string())));
        }
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    let stderr = err_task.await.unwrap_or_default();
    if !status.success() {
        return Err(friendly_error(&stderr));
    }
    // yt-dlp succeeded; if its "saved to" line still went missing, look for the file.
    final_path
        .filter(|p| p.is_file())
        .or_else(|| find_output(job.dest_dir, job.stem))
        .map(Some)
        .ok_or_else(|| "yt-dlp finished without reporting a file".into())
}

/// Next line of a child's output. Bytes that aren't valid UTF-8 are replaced
/// rather than ending the stream: one odd character in a title used to stop
/// Swoop listening before yt-dlp reported the saved file.
async fn next_line<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> Option<String> {
    buf.clear();
    match r.read_until(b'\n', buf).await {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(String::from_utf8_lossy(buf).trim_end_matches(['\r', '\n']).to_string()),
    }
}

/// Free bytes on the drive holding `dir` (or its nearest existing parent).
pub fn free_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let existing = dir.ancestors().find(|p| p.is_dir())?;
    let wide: Vec<u16> = existing.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the other outputs are optional.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}

/// Bytes already on disk for this download: yt-dlp's pieces (`<stem>.f315.webm`,
/// `.part`s) and any half-joined `<stem>.temp.mp4`, which a new join overwrites.
pub fn bytes_on_disk(dir: &Path, stem: &str) -> u64 {
    let prefix = format!("{stem}.");
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Free space a video of `size` bytes still needs. Picture and sound are
/// downloaded as separate pieces and then joined into a new file before the
/// pieces are removed, so at the peak the video is on disk twice.
pub fn space_needed(size: u64, already_on_disk: u64) -> u64 {
    const MARGIN: u64 = 512 << 20;
    (size * 2 + MARGIN).saturating_sub(already_on_disk)
}

fn gb(bytes: u64) -> String {
    let g = bytes as f64 / 1e9;
    if g >= 10.0 { format!("{g:.0} GB") } else { format!("{g:.1} GB") }
}

/// "C:" for a path on drive C, else the folder itself.
fn drive_of(dir: &Path) -> String {
    match dir.components().next() {
        Some(std::path::Component::Prefix(p)) => p.as_os_str().to_string_lossy().trim_start_matches(r"\\?\").to_string(),
        _ => dir.display().to_string(),
    }
}

pub fn not_enough_space(dir: &Path, needed: u64, free: u64) -> String {
    format!(
        "Not enough space on {}: this video needs about {} free (the picture and sound are downloaded separately and then joined into one file), but only {} is free. Free up space or choose a folder on another drive, then try again.",
        drive_of(dir),
        gb(needed),
        gb(free)
    )
}

/// yt-dlp's message when ffmpeg couldn't join or convert the file.
pub fn is_postprocess_failure(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("conversion failed") || e.contains("no space left on device") || e.contains("there is not enough space on the disk")
}

pub fn ran_out_while_joining(dir: &Path, needed: u64, free: u64) -> String {
    format!(
        "{} ran out of space while joining the picture and sound into one file (that needs about {} free; {} is free). The downloaded parts are kept: free up space and click Try again, and Swoop will finish without downloading them again.",
        drive_of(dir),
        gb(needed),
        gb(free)
    )
}

/// The finished file `<stem>.<ext>` in `dir` (newest if several), ignoring
/// yt-dlp's partial and intermediate files.
pub fn find_output(dir: &Path, stem: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            let p = e.path();
            let ext = p.extension().map(|x| x.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            p.file_stem().is_some_and(|s| s.to_string_lossy() == stem) && !matches!(ext.as_str(), "part" | "ytdl" | "temp" | "")
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

async fn kill_tree(pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = Command::new("taskkill")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .output()
            .await;
    }
}

/// The Python behind a pip-installed yt-dlp (its exe lives in a `Scripts`
/// folder, with python.exe one level up, or beside it in a virtual
/// environment); `None` for a standalone yt-dlp.exe.
fn pip_python(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    dir.file_name().filter(|n| n.eq_ignore_ascii_case("Scripts"))?;
    [dir.parent()?.join("python.exe"), dir.join("python.exe")].into_iter().find(|p| p.is_file())
}

/// Where that Python keeps its packages.
fn site_packages(py: &Path) -> Option<PathBuf> {
    let dir = py.parent()?;
    let root = if dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Scripts")) { dir.parent()? } else { dir };
    Some(root.join("Lib").join("site-packages"))
}

/// yt-dlp's launcher is there but its Python code isn't: a pip upgrade was cut
/// off halfway (pip had already moved the old copy aside to `~t_dlp`).
pub fn is_broken_install(err: &str) -> bool {
    err.contains("No module named 'yt_dlp'") || err.contains("No module named yt_dlp")
}

/// Updates and repairs never run at the same time.
static TOOL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn ytdlp_works(exe: &Path) -> bool {
    command(exe).arg("--version").output().await.is_ok_and(|o| o.status.success())
}

/// `[default]` adds yt-dlp-ejs, the solver YouTube's JavaScript challenges
/// need; without it signed-in requests see only thumbnails. `curl-cffi` lets
/// yt-dlp connect the way a browser does, which some video servers insist on
/// (see `NetworkRetry::try_browser`); where it can't be installed, yt-dlp is
/// still updated without it.
async fn pip_install(py: &Path, upgrade: bool) {
    for package in ["yt-dlp[default,curl-cffi]", "yt-dlp[default]"] {
        let mut cmd = command(py);
        cmd.args(["-m", "pip", "install", "--quiet"]);
        if upgrade {
            cmd.arg("-U");
        }
        if cmd.arg(package).output().await.is_ok_and(|o| o.status.success()) {
            break;
        }
    }
}

/// Reinstalls a broken pip install of yt-dlp. Returns whether it works now.
pub async fn repair_ytdlp() -> bool {
    let _guard = TOOL_LOCK.lock().await;
    let Some(exe) = find_binary("yt-dlp") else { return false };
    if ytdlp_works(&exe).await {
        return true; // repaired meanwhile
    }
    let Some(py) = pip_python(&exe) else { return false };
    // pip's leftovers from the interrupted upgrade.
    if let Some(site) = site_packages(&py) {
        for e in std::fs::read_dir(site).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with("~t_dlp") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    log::warn!("yt-dlp was broken (interrupted update); reinstalling");
    // Forced: pip may still list yt-dlp as installed although its code is gone.
    let _ = command(&py).args(["-m", "pip", "install", "--quiet", "--force-reinstall", "--no-deps", "yt-dlp"]).output().await;
    pip_install(&py, false).await; // and its extras, if any went missing
    ytdlp_works(&exe).await
}

/// Whether the stamp (seconds since 1970) is less than a day old. A missing,
/// unreadable or old-style empty stamp, or one in the future, means "update".
fn updated_recently(stamp: Option<&str>, now: i64) -> bool {
    stamp.and_then(|s| s.trim().parse::<i64>().ok()).is_some_and(|t| (0..24 * 3600).contains(&(now - t)))
}

/// Keeps yt-dlp current (sites change their players often), at most once a
/// day. A standalone yt-dlp.exe updates itself; a pip install is upgraded with
/// that Python's pip, and reinstalled if the upgrade left it broken.
pub async fn update_ytdlp(stamp_file: PathBuf) {
    // The stamp holds the time of the last update. (Its modified time can't be
    // used: rewriting an empty file doesn't change it, so Swoop used to run
    // pip at every start, which made an interrupted upgrade far more likely.)
    let now = chrono::Utc::now().timestamp();
    if updated_recently(std::fs::read_to_string(&stamp_file).ok().as_deref(), now) {
        return;
    }
    let Some(exe) = find_binary("yt-dlp") else { return };
    let _guard = TOOL_LOCK.lock().await;
    match pip_python(&exe) {
        Some(py) => {
            pip_install(&py, true).await;
            if !ytdlp_works(&exe).await {
                drop(_guard);
                if !repair_ytdlp().await {
                    return; // try again next start
                }
            }
        }
        None => {
            let _ = command(&exe).arg("-U").output().await;
        }
    }
    let _ = std::fs::write(&stamp_file, now.to_string());
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default = "slash")]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub host_only: bool,
    pub expiration_date: Option<f64>,
}

fn slash() -> String {
    "/".into()
}

/// Netscape cookies.txt, the format yt-dlp reads.
pub fn netscape_cookies(cookies: &[BrowserCookie]) -> String {
    let mut s = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        let domain = if c.host_only { c.domain.trim_start_matches('.').to_string() } else if c.domain.starts_with('.') { c.domain.clone() } else { format!(".{}", c.domain) };
        let sub = if c.host_only { "FALSE" } else { "TRUE" };
        let secure = if c.secure { "TRUE" } else { "FALSE" };
        let exp = c.expiration_date.map(|e| e as i64).unwrap_or(0);
        s.push_str(&format!("{domain}\t{sub}\t{}\t{secure}\t{exp}\t{}\t{}\n", c.path, c.name, c.value));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_from_formats() {
        let v = serde_json::json!({
            "title": "Clip", "extractor_key": "Youtube", "webpage_url": "https://x",
            "formats": [
                {"format_id": "140", "vcodec": "none", "acodec": "mp4a", "tbr": 128.0, "filesize": 1000},
                {"format_id": "137", "vcodec": "avc1", "acodec": "none", "height": 1080, "tbr": 4000.0, "filesize": 50000},
                {"format_id": "136", "vcodec": "avc1", "acodec": "none", "height": 720, "tbr": 2000.0, "filesize": 20000},
                {"format_id": "18", "vcodec": "avc1", "acodec": "mp4a", "height": 360, "tbr": 500.0, "filesize": 5000}
            ]
        });
        let info = parse_info(&v);
        let ids: Vec<_> = info.choices.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["best", "h1080", "h720", "h360", "audio"]);
        let get = |id: &str| info.choices.iter().find(|c| c.id == id).unwrap().size;
        assert_eq!(get("h1080"), Some(51000), "video-only adds best audio");
        assert_eq!(get("h360"), Some(5000), "muxed format stands alone");
        assert_eq!(get("best"), get("h1080"));
        assert_eq!(get("audio"), Some(1000));
    }

    #[test]
    fn format_args_by_choice() {
        let a = format_args("h720", true);
        assert!(a.windows(2).any(|w| w[0] == "-S" && w[1] == "res:720,ext:mp4:m4a"));
        assert!(a.contains(&"--merge-output-format".to_string()));
        let a = format_args("audio", true);
        assert!(a.contains(&"-x".to_string()) && !a.contains(&"--merge-output-format".to_string()));
    }

    #[test]
    fn drm_errors_are_explained() {
        assert!(friendly_error("ERROR: [Foo] 123: This video is DRM protected").contains("DRM-protected"));
    }

    #[test]
    fn space_for_a_video_counts_it_twice_minus_what_is_already_there() {
        let gib = 1u64 << 30;
        let margin = 512 << 20;
        assert_eq!(space_needed(84 * gib, 0), 168 * gib + margin, "pieces + joined copy");
        assert_eq!(space_needed(84 * gib, 84 * gib), 84 * gib + margin, "retry: pieces already downloaded");
        assert_eq!(space_needed(1, 10 * gib), 0);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Clip.f315.webm"), vec![0u8; 3000]).unwrap();
        std::fs::write(dir.path().join("Clip.f140.m4a"), vec![0u8; 200]).unwrap();
        std::fs::write(dir.path().join("Clip.temp.mp4"), vec![0u8; 50]).unwrap();
        std::fs::write(dir.path().join("Clip (1).mp4"), vec![0u8; 999]).unwrap();
        assert_eq!(bytes_on_disk(dir.path(), "Clip"), 3250, "only this download's files");
        assert!(free_space(dir.path()).is_some_and(|f| f > 0));
        assert!(free_space(&dir.path().join("not yet created").join("Video")).is_some(), "uses the nearest existing folder");
    }

    #[test]
    fn running_out_of_space_is_explained() {
        assert!(is_postprocess_failure("ERROR: Postprocessing: Conversion failed!"));
        assert!(is_postprocess_failure("ERROR: Postprocessing: [Errno 28] No space left on device"));
        assert!(!is_postprocess_failure("ERROR: Video unavailable"));
        let dir = Path::new(r"C:\Users\me\Downloads\Video");
        let msg = not_enough_space(dir, 182_000_000_000, 1_200_000_000);
        assert!(msg.starts_with("Not enough space on C:") && msg.contains("182 GB") && msg.contains("1.2 GB"), "{msg}");
        let msg = ran_out_while_joining(dir, 91_000_000_000, 20_000_000_000);
        assert!(msg.starts_with("C: ran out of space") && msg.contains("91 GB") && msg.contains("20 GB") && msg.contains("Try again"), "{msg}");
    }

    #[test]
    fn daily_update_stamp() {
        let now = 1_800_000_000;
        assert!(updated_recently(Some(&(now - 3600).to_string()), now));
        assert!(!updated_recently(Some(&(now - 25 * 3600).to_string()), now), "a day old");
        assert!(!updated_recently(Some(""), now), "1.0.7's empty stamp file");
        assert!(!updated_recently(None, now));
        assert!(!updated_recently(Some(&(now + 3600).to_string()), now), "clock went backwards");
    }

    #[test]
    fn interrupted_pip_upgrade_is_recognised() {
        let traceback = r#"Traceback (most recent call last):
  File "<frozen runpy>", line 198, in _run_module_as_main
  File "C:\Python312\Scripts\yt-dlp.exe\__main__.py", line 2, in <module>
ModuleNotFoundError: No module named 'yt_dlp'"#;
        assert!(is_broken_install(traceback));
        assert!(is_broken_install(&friendly_error(traceback)), "the shown error keeps the marker");
        assert!(!is_broken_install("ERROR: [youtube] abc: Video unavailable"));
    }

    /// Installs yt-dlp into a throwaway virtual environment, breaks it the way
    /// an interrupted pip upgrade does (code moved aside to `~t_dlp`) and
    /// checks Swoop reinstalls it. Needs Python and internet, so run on
    /// purpose: `cargo test -- --ignored repairs_an_interrupted_upgrade`.
    #[tokio::test]
    #[ignore]
    async fn repairs_an_interrupted_upgrade() {
        let venv = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("python").args(["-m", "venv"]).arg(venv.path()).status().unwrap().success();
        assert!(ok, "venv created");
        let scripts = venv.path().join("Scripts");
        let pip = std::process::Command::new(scripts.join("python.exe")).args(["-m", "pip", "install", "--quiet", "yt-dlp"]).status().unwrap();
        assert!(pip.success(), "yt-dlp installed into the venv");
        let path = std::env::join_paths(std::iter::once(scripts.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
        // SAFETY: this test runs on its own (it's ignored unless asked for by name).
        unsafe { std::env::set_var("PATH", path) };

        let exe = find_binary("yt-dlp").unwrap();
        assert!(exe.starts_with(&scripts), "uses the venv's yt-dlp: {}", exe.display());
        let site = site_packages(&pip_python(&exe).unwrap()).unwrap();
        std::fs::rename(site.join("yt_dlp"), site.join("~t_dlp")).unwrap();
        // pip moves the package record aside too (seen on his PC); repair must cope either way.
        if std::env::var_os("SWOOP_TEST_MOVE_DIST_INFO").is_some() {
            let info = std::fs::read_dir(&site).unwrap().flatten().find(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("yt_dlp-") && n.ends_with(".dist-info")
            });
            let info = info.unwrap().path();
            std::fs::rename(&info, site.join(format!("~{}", &info.file_name().unwrap().to_string_lossy()[1..]))).unwrap();
        }
        let out = command(&exe).arg("--version").output().await.unwrap();
        assert!(is_broken_install(&String::from_utf8_lossy(&out.stderr)), "break reproduced");

        assert!(repair_ytdlp().await, "repaired");
        assert!(site.join("yt_dlp").is_dir() && !site.join("~t_dlp").exists());
    }

    #[test]
    fn only_thumbnails_counts_as_missing_formats() {
        assert!(is_missing_formats(
            "[youtube] Xrxy_W78SKk: Requested format is not available. Use --list-formats for a list of available formats"
        ));
        assert!(is_missing_formats("WARNING: Only images are available for download."));
        assert!(!is_missing_formats("ERROR: Video unavailable"));
        assert!(!is_transient("Requested format is not available"), "not a network problem");
    }

    #[test]
    fn a_refused_page_is_retried_without_cookies() {
        let refused = "[PornHub] 673a15d14b432: Unable to download webpage: HTTP Error 403: Forbidden (caused by <HTTPError 403: Forbidden>)";
        assert!(signed_out_may_help(refused));
        assert!(signed_out_may_help("[youtube] x: Requested format is not available"));
        assert!(!signed_out_may_help("ERROR: Video unavailable"));
        assert!(!signed_out_may_help("[generic] index-v1-a1: HTTP Error 410: Gone"));
    }

    #[test]
    fn signed_out_retry_leaves_out_every_cookie() {
        let headers = vec![("Cookie".to_string(), "SID=1".to_string()), ("Referer".to_string(), "https://r".to_string())];
        assert!(has_login(&headers, None) && has_login(&[], Some("c.txt")) && !has_login(&headers[1..], None));

        let signed_in = common_args(&headers, None, true);
        assert!(signed_in.contains(&"Cookie:SID=1".to_string()), "header sent when there's no cookies file");
        let signed_in = common_args(&headers, Some("c.txt"), true);
        assert!(signed_in.contains(&"c.txt".to_string()) && !signed_in.contains(&"Cookie:SID=1".to_string()));

        let anon = common_args(&headers, Some("c.txt"), false);
        assert!(!anon.contains(&"--cookies".to_string()) && !anon.iter().any(|a| a.starts_with("Cookie:")), "{anon:?}");
        assert!(anon.contains(&"Referer:https://r".to_string()), "other headers kept");
    }

    const SSL_EOF: &str = "[Eporner] abc: Unable to download JSON metadata: [SSL: UNEXPECTED_EOF_WHILE_READING] EOF occurred in violation of protocol (_ssl.c:1010)";

    #[test]
    fn dropped_connections_are_transient_site_answers_are_not() {
        assert!(is_transient(SSL_EOF));
        assert!(is_transient("ERROR: Unable to download webpage: <urlopen error [Errno 10054] Connection reset by peer>"));
        assert!(is_transient("Read timed out. (read timeout=20.0)"));
        assert!(!is_transient("This video is DRM-protected and can't be downloaded."));
        assert!(!is_transient("ERROR: [generic] Unsupported URL: https://example.com"));
        assert!(!is_transient("ERROR: Video unavailable"));
    }

    /// What yt-dlp reported for pornhub.com, which his provider blocks.
    const BLOCKED: &str = "[PornHub] 6ae541d0bd207: Unable to download webpage: Failed to perform, curl: (35) Recv failure: Connection was reset. See https://curl.se/libcurl/c/libcurl-errors.html first for more details. (caused by SSLError('Failed to perform, curl: (35) Recv failure: Connection was reset.'))";

    #[test]
    fn a_site_cut_off_every_time_is_explained_as_blocked() {
        let mut r = NetworkRetry::new("https://www.retry-test-blocked.example/view_video.php?viewkey=1");
        let mut tries = 1;
        while r.should_retry(BLOCKED).is_some() {
            tries += 1;
        }
        assert!(tries > NetworkRetry::MAX_ATTEMPTS, "resets are often random: retried more than other drops");
        assert_eq!(tries, NetworkRetry::RESET_ATTEMPTS);
        let msg = r.give_up_message(BLOCKED.to_string());
        let n = format!("{tries} tries");
        assert!(msg.contains("retry-test-blocked.example") && msg.contains("block") && msg.contains("VPN") && msg.contains(&n), "{msg}");

        // Other dropped connections keep the general message.
        let mut r = NetworkRetry::new("https://www.retry-test-e.example/v");
        while r.should_retry(SSL_EOF).is_some() {}
        assert!(r.give_up_message(SSL_EOF.to_string()).contains("kept dropping"));

        // Only some tries reset: the connection is flaky, not blocked.
        let mut r = NetworkRetry::new("https://www.retry-test-f.example/v");
        assert!(r.should_retry(SSL_EOF).is_some());
        while r.should_retry(BLOCKED).is_some() {}
        let msg = r.give_up_message(BLOCKED.to_string());
        assert!(msg.contains("kept dropping") && !msg.contains("block"), "{msg}");
    }

    /// yt-dlp's output when pornhub.com's file list request was reset (2026-11-07).
    const NO_FORMATS_AFTER_RESET: &str = r#"WARNING: [PornHub] 64d4a599b042b: Failed to download m3u8 information: HTTP Error 410: Gone
WARNING: [PornHub] 64d4a599b042b: Unable to download JSON metadata: Failed to perform, curl: (35) Recv failure: Connection was reset. See https://curl.se/libcurl/c/libcurl-errors.html first for more details.
ERROR: [PornHub] 64d4a599b042b: No video formats found!; please report this issue on  https://github.com/yt-dlp/yt-dlp/issues?q= , filling out the appropriate issue template. Confirm you are on the latest version using  yt-dlp -U
"#;

    #[test]
    fn no_formats_after_a_dropped_request_is_retried() {
        let e = friendly_error(NO_FORMATS_AFTER_RESET);
        assert!(is_transient(&e) && is_reset(&e), "{e}");
        assert!(NetworkRetry::new("https://www.retry-test-g.example/v").should_retry(&e).is_some());

        // Without a dropped request, "no formats" is the site's answer.
        let plain = "ERROR: [generic] x: No video formats found!\n";
        assert!(friendly_error(plain).contains("No video formats found") && !is_transient(&friendly_error(plain)));
    }

    #[test]
    fn the_pages_error_beats_a_played_streams_error() {
        let page = "Your internet provider seems to block example.com".to_string();
        assert_eq!(keep_error(None, page.clone()), page);
        assert_eq!(keep_error(Some(page.clone()), "[generic] index-v1-a1: HTTP Error 410: Gone".into()), page);
        let drm = "This video is DRM-protected and can't be downloaded.".to_string();
        assert_eq!(keep_error(Some(page), drm.clone()), drm);
    }

    #[test]
    fn a_dead_link_is_replaced_by_the_same_file_on_the_page() {
        let old = "https://s84.cdn.example/pubs/6af16e12.1/720.mp4";
        let page = |urls: &[&str]| urls.iter().map(|u| u.to_string()).collect::<Vec<_>>();
        let now = page(&["https://s84.cdn.example/pubs/6b02aa10.7/1080.mp4", "https://s84.cdn.example/pubs/6b02aa10.7/720.MP4?x=1", "https://s84.cdn.example/pubs/6b02aa10.7/360.mp4"]);
        assert_eq!(same_file_elsewhere(old, &now).as_deref(), Some("https://s84.cdn.example/pubs/6b02aa10.7/720.MP4?x=1"));
        assert_eq!(same_file_elsewhere(old, &page(&[old, "https://s84.cdn.example/pubs/6b02aa10.7/1080.mp4"])), None, "the page still has only the dead link");
        assert_eq!(same_file_elsewhere(old, &page(&["https://a.example/1/720.mp4", "https://a.example/2/720.mp4"])), None, "two candidates: can't tell which");
        assert_eq!(same_file_elsewhere(old, &[]), None);
    }

    #[test]
    fn a_refused_request_is_repeated_like_a_browser() {
        const REFUSED: &str = "[generic] master: Unable to download webpage: HTTP Error 403: Forbidden (caused by <HTTPError 403: Forbidden>)";
        let mut r = NetworkRetry::new("https://cdn.retry-test-browser.example/hls/master.m3u8?t=1");
        assert!(!r.browser, "the normal connection first");
        assert!(!r.try_browser("ERROR: Video unavailable") && !r.try_browser(SSL_EOF), "only a refusal switches");
        assert!(r.try_browser(REFUSED) && r.browser);
        assert!(!r.try_browser(REFUSED), "refused again: nothing more to change");
        r.succeeded();
        assert!(NetworkRetry::new("https://cdn.retry-test-browser.example/hls/index.m3u8").browser, "remembered for this server");
        assert!(!NetworkRetry::new("https://cdn.retry-test-other.example/v").browser);

        assert!(!is_transient(TOO_SLOW), "a lookup that ran out of time isn't repeated");
    }

    #[test]
    fn file_names_give_away_their_height() {
        assert_eq!(height_hint("https://ev.phncdn.com/c6541/videos/202610/19/66357155/480P_2000K_66357155.mp4?validfrom=1&ip=x"), Some(480));
        assert_eq!(height_hint("https://cdn.example/clip-720p.mp4"), Some(720));
        assert_eq!(height_hint("https://cdn.example/1080p"), Some(1080));
        assert_eq!(height_hint("https://cdn.example/66357155.mp4"), None, "no height in the name");
        assert_eq!(height_hint("https://cdn.example/video_1080p60.mp4"), None, "not a whole word");
        assert_eq!(height_hint("https://cdn.example/p/a720p/x.mp4"), None, "only the file name counts");
        assert_eq!(height_hint("https://cdn.example/12p.mp4"), None, "not a video height");
        assert_eq!(height_hint("https://s51.cdn.example/pubs/6af1.7598/1080.mp4"), Some(1080), "a bare usual height");
        assert_eq!(height_hint("https://cdn.example/1234.mp4"), None, "a bare number that isn't a usual height");
    }

    /// How mydaddy.cc writes its player (2026-11): `<source>` tags escaped
    /// inside a script, plus plain download links.
    const SCRIPTED_PLAYER: &str = r#"<script>document.write("<video controls><source src=\"//s51.cdn.example/pubs/6af1.7598/360.mp4\" title=\"360p\" type=\"video/mp4\" /><source src=\"//s51.cdn.example/pubs/6af1.7598/720.mp4\" title=\"720p HD\" type=\"video/mp4\" /><source src=\"//s51.cdn.example/pubs/6af1.7598/1080.mp4\" title=\"1080p\" type=\"video/mp4\" /></video>");</script>
<p>download it: <a href='//s51.cdn.example/pubs/6af1.7598/360.mp4'>360p</a> : <a href='//s51.cdn.example/pubs/6af1.7598/720.mp4'>720p HD</a> : <a href='//s51.cdn.example/pubs/6af1.7598/1080.mp4'>1080p</a></p>
<script>var cfg = {"preview":"https:\/\/img.example\/thumbs\/clip-240p.mp4?t=1&amp;x=2","name":"clip.mp4","codec":"avc1.mp4a"};</script>
<a href="/videos/other.mp4/">a page, not a file</a>"#;

    #[test]
    fn finds_the_video_files_a_page_links_to_best_first() {
        let found = videos_in_page(SCRIPTED_PLAYER, "https://site.example/video/abc/");
        assert_eq!(
            found,
            vec![
                "https://s51.cdn.example/pubs/6af1.7598/1080.mp4",
                "https://s51.cdn.example/pubs/6af1.7598/720.mp4",
                "https://s51.cdn.example/pubs/6af1.7598/360.mp4",
                "https://img.example/thumbs/clip-240p.mp4?t=1&x=2",
            ],
            "escaped and plain links found once each; a bare name, codec string and page path left out"
        );
        assert!(videos_in_page("<p>nothing here</p>", "https://site.example/").is_empty());
        assert!(videos_in_page(SCRIPTED_PLAYER, "not a url").is_empty());
    }

    /// How KVS sites (desisex2.com, 2026-12) give their player the file: a
    /// signed link whose file name ends in a slash.
    const KVS_PLAYER: &str = r#"var flashvars = { video_id: '4434', video_url: 'https://www.kvs.example/get_file/3/0f1e2d/4000/4434/4434.mp4/?v-acctoken=AbC&rnd=1765000000', preview_url: 'https://www.kvs.example/contents/videos_screenshots/4000/4434/preview.jpg', postfix: '.mp4/more/path' };"#;

    #[test]
    fn a_recent_lookup_is_handed_to_the_download() {
        let url = "https://lookup-reuse-test.example/video/1";
        assert!(SavedLookup::for_url(url).is_none(), "never looked up");
        remember_lookup(url, br#"{"id":"1"}"#.to_vec());
        let saved = SavedLookup::for_url(url).expect("looked up just now");
        assert_eq!(std::fs::read(&saved.0).unwrap(), br#"{"id":"1"}"#);
        let path = saved.0.clone();
        drop(saved);
        assert!(!path.exists(), "the temporary copy goes with it");
        assert!(SavedLookup::for_url("https://lookup-reuse-test.example/video/2").is_none(), "another video");
    }

    #[test]
    fn a_signed_link_ending_in_a_slash_is_found_and_matched() {
        let found = videos_in_page(KVS_PLAYER, "https://www.kvs.example/video/4434/title/");
        assert_eq!(found, vec!["https://www.kvs.example/get_file/3/0f1e2d/4000/4434/4434.mp4/?v-acctoken=AbC&rnd=1765000000"], "a path going on after '.mp4/' is not a file");
        let expired = "https://www.kvs.example/get_file/3/9a8b7c/4000/4434/4434.mp4/?v-acctoken=Old&rnd=1764000000";
        assert_eq!(same_file_elsewhere(expired, &found).as_deref(), Some(found[0].as_str()));
        assert_eq!(height_hint("https://www.kvs.example/get_file/3/x/4000/4434/4434_720p.mp4/?t=1"), Some(720), "the name before the slash counts");
    }

    #[test]
    fn a_misread_player_is_not_offered_as_a_video() {
        let misread = serde_json::json!({"_type": "playlist", "extractor": "generic", "entries": [
            {"formats": [{"url": "https://site.example/video/abc/\\\"\\\"", "ext": "unknown_video"}]},
            {"formats": [{"url": "https://site.example/video/abc/\\\"/s51.cdn.example/720.mp4\\\"", "ext": "mp4\\\""}]},
        ]});
        assert!(misread_page(&misread));
        let fine = serde_json::json!({"formats": [{"url": "https://cdn.example/720.mp4", "ext": "mp4"}]});
        assert!(!misread_page(&fine));
    }

    #[test]
    fn retry_switches_to_ipv4_gives_up_after_three_and_remembers_the_host() {
        let mut r = NetworkRetry::new("https://www.retry-test-a.example/video/1");
        assert!(!r.ipv4, "first attempt uses the normal route");
        assert!(r.should_retry(SSL_EOF).is_some());
        assert!(r.ipv4, "retries go over IPv4");
        assert!(r.should_retry(SSL_EOF).is_some());
        assert!(r.should_retry(SSL_EOF).is_none(), "three attempts in total");
        let msg = r.give_up_message(SSL_EOF.to_string());
        assert!(msg.contains("retry-test-a.example") && msg.contains("3 times"), "{msg}");

        // Site answers aren't retried and keep their own message.
        let mut r = NetworkRetry::new("https://www.retry-test-b.example/v");
        assert!(r.should_retry("This video is DRM-protected and can't be downloaded.").is_none());
        assert_eq!(r.give_up_message("Video unavailable".into()), "Video unavailable");

        // IPv4 rescued this host: the next request starts on IPv4.
        let mut r = NetworkRetry::new("https://www.retry-test-c.example/v/1");
        r.should_retry(SSL_EOF);
        r.succeeded();
        assert!(NetworkRetry::new("https://www.retry-test-c.example/v/2").ipv4);
        assert!(!NetworkRetry::new("https://www.retry-test-d.example/v").ipv4, "other sites unaffected");
    }

    fn fake_info(title: &str) -> VideoInfo {
        VideoInfo {
            title: title.into(),
            thumbnail: None,
            duration: None,
            extractor: String::new(),
            webpage_url: String::new(),
            is_live: false,
            choices: vec![],
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cache_runs_one_lookup_for_simultaneous_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = std::sync::Arc::new(InfoCache::new(std::time::Duration::from_secs(600)));
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let lookup = |cache: std::sync::Arc<InfoCache>, calls: std::sync::Arc<AtomicUsize>| async move {
            cache
                .get_or_fetch("https://site/watch?v=1", || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    Ok((fake_info("A"), "https://site/watch?v=1".to_string()))
                })
                .await
        };
        // An advance lookup and a click arriving while it's still running.
        let (a, b) = tokio::join!(lookup(cache.clone(), calls.clone()), lookup(cache.clone(), calls.clone()));
        assert_eq!(a.unwrap().0.title, "A");
        assert_eq!(b.unwrap().0.title, "A");
        // A later click is answered from the cache.
        lookup(cache.clone(), calls.clone()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "only one yt-dlp lookup should run");
        assert!(cache.is_known("https://site/watch?v=1"));
    }

    #[tokio::test]
    async fn cache_forgets_failures_and_expires() {
        let cache = InfoCache::new(std::time::Duration::from_millis(100));
        let failed = cache.get_or_fetch("k", || async { Err("network down".to_string()) }).await;
        assert!(failed.is_err());
        assert!(!cache.is_known("k"), "a failure must not stick");
        let ok = cache.get_or_fetch("k", || async { Ok((fake_info("B"), "k".to_string())) }).await;
        assert_eq!(ok.unwrap().0.title, "B");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!cache.is_known("k"), "entries expire");
    }

    /// Titles with characters outside the Windows code page (’ – and the
    /// replacement character some sites put in titles) used to make Swoop lose
    /// yt-dlp's "saved to" line and mark finished downloads as failed. Runs
    /// offline against the local test server; skipped when yt-dlp isn't installed.
    #[tokio::test(flavor = "multi_thread")]
    async fn titles_with_special_characters_complete() {
        if find_binary("yt-dlp").is_none() {
            eprintln!("yt-dlp not installed; skipping");
            return;
        }
        let srv = swoop_testserver::spawn().await;
        let size = 300_000u64;
        let url = srv.url(&format!("/file/{size}?name=clip.mp4&type=video/mp4"));
        let dir = tempfile::tempdir().unwrap();
        let stem = "Friend\u{2019}s mom \u{2013} broken \u{FFFD} title";
        let job = VideoJob {
            url: &url,
            headers: &[],
            cookies_file: None,
            dest_dir: dir.path(),
            stem,
            choice: "best",
            prefer_mp4: true,
            connections: 4,
            speed_limit_kbps: 0,
            proxy: None,
        };
        let path = download(job, CancellationToken::new(), |_| {})
            .await
            .expect("a finished download must be reported as finished")
            .expect("not cancelled");
        assert!(path.is_file(), "reported path must exist: {}", path.display());
        assert!(path.file_name().unwrap().to_string_lossy().starts_with("Friend\u{2019}s mom"), "{}", path.display());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    }

    /// Network + yt-dlp + ffmpeg. `cargo test -p swoop -- --ignored public_hls`
    #[tokio::test]
    #[ignore]
    async fn downloads_public_hls_stream() {
        let url = "https://devstreaming-cdn.apple.com/videos/streaming/examples/img_bipbop_adv_example_fmp4/master.m3u8";
        let info = info(url, &[], None).await.unwrap();
        // Ask for the smallest resolution the stream offers.
        let lowest = info.choices.iter().filter_map(|c| c.height).min().expect("stream lists resolutions");
        let choice = format!("h{lowest}");
        let dir = tempfile::tempdir().unwrap();
        let mut updates = 0;
        let mut last = VideoProgress::default();
        let job = VideoJob {
            url,
            headers: &[],
            cookies_file: None,
            dest_dir: dir.path(),
            stem: "bipbop",
            choice: &choice,
            prefer_mp4: true,
            connections: 8,
            speed_limit_kbps: 0,
            proxy: None,
        };
        let path = download(job, CancellationToken::new(), |p| {
            updates += 1;
            last = p;
        })
        .await
        .unwrap()
        .unwrap();
        assert!(updates > 0, "progress was reported");
        assert!(last.downloaded > 0);
        assert_eq!(path.extension().unwrap(), "mp4");
        let probe = std::process::Command::new(find_binary("ffprobe").unwrap())
            .args(["-v", "error", "-show_entries", "stream=codec_type,height", "-of", "csv=p=0"])
            .arg(&path)
            .output()
            .unwrap();
        let streams = String::from_utf8_lossy(&probe.stdout);
        assert!(streams.contains("video"), "{streams}");
        assert!(streams.contains("audio"), "audio merged in: {streams}");
        let height: u32 = streams.lines().find_map(|l| l.strip_prefix("video,")).unwrap().trim().parse().unwrap();
        assert_eq!(height, lowest, "picked the requested resolution");
    }

    #[test]
    fn netscape_format() {
        let c = BrowserCookie {
            name: "SID".into(),
            value: "v".into(),
            domain: "youtube.com".into(),
            path: "/".into(),
            secure: true,
            host_only: false,
            expiration_date: Some(1.9e9),
        };
        let s = netscape_cookies(&[c]);
        assert!(s.lines().nth(1).unwrap().starts_with(".youtube.com\tTRUE\t/\tTRUE\t1900000000\tSID\tv"));
    }
}
