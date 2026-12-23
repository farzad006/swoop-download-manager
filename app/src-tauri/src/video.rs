//! Site video downloads through yt-dlp (+ ffmpeg for merging audio and video).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::fetch::Trouble;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Finds a helper executable next to the app (bundled sidecar), on PATH, or
/// where winget puts it.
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
    let winget = std::env::var_os("LOCALAPPDATA").map(|d| Path::new(&d).join("Microsoft").join("WinGet"));
    dirs.into_iter().map(|d| d.join(&file)).find(|p| p.is_file()).or_else(|| find_in_winget(&winget?, &file))
}

/// A program winget installed is on PATH through a link in its `Links` folder,
/// but not for a Swoop started before that, and the link can go missing (an
/// upgrade cut off halfway). The program itself is in its package's folder,
/// often inside another one (`ffmpeg-9.1-full_build\bin`).
fn find_in_winget(winget: &Path, file: &str) -> Option<PathBuf> {
    let link = winget.join("Links").join(file);
    if link.is_file() {
        return Some(link);
    }
    let folders = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()
    };
    let mut found: Vec<PathBuf> = Vec::new();
    for package in folders(&winget.join("Packages")) {
        for dir in std::iter::once(package.clone()).chain(folders(&package)) {
            found.extend([dir.join(file), dir.join("bin").join(file)].into_iter().filter(|p| p.is_file()));
        }
    }
    found.into_iter().max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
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
    /// `size` is worked out from the bit rate, not known.
    #[serde(default)]
    pub approx: bool,
    /// The type the finished file has, when known.
    #[serde(default)]
    pub ext: Option<String>,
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

pub(crate) fn is_youtube(url: &str) -> bool {
    host_of(url).is_some_and(|h| ["youtube.com", "youtu.be", "youtube-nocookie.com"].iter().any(|y| h == *y || h.ends_with(&format!(".{y}"))))
}

/// Whether to show a site the browser's cookies. Most are asked signed in,
/// and signed out only if they refuse. YouTube the other way round: signed out
/// it answers in about a second, while its signed-in players need a JavaScript
/// runtime and take five (and it dislikes accounts used by other programs), so
/// the cookies are kept for videos that can't be read without. But when
/// YouTube takes this PC for a bot, it does so for hours: signed in at once then.
struct Login {
    youtube: bool,
    possible: bool,
    signed_in: bool,
    second: bool,
}

/// When YouTube last insisted on a login to believe it's not a bot.
static BOT_CHECK: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn is_bot_check(err: &str) -> bool {
    err.contains("not a bot")
}

const TOO_MANY: &str = "The site turns away requests from your internet connection at the moment because there were too many. Try again in an hour or two.";
/// Sites that said so, or asked whether it's a bot, and when. More requests
/// would only make it last longer: for a while nothing is looked up there in
/// advance, only what somebody clicks.
static ENOUGH: std::sync::LazyLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> = std::sync::LazyLock::new(Default::default);
const BREAK: std::time::Duration = std::time::Duration::from_secs(2 * 60 * 60);

fn note_break(url: &str, err: &str) {
    if err == TOO_MANY || is_bot_check(err) {
        ENOUGH.lock().unwrap().insert(site_name(url), std::time::Instant::now());
    }
}

pub fn had_enough(url: &str) -> bool {
    ENOUGH.lock().unwrap().get(&site_name(url)).is_some_and(|at| at.elapsed() < BREAK)
}

fn site_name(url: &str) -> String {
    if is_youtube(url) { "youtube.com".into() } else { host_of(url).unwrap_or_default() }
}

impl Login {
    fn new(url: &str, headers: &[(String, String)], cookies_file: Option<&str>) -> Self {
        let checked = BOT_CHECK.lock().unwrap().is_some_and(|at| at.elapsed() < BREAK);
        Self::after_check(url, has_login(headers, cookies_file), checked)
    }

    fn after_check(url: &str, possible: bool, checked: bool) -> Self {
        let youtube = is_youtube(url);
        Self { youtube, possible, signed_in: possible && (!youtube || checked), second: false }
    }

    /// Whether yt-dlp may start a JavaScript runtime.
    fn js(&self) -> bool {
        !self.youtube || self.second || self.signed_in
    }

    /// After a failure: true when asking the other way is worth it.
    fn try_other(&mut self, err: &str) -> bool {
        let worth_it = if self.youtube { !is_transient(err) && !is_locked(err) && err != TOO_SLOW } else { self.signed_in && signed_out_may_help(err) };
        if self.second || !worth_it {
            return false;
        }
        self.second = true;
        self.signed_in = self.possible && self.youtube && !self.signed_in;
        if self.youtube && self.signed_in && is_bot_check(err) {
            *BOT_CHECK.lock().unwrap() = Some(std::time::Instant::now());
        }
        true
    }
}

/// `signed_in: false` leaves out the browser's cookies (file and header).
fn common_args(headers: &[(String, String)], cookies_file: Option<&str>, signed_in: bool) -> Vec<String> {
    let cookies_file = cookies_file.filter(|_| signed_in);
    // A page with several videos: the first one (the rest would only be read
    // for nothing, or be saved under the same name).
    let mut a: Vec<String> = ["--no-playlist", "--playlist-items", "1", "--no-warnings", "--windows-filenames"].map(String::from).to_vec();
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
    if is_locked(&msg) {
        LOCKED.into()
    } else if msg.contains("Unsupported URL") {
        "This site isn't supported for video extraction.".into()
    } else if msg.contains("HTTP Error 429") {
        TOO_MANY.into()
    } else {
        for_people(&msg)
    }
}

/// yt-dlp's message without the parts that are for people who run it by hand:
/// `[site] <id>:` in front of it, advice about its options behind it.
fn for_people(msg: &str) -> String {
    let said = msg.strip_prefix('[').and_then(|m| m.split_once("] ")).and_then(|(_, m)| m.split_once(": ")).map_or(msg, |(_, m)| m);
    let advice = ["Use --", "use --", "See  http", "See http", "; please report this issue", "please report this issue"];
    let end = advice.iter().filter_map(|k| said.find(k)).min().unwrap_or(said.len());
    let short = said[..end].trim().trim_end_matches([';', ',', '(']).trim_end();
    if short.is_empty() {
        return msg.to_string();
    }
    let account = said.contains("--cookies") || said.contains("--username");
    if account && !short.contains("not a bot") {
        return format!("{}. Sign in to the site in your browser, then try again.", short.trim_end_matches('.'));
    }
    short.to_string()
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
                "Your internet provider seems to block {site}: the connection was cut off every time ({} tries). If your browser shows the site, it's probably using its own VPN, which Swoop can't use. Turn on a VPN for the whole PC (for example Cloudflare WARP in WARP mode, not DNS-only) or set a proxy in Options → Advanced, then try again.",
                self.attempt
            );
        }
        format!("The connection to {site} kept dropping (tried {} times). Check your internet or VPN, then try again.", self.attempt)
    }
}

/// Everything a lookup needs besides the address.
#[derive(Clone, Copy, Default)]
pub struct Access<'a> {
    pub headers: &'a [(String, String)],
    pub cookies_file: Option<&'a str>,
    pub proxy: Option<&'a str>,
    /// The user's "prefer MP4" setting: decides which formats make up a quality.
    pub prefer_mp4: bool,
}

pub async fn info(url: &str, access: Access<'_>) -> Result<VideoInfo, String> {
    let mut retry = NetworkRetry::new(url);
    let started = std::time::Instant::now();
    let mut login = Login::new(url, access.headers, access.cookies_file);
    let mut repaired = false;
    loop {
        let found = info_once(url, access, &login, &retry).await;
        if let Err(e) = &found {
            note_break(url, e);
        }
        match found {
            Ok(i) => {
                retry.succeeded();
                return Ok(i);
            }
            Err(e) if retry.try_browser(&e) => {}
            Err(e) if login.try_other(&e) => {}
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

/// The qualities Swoop offers, as the helper wants them (see
/// `ytdlp_worker.py`): `format_args` for each, `{h}` standing for a height.
fn wanted_picks(prefer_mp4: bool) -> Value {
    let picks = ["best", "h{h}", "audio"].map(|id| {
        let args = format_args(id, prefer_mp4);
        let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
        serde_json::json!({ "id": id, "format": after("-f"), "sort": after("-S"), "merge": after("--merge-output-format") })
    });
    Value::Array(picks.to_vec())
}

async fn info_once(url: &str, access: Access<'_>, login: &Login, route: &NetworkRetry) -> Result<VideoInfo, String> {
    let mut args = vec!["-J".to_string()];
    args.extend(common_args(access.headers, access.cookies_file, login.signed_in));
    args.extend(["--socket-timeout".into(), "15".into()]);
    if let Some(p) = access.proxy {
        args.extend(["--proxy".into(), p.into()]);
    }
    if route.ipv4 {
        args.push("--force-ipv4".into());
    }
    if route.browser {
        args.extend(["--impersonate".into(), "chrome".into()]);
    }
    let mut lookup = match crate::worker::look_up(url, &args, login.js(), &wanted_picks(access.prefer_mp4), LOOKUP_LIMIT).await {
        Some(Ok(mut v)) => Lookup { info: v["info"].take(), picks: serde_json::from_value(v["picks"].take()).unwrap_or_default() },
        Some(Err(stderr)) => return Err(friendly_error(&stderr)),
        None => Lookup { info: run_lookup(url, &args).await?, picks: HashMap::new() },
    };
    // A page with several videos (without the helper): its first one.
    if let Some(first) = lookup.info["entries"].as_array_mut().and_then(|e| e.first_mut()) {
        lookup.info = first.take();
    }
    if misread_page(&lookup.info) {
        return Err(MISREAD.into());
    }
    tidy_names(&mut lookup);
    let info = parse_info(&lookup);
    remember_lookup(url, lookup);
    Ok(info)
}

/// What yt-dlp makes up for a player on a site it doesn't know isn't for people:
/// it numbers even a page's only video ("Title (1)"), and a file whose address
/// doesn't say what it is becomes an ".unknown_video". That's most likely an
/// mp4; `named_by_content` puts it right if it isn't.
fn tidy_names(lookup: &mut Lookup) {
    if lookup.info["extractor_key"] == "HTML5MediaEmbed" {
        if let Some(title) = lookup.info["title"].as_str().and_then(|t| t.strip_suffix(" (1)")).map(str::to_owned) {
            lookup.info["title"] = title.into();
        }
    }
    let unknown = |ext: &str| ext == "unknown_video";
    for f in lookup.info["formats"].as_array_mut().into_iter().flatten() {
        if f["ext"].as_str().is_some_and(unknown) {
            f["ext"] = "mp4".into();
        }
    }
    for p in lookup.picks.values_mut() {
        if p.ext.as_deref().is_some_and(unknown) {
            p.ext = Some("mp4".into());
        }
    }
}

/// Renames a finished video whose first bytes say that it's something else than
/// its address had led to believe.
pub fn named_by_content(path: PathBuf) -> PathBuf {
    let mut start = Vec::new();
    let _ = std::fs::File::open(&path).and_then(|f| std::io::Read::read_to_end(&mut std::io::Read::take(f, 64), &mut start));
    let is = match start.as_slice() {
        [0x1a, 0x45, 0xdf, 0xa3, rest @ ..] => Some(if rest.windows(8).any(|w| w == b"matroska") { "mkv" } else { "webm" }),
        [b'F', b'L', b'V', ..] => Some("flv"),
        [b'O', b'g', b'g', b'S', ..] => Some("ogv"),
        _ => None,
    };
    let ext = match (path.extension().and_then(|e| e.to_str()), is) {
        (Some("unknown_video"), is) => is.unwrap_or("mp4"),
        (Some("mp4"), Some(is)) => is,
        _ => return path,
    };
    let better = swoop_engine::unique_path(&path.with_extension(ext));
    if std::fs::rename(&path, &better).is_ok() { better } else { path }
}

/// A lookup by starting yt-dlp, for when the helper isn't running.
async fn run_lookup(url: &str, args: &[String]) -> Result<Value, String> {
    let run = command(&ytdlp()?).args(args).arg("--").arg(url).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    // Stopped (and yt-dlp killed, see `command`) when it takes too long.
    let out = match tokio::time::timeout(LOOKUP_LIMIT, run).await {
        Ok(out) => out.map_err(|e| e.to_string())?,
        Err(_) => return Err(TOO_SLOW.into()),
    };
    if !out.status.success() {
        return Err(friendly_error(&String::from_utf8_lossy(&out.stderr)));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

/// The formats that make up one quality, as yt-dlp chose them, and the type
/// the finished file has.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Pick {
    pub formats: Vec<String>,
    #[serde(default)]
    pub ext: Option<String>,
}

/// What yt-dlp found at an address: its full answer (`-J`), and which of its
/// formats make up each quality (empty when it was read without the helper).
#[derive(Debug, Default)]
pub struct Lookup {
    pub info: Value,
    pub picks: HashMap<String, Pick>,
}

impl Lookup {
    pub fn format(&self, id: &str) -> Option<&Value> {
        self.info["formats"].as_array()?.iter().find(|f| f["format_id"].as_str() == Some(id))
    }

    /// The formats for a quality: that one, else the tallest that isn't
    /// taller, else the best there is (as `format_args` has yt-dlp choose).
    pub fn pick(&self, choice: &str) -> Option<&Pick> {
        let height = |id: &str| id.strip_prefix('h').and_then(|h| h.parse::<u32>().ok());
        let lower = |want| self.picks.iter().filter(|(id, _)| height(id).is_some_and(|h| h <= want)).max_by_key(|(id, _)| height(id)).map(|(_, p)| p);
        self.picks.get(choice).or_else(|| lower(height(choice)?).or_else(|| self.picks.get("best")))
    }

    /// The size of a quality's formats together; `None` if any is unknown.
    fn size_of(&self, pick: &Pick) -> Option<u64> {
        pick.formats.iter().map(|id| self.format(id).and_then(fsize)).sum()
    }
}

/// Recent lookups by address. A download that starts later uses the video
/// addresses in them, or hands them back to yt-dlp (`--load-info-json`),
/// instead of having the page read all over again: seconds saved per video.
static LOOKUPS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, (std::time::Instant, Arc<Lookup>)>>> = std::sync::LazyLock::new(Default::default);
/// Video addresses are signed for an hour or more, usually. One that expired
/// sooner only costs a refused request: the page is then read afresh.
pub const LOOKUP_REUSE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

pub(crate) fn remember_lookup(url: &str, lookup: Lookup) {
    let mut m = LOOKUPS.lock().unwrap();
    m.retain(|_, (at, _)| at.elapsed() < LOOKUP_REUSE);
    if m.len() >= 60 {
        if let Some(oldest) = m.iter().min_by_key(|(_, (at, _))| *at).map(|(u, _)| u.clone()) {
            m.remove(&oldest);
        }
    }
    m.insert(url.to_string(), (std::time::Instant::now(), Arc::new(lookup)));
}

pub fn recent_lookup(url: &str) -> Option<Arc<Lookup>> {
    LOOKUPS.lock().unwrap().get(url).filter(|(at, _)| at.elapsed() < LOOKUP_REUSE).map(|(_, l)| l.clone())
}

/// Forgets a lookup whose addresses don't work, or no longer do.
pub async fn forget_lookup(url: &str) {
    LOOKUPS.lock().unwrap().remove(url);
    if is_youtube(url) {
        crate::worker::change_visitor().await;
    }
}

/// Forgets them all: a setting changed that they depend on.
pub fn forget_lookups() {
    LOOKUPS.lock().unwrap().clear();
}

/// A recent lookup of `url` written to a temporary file for yt-dlp; the file
/// goes when this does.
struct SavedLookup(PathBuf);

impl SavedLookup {
    fn for_url(url: &str) -> Option<Self> {
        let json = serde_json::to_vec(&recent_lookup(url)?.info).ok()?;
        let path = std::env::temp_dir().join(format!("swoop-lookup-{}-{:x}.info.json", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos()));
        std::fs::write(&path, json).ok()?;
        Some(Self(path))
    }
}

impl Drop for SavedLookup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn fsize(f: &Value) -> Option<u64> {
    f["filesize"].as_u64().or_else(|| f["filesize_approx"].as_u64())
}

pub fn parse_info(lookup: &Lookup) -> VideoInfo {
    let v = &lookup.info;
    let formats = v["formats"].as_array().cloned().unwrap_or_default();
    let is_video = |f: &Value| f["vcodec"].as_str().is_some_and(|c| c != "none");
    let is_audio_only = |f: &Value| f["vcodec"].as_str() == Some("none") && f["acodec"].as_str().is_some_and(|c| c != "none");
    let tbr = |f: &Value| f["tbr"].as_f64().unwrap_or(0.0);

    let best_audio = formats.iter().filter(|f| is_audio_only(f)).max_by(|a, b| tbr(a).total_cmp(&tbr(b)));
    let audio_size = best_audio.and_then(fsize);

    let mut heights: Vec<u32> = formats.iter().filter(|f| is_video(f)).filter_map(|f| f["height"].as_u64().map(|h| h as u32)).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();

    let mut choices = vec![Choice { id: "best".into(), label: "Best quality".into(), height: heights.first().copied(), size: None, approx: false, ext: None }];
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
        choices.push(Choice { id: format!("h{h}"), label: format!("{h}p"), height: Some(h), size, approx: false, ext: None });
    }
    if best_audio.is_some() || formats.is_empty() {
        choices.push(Choice { id: "audio".into(), label: "Audio only (MP3)".into(), height: None, size: audio_size, approx: false, ext: Some("mp3".into()) });
    }
    // "Best" resolves to the top resolution.
    choices[0].size = choices.get(1).filter(|c| c.height.is_some()).and_then(|c| c.size);
    // Those sizes are a guess at what yt-dlp would pick; better to know.
    for c in &mut choices {
        if let Some(pick) = lookup.picks.get(&c.id) {
            c.size = lookup.size_of(pick).or(c.size);
            c.approx = c.size.is_some() && !pick.formats.iter().all(|id| lookup.format(id).is_some_and(|f| f["filesize"].is_u64()));
            c.ext = c.ext.take().or_else(|| pick.ext.clone());
        }
    }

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

/// Sites whose films only play inside the site's own app or player: every one
/// is encrypted (DRM). Swoop says so at once instead of trying.
const LOCKED_SITES: &[(&str, &[&str])] = &[
    ("Netflix", &["netflix.com"]),
    ("Prime Video", &["primevideo.com"]),
    ("Disney+", &["disneyplus.com"]),
    ("Max", &["max.com", "hbomax.com"]),
    ("Hulu", &["hulu.com"]),
    ("Apple TV", &["tv.apple.com"]),
    ("Paramount+", &["paramountplus.com"]),
    ("Peacock", &["peacocktv.com"]),
];

/// Whether `url`, typed or copied, is surely the page of one video, not a
/// file to download. Only the big sites' pages are told by their address.
pub fn is_video_page(url: &str) -> bool {
    let (Some(host), Ok(u)) = (host_of(url), url::Url::parse(url)) else { return false };
    let on = |site: &str| host == site || host.ends_with(&format!(".{site}"));
    let has = |key: &str| u.query_pairs().any(|(k, v)| k == key && !v.is_empty());
    let path: Vec<&str> = u.path().split('/').filter(|p| !p.is_empty()).collect();
    let digits = |s: &str| s.len() > 5 && s.bytes().all(|b| b.is_ascii_digit());
    match path.as_slice() {
        ["watch"] => (on("youtube.com") || on("facebook.com")) && has("v"),
        ["shorts" | "live", _] => on("youtube.com"),
        [_] if on("youtu.be") || on("clips.twitch.tv") => true,
        [id] => on("vimeo.com") && digits(id),
        ["video", _, ..] => on("dailymotion.com") || on("bilibili.com"),
        ["videos", id] => on("twitch.tv") && digits(id),
        [_, "clip", _] => on("twitch.tv"),
        [_, "video", id] => on("tiktok.com") && digits(id),
        ["reel", _] => on("instagram.com") || on("facebook.com"),
        ["reels" | "p" | "tv", _] => on("instagram.com"),
        [_, "videos", ..] => on("facebook.com"),
        [_, "status", id, ..] => (on("x.com") || on("twitter.com")) && digits(id),
        _ => false,
    }
}

/// The name of the copy-protected site `url` is on, if it's one.
pub fn locked_site(url: &str) -> Option<&'static str> {
    let host = host_of(url)?;
    let on = |site: &str| host == site || host.ends_with(&format!(".{site}"));
    let amazon = || host.split('.').any(|part| part == "amazon") && url.contains("/gp/video/");
    LOCKED_SITES.iter().find(|(_, hosts)| hosts.iter().any(|h| on(h))).map(|(name, _)| *name).or_else(|| amazon().then_some("Prime Video"))
}

pub fn locked_message(site: &str) -> String {
    format!("{site} locks its videos with copy protection (DRM), so no download manager can save them. To watch offline, use the download button in the {site} app.")
}

pub const LOCKED: &str = "This video is copy-protected (DRM) and can't be downloaded.";

pub fn is_locked(err: &str) -> bool {
    err.contains("DRM")
}

/// The quality a download would get for `id`: that one, else the tallest that
/// isn't taller (see `format_args`), else the best there is.
pub fn choice_for<'a>(info: &'a VideoInfo, id: &str) -> Option<&'a Choice> {
    let by_id = |id: &str| info.choices.iter().find(|c| c.id == id);
    let want: Option<u32> = id.strip_prefix('h').and_then(|h| h.parse().ok());
    let lower = || info.choices.iter().filter(|c| c.id.starts_with('h') && c.height <= want).max_by_key(|c| c.height);
    by_id(id).or_else(|| want.and_then(|_| lower().or_else(|| by_id("best"))))
}

/// A video's title as a file name. Short enough for what's added while it
/// downloads (`.f137.mp4.part.meta`) to still fit a Windows path.
pub fn file_name_for(title: &str, ext: &str) -> String {
    let title = title.trim();
    let short: String = if title.is_empty() { "video" } else { title }.chars().take(150).collect();
    swoop_engine::sanitize_file_name(&format!("{}.{ext}", short.trim_end()))
}

/// The type a video address gives away, else mp4.
pub fn file_ext(url: &str) -> &'static str {
    let name = file_part(url).unwrap_or_default().to_ascii_lowercase();
    ["mp4", "webm", "mkv", "mov", "m4v", "flv", "avi", "mp3", "m4a", "ogg", "opus"].into_iter().find(|e| name.ends_with(&format!(".{e}"))).unwrap_or("mp4")
}

/// The plain video file a page shows: the one its player has open, else the
/// biggest one it loaded (small ones are previews and adverts).
pub fn playing_file(streams: &[crate::capture::MediaStream]) -> Option<&crate::capture::MediaStream> {
    let files = || streams.iter().filter(|s| s.kind == "file");
    files().find(|s| s.playing).or_else(|| files().max_by_key(|s| s.size))
}

/// What the browser extension is told about a page's video.
pub fn for_browser(page_url: &str, found: &InfoResult) -> Value {
    match found {
        Ok((info, _)) => serde_json::json!({
            "pageUrl": page_url, "state": "ready", "title": info.title, "duration": info.duration, "live": info.is_live, "choices": info.choices,
        }),
        Err(e) => serde_json::json!({ "pageUrl": page_url, "state": if is_locked(e) { "locked" } else { "failed" }, "error": e }),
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
    entries: std::sync::Mutex<HashMap<String, Entry>>,
}

struct Entry {
    at: std::time::Instant,
    cell: Arc<tokio::sync::OnceCell<InfoResult>>,
    /// The streams the page had played by then.
    streams: Vec<String>,
}

impl InfoCache {
    pub fn new(ttl: std::time::Duration) -> Self {
        Self { ttl, entries: Default::default() }
    }

    /// A finished, successful lookup that's still remembered, and the address
    /// it was read from.
    pub fn peek(&self, key: &str) -> Option<(VideoInfo, String)> {
        let m = self.entries.lock().unwrap();
        let e = m.get(key).filter(|e| e.at.elapsed() < self.ttl)?;
        e.cell.get()?.as_ref().ok().cloned()
    }

    /// Whether the page had already played `stream` when it was looked up.
    pub fn knew(&self, key: &str, stream: &str) -> bool {
        self.entries.lock().unwrap().get(key).is_some_and(|e| e.streams.iter().any(|s| s == stream))
    }

    pub fn forget(&self, key: &str) {
        self.entries.lock().unwrap().remove(key);
    }

    pub fn forget_all(&self) {
        self.entries.lock().unwrap().clear();
    }

    pub fn is_known(&self, key: &str) -> bool {
        self.entries.lock().unwrap().get(key).is_some_and(|e| e.at.elapsed() < self.ttl)
    }

    pub async fn get_or_fetch<F, Fut>(&self, key: &str, streams: &[String], fetch: F) -> InfoResult
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = InfoResult>,
    {
        let cell = {
            let mut m = self.entries.lock().unwrap();
            m.retain(|_, e| e.at.elapsed() < self.ttl);
            let new = || Entry { at: std::time::Instant::now(), cell: Default::default(), streams: streams.to_vec() };
            m.entry(key.to_string()).or_insert_with(new).cell.clone()
        };
        let result = cell.get_or_init(fetch).await.clone();
        if result.is_err() {
            // Don't remember failures: the next click should try again.
            let mut m = self.entries.lock().unwrap();
            if m.get(key).is_some_and(|e| Arc::ptr_eq(&e.cell, &cell)) {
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
async fn stream_info(url: &str, access: Access<'_>) -> Result<VideoInfo, String> {
    if crate::hls::is_hls(url) {
        if let Ok(i) = crate::hls::info(url, access.headers, access.proxy).await {
            return Ok(i);
        }
    }
    info(url, access).await
}

pub async fn extract(page_url: &str, manifests: &[String], access: Access<'_>) -> InfoResult {
    let Access { headers, cookies_file, proxy, prefer_mp4 } = access;
    let page_host = host_of(page_url);
    if page_host.as_ref().is_some_and(|h| STREAM_FIRST.lock().unwrap().contains(h)) {
        for url in manifests.iter().take(3).filter(|u| crate::hls::is_hls(u)) {
            if let Ok(i) = crate::hls::info(url, headers, proxy).await {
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
        let (url, h, proxy) = (m.clone(), headers.to_vec(), proxy.map(str::to_owned));
        let cookies = cookie_copy.clone().filter(|copy| cookies_file.is_some_and(|c| std::fs::copy(c, copy).is_ok()));
        let task = tauri::async_runtime::spawn(async move {
            stream_info(&url, Access { headers: &h, cookies_file: cookies.as_deref(), proxy: proxy.as_deref(), prefer_mp4 }).await
        });
        (m.clone(), task)
    });
    let mut error = match info(page_url, access).await {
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
        if is_locked(&error) {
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
        if is_locked(&error) {
            break;
        }
        match stream_info(url, access).await {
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
        Some(p) if !is_locked(&next) => p,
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
    /// How many connections there are, and what they've fetched so far (only
    /// when Swoop itself does the fetching).
    pub connections: usize,
    pub segments: Vec<swoop_engine::Segment>,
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
    /// The same limit for what Swoop fetches itself: it can change meanwhile.
    pub limiter: Option<Arc<swoop_engine::RateLimiter>>,
    pub proxy: Option<&'a str>,
}

/// Runs a download. Returns the final file path, or `Ok(None)` when cancelled
/// (what's there is kept and used next time).
pub async fn download(
    job: VideoJob<'_>,
    cancel: CancellationToken,
    mut on_progress: impl FnMut(VideoProgress),
) -> Result<Option<PathBuf>, String> {
    // Swoop itself is much faster at it; yt-dlp takes what it can't do.
    if crate::fetch::takes(&job) {
        match crate::fetch::download(&job, &cancel, &mut on_progress).await {
            Ok(r) => return Ok(r),
            Err(Trouble::Final(e)) => return Err(e),
            Err(Trouble::Elsewhere(e)) => log::info!("leaving this video to yt-dlp: {e}"),
        }
    }
    // A dropped connection is retried (over IPv4); yt-dlp resumes its partial files.
    let mut retry = NetworkRetry::new(job.url);
    let mut login = Login::new(job.url, job.headers, job.cookies_file);
    let mut repaired = false;
    // The lookup made when the video was picked, if recent (see `LOOKUPS`).
    let mut saved = SavedLookup::for_url(job.url);
    loop {
        let from = saved.as_ref().map(|s| s.0.as_path());
        match download_once(&job, login.signed_in, &cancel, &mut on_progress, retry.ipv4, retry.browser, from).await {
            Ok(r) => {
                retry.succeeded();
                return Ok(r);
            }
            // Anything going wrong with the saved lookup: read the page afresh.
            Err(_) if saved.is_some() => saved = None,
            // Refused (403): try once more connecting the way a browser does.
            Err(e) if retry.try_browser(&e) => {}
            // Nothing downloadable signed in: once more without cookies, or
            // the other way round (see `Login`).
            Err(e) if login.try_other(&e) => {}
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
                ..Default::default()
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

/// Bytes already on disk for this download: what Swoop collected so far (see
/// fetch.rs), or yt-dlp's pieces (`<stem>.f315.webm`, `.part`s) and any
/// half-joined `<stem>.temp.mp4`, which a new join overwrites.
pub fn bytes_on_disk(dir: &Path, stem: &str) -> u64 {
    let sizes = |dir: &Path, prefix: &str| -> u64 {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.filter(|e| e.file_name().to_string_lossy().starts_with(prefix)).filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()
    };
    sizes(dir, &format!("{stem}.")) + sizes(&crate::fetch::work_dir(dir, stem), "")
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

/// The disk is full, or ffmpeg couldn't join or convert the file for yt-dlp.
pub fn is_postprocess_failure(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("conversion failed") || e.contains("no space left on device") || e.contains("there is not enough space on the disk")
}

pub fn ran_out_while_joining(dir: &Path, needed: u64, free: u64) -> String {
    format!(
        "{} ran out of space for this video (putting it together needs about {} free; {} is free). What's downloaded is kept: free up space and click Try again, and Swoop will carry on from there.",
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
pub(crate) fn pip_python(exe: &Path) -> Option<PathBuf> {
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
    let _paused = crate::worker::stop_for_update().await;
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
    let _paused = crate::worker::stop_for_update().await;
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

/// The other way round, for what Swoop fetches itself.
pub fn read_cookies(file: &str) -> Vec<BrowserCookie> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let cookie = |line: &str| {
        // Cookies that scripts can't see are marked by a prefix.
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let [domain, sub, path, secure, _, name, value] = line.split('\t').collect::<Vec<_>>()[..] else { return None };
        (!line.starts_with('#')).then(|| BrowserCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: path.into(),
            secure: secure == "TRUE",
            host_only: sub != "TRUE",
            expiration_date: None,
        })
    };
    text.lines().filter_map(cookie).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_leave_out_advice_for_the_command_line() {
        let vimeo = "ERROR: [vimeo] 1084537: The web client only works when logged-in. Use --cookies, --cookies-from-browser, --username and --password, --netrc-cmd, or --netrc (vimeo) to provide account credentials. See  https://github.com/yt-dlp/yt-dlp/wiki/FAQ";
        assert_eq!(friendly_error(vimeo), "The web client only works when logged-in. Sign in to the site in your browser, then try again.");
        assert_eq!(friendly_error("ERROR: [dailymotion] x2: Not found."), "Not found.");
        let bot = friendly_error("ERROR: [youtube] abc: Sign in to confirm you\u{2019}re not a bot. Use --cookies-from-browser or --cookies for the authentication. See  https://github.com/x");
        assert_eq!(bot, "Sign in to confirm you\u{2019}re not a bot.");
        assert!(is_bot_check(&bot), "still recognised after the change of wording");
        let odd = "ERROR: [some] thing: Unable to extract data; please report this issue on  https://github.com/yt-dlp/yt-dlp/issues?q= , filling out the appropriate issue template. Confirm you are on the latest version using  yt-dlp -U";
        assert_eq!(friendly_error(odd), "Unable to extract data");
        for technical in ["--", "http", "[", "yt-dlp"] {
            assert!([vimeo, odd].iter().all(|m| !friendly_error(m).contains(technical)), "{technical}");
        }
    }

    #[test]
    fn files_of_unknown_type_get_a_name_to_keep() {
        let mut found = Lookup {
            info: serde_json::json!({ "extractor_key": "HTML5MediaEmbed", "title": "My clip (1)", "formats": [{ "format_id": "0", "ext": "unknown_video", "url": "http://x/get?id=1" }] }),
            picks: HashMap::from([("best".to_string(), Pick { formats: vec!["0".into()], ext: Some("unknown_video".into()) })]),
        };
        tidy_names(&mut found);
        let info = parse_info(&found);
        assert_eq!((info.title.as_str(), info.choices[0].ext.as_deref()), ("My clip", Some("mp4")));
        let mut own = Lookup { info: serde_json::json!({ "extractor_key": "Youtube", "title": "Part (1)" }), ..Default::default() };
        tidy_names(&mut own);
        assert_eq!(own.info["title"], "Part (1)", "a site's own titles stay");

        let dir = tempfile::tempdir().unwrap();
        let named = |name: &str, content: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            let now = named_by_content(path);
            assert_eq!(std::fs::read(&now).unwrap(), content);
            now.file_name().unwrap().to_string_lossy().into_owned()
        };
        let webm = b"\x1a\x45\xdf\xa3\x42\x82\x84webm and so on";
        let mkv = b"\x1a\x45\xdf\xa3\x42\x82\x88matroska and so on";
        assert_eq!(named("a.mp4", webm), "a.webm");
        assert_eq!(named("b.unknown_video", webm), "b.webm");
        assert_eq!(named("b.unknown_video", mkv), "b.mkv");
        assert_eq!(named("c.unknown_video", b"\0\0\0\x20ftypisom...."), "c.mp4");
        assert_eq!(named("d.unknown_video", b"short"), "d.mp4");
        assert_eq!(named("e.mp4", b"\0\0\0\x20ftypisom...."), "e.mp4");
        assert_eq!(named("f.mkv", webm), "f.mkv");
        assert_eq!(named("a.mp4", webm), "a (1).webm", "never over another file");
    }

    #[test]
    fn knows_the_pages_of_single_videos_by_their_address() {
        for page in [
            "https://www.youtube.com/watch?v=aqz-KE-bpKQ",
            "https://m.youtube.com/watch?app=desktop&v=aqz-KE-bpKQ",
            "https://www.youtube.com/shorts/abc123",
            "https://youtu.be/aqz-KE-bpKQ?si=x",
            "https://vimeo.com/123456789",
            "https://www.dailymotion.com/video/x8abcde",
            "https://www.bilibili.com/video/BV1xx411c7mD/",
            "https://www.twitch.tv/videos/1234567890",
            "https://www.twitch.tv/someone/clip/FunnyName",
            "https://www.tiktok.com/@someone/video/7123456789012345678",
            "https://www.instagram.com/reel/Cabc/",
            "https://www.instagram.com/p/Cabc/",
            "https://www.facebook.com/reel/1234567890",
            "https://www.facebook.com/someone/videos/1234567890",
            "https://www.facebook.com/watch/?v=1234567890",
            "https://x.com/someone/status/1234567890123456789",
        ] {
            assert!(is_video_page(page), "{page}");
        }
        for other in [
            "https://www.youtube.com/",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/@someone/videos",
            "https://vimeo.com/features",
            "https://www.facebook.com/someone",
            "https://www.instagram.com/someone/",
            "https://x.com/someone",
            "https://notyoutube.com/watch?v=abc",
            "https://example.com/video/abc",
            "https://example.com/files/movie.mp4",
            "not an address",
        ] {
            assert!(!is_video_page(other), "{other}");
        }
    }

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
        let mut lookup = Lookup { info: v, picks: HashMap::new() };
        let info = parse_info(&lookup);
        let ids: Vec<_> = info.choices.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["best", "h1080", "h720", "h360", "audio"]);
        let get = |id: &str| info.choices.iter().find(|c| c.id == id).unwrap().size;
        assert_eq!(get("h1080"), Some(51000), "video-only adds best audio");
        assert_eq!(get("h360"), Some(5000), "muxed format stands alone");
        assert_eq!(get("best"), get("h1080"));
        assert_eq!(get("audio"), Some(1000));

        // With yt-dlp's own choice known, the size is that choice's.
        let pick = |formats: &[&str], ext: &str| Pick { formats: formats.iter().map(|f| f.to_string()).collect(), ext: Some(ext.into()) };
        lookup.picks = HashMap::from([("best".into(), pick(&["136", "140"], "mp4")), ("h1080".into(), pick(&["137", "gone"], "mkv"))]);
        let info = parse_info(&lookup);
        let get = |id: &str| info.choices.iter().find(|c| c.id == id).unwrap();
        assert_eq!((get("best").size, get("best").ext.as_deref()), (Some(21000), Some("mp4")));
        assert_eq!((get("h1080").size, get("h1080").ext.as_deref()), (Some(51000), Some("mkv")), "a format of unknown size: the estimate stays");
        assert_eq!(get("audio").ext.as_deref(), Some("mp3"), "converted whatever it was");
    }

    #[test]
    fn a_site_that_has_had_enough_is_left_alone() {
        let busy = friendly_error("ERROR: [site] 1: Unable to download webpage: HTTP Error 429: Too Many Requests (caused by <HTTPError 429: Too Many Requests>)");
        assert!(busy.starts_with("The site") && !busy.contains("429"), "{busy}");
        note_break("https://www.busy.example/v/1", &busy);
        note_break("https://fine.example/v/1", "Video unavailable");
        assert!(had_enough("https://www.busy.example/v/2") && !had_enough("https://fine.example/v/2"));
        note_break("https://www.youtube-nocookie.com/embed/1", "Sign in to confirm you\u{2019}re not a bot.");
        assert!(had_enough("https://youtu.be/2"), "YouTube under any of its names");
    }

    #[test]
    fn youtube_is_asked_signed_out_first_other_sites_signed_in() {
        let cookies = Some("c.txt");
        let mut yt = Login::new("https://www.youtube.com/watch?v=x", &[], cookies);
        assert!(!yt.signed_in && !yt.js(), "the quick way first");
        assert!(!yt.try_other(SSL_EOF), "a dropped connection says nothing about cookies");
        assert!(yt.try_other("[youtube] x: Sign in to confirm your age"));
        assert!(yt.signed_in && yt.js());
        assert!(!yt.try_other("[youtube] x: Private video"), "both ways tried");

        let mut yt = Login::new("https://youtu.be/x", &[], None);
        assert!(yt.try_other("[youtube] x: Requested format is not available") && !yt.signed_in && yt.js(), "no cookies: still once with a JavaScript runtime");

        let mut yt = Login::after_check("https://youtu.be/x", true, true);
        assert!(yt.signed_in && yt.js(), "a bot check a moment ago: signed in at once");
        assert!(yt.try_other("[youtube] x: Video unavailable") && !yt.signed_in);
        assert!(!Login::after_check("https://youtu.be/x", false, true).signed_in, "no cookies to sign in with");
        assert!(is_bot_check("[youtube] x: Sign in to confirm you\u{2019}re not a bot. Use --cookies"));

        let mut site = Login::new("https://notyoutube.com/v/1", &[], cookies);
        assert!(site.signed_in && site.js());
        assert!(!site.try_other("ERROR: Video unavailable"), "the site's answer");
        assert!(site.try_other("HTTP Error 403: Forbidden") && !site.signed_in);
        assert!(!site.try_other("HTTP Error 403: Forbidden"));
        assert!(!Login::new("https://site.example/v", &[], None).try_other("HTTP Error 403: Forbidden"), "never signed in: nothing to change");
    }

    #[test]
    fn the_helper_is_asked_for_the_formats_a_download_would_take() {
        let picks = wanted_picks(true);
        let of = |id: &str| picks.as_array().unwrap().iter().find(|p| p["id"] == id).unwrap().clone();
        for (id, choice) in [("best", "best"), ("audio", "audio"), ("h{h}", "h720")] {
            let args = format_args(choice, true);
            let after = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
            let fill = |v: &Value| v.as_str().map(|s| s.replace("{h}", "720"));
            let p = of(id);
            assert_eq!((fill(&p["format"]), fill(&p["sort"]), fill(&p["merge"])), (after("-f"), after("-S"), after("--merge-output-format")), "{choice}");
        }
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
        let e = friendly_error("ERROR: [Foo] 123: This video is DRM protected");
        assert!(is_locked(&e) && e == LOCKED);
        assert!(!is_locked(&friendly_error("ERROR: [Foo] 123: Video unavailable")));
    }

    #[test]
    fn sites_that_lock_their_films_are_known_by_address() {
        for (url, site) in [
            ("https://www.netflix.com/watch/80057281?trackId=1", Some("Netflix")),
            ("https://www.primevideo.com/detail/0ABC", Some("Prime Video")),
            ("https://www.amazon.in/gp/video/detail/B0ABC", Some("Prime Video")),
            ("https://www.disneyplus.com/play/1", Some("Disney+")),
            ("https://tv.apple.com/show/x", Some("Apple TV")),
            ("https://www.amazon.in/dp/B0ABC", None),
            ("https://www.apple.com/newsroom/", None),
            ("https://notnetflix.com/watch/1", None),
            ("https://www.climax.com/video/1", None),
            ("https://www.youtube.com/watch?v=netflix.com", None),
        ] {
            assert_eq!(locked_site(url), site, "{url}");
        }
        let said = locked_message("Netflix");
        assert!(is_locked(&said) && said.starts_with("Netflix"), "{said}");
        assert_eq!(for_browser("https://x", &Err(said))["state"], "locked");
        assert_eq!(for_browser("https://x", &Err("network down".into()))["state"], "failed");
        assert_eq!(for_browser("https://x", &Ok((fake_info("A"), "https://x".into())))["state"], "ready");
    }

    #[test]
    fn a_remembered_quality_the_video_lacks_gives_the_next_lower_one() {
        let choice = |id: &str, height| Choice { id: id.into(), label: id.into(), height, size: None, approx: false, ext: None };
        let info = VideoInfo { choices: vec![choice("best", Some(720)), choice("h720", Some(720)), choice("h360", Some(360)), choice("audio", None)], ..fake_info("A") };
        let get = |id| choice_for(&info, id).map(|c| c.id.as_str());
        assert_eq!(get("h720"), Some("h720"));
        assert_eq!(get("h1080"), Some("h720"));
        assert_eq!(get("h480"), Some("h360"));
        assert_eq!(get("h144"), Some("best"), "nothing that small: what yt-dlp falls back to");
        assert_eq!((get("best"), get("audio")), (Some("best"), Some("audio")));
        assert_eq!(choice_for(&fake_info("no list"), "audio").map(|c| &c.id), None);
    }

    #[test]
    fn a_title_becomes_a_file_name_that_fits() {
        assert_eq!(file_name_for("  A: \"clip\"?  ", "mp4"), swoop_engine::sanitize_file_name("A: \"clip\"?.mp4"));
        assert_eq!(file_name_for("", "mp4"), "video.mp4");
        let long = file_name_for(&"x".repeat(400), "webm");
        assert!(long.len() < 180 && long.ends_with(".webm"));
        assert_eq!(file_ext("https://cdn/x/720.webm?sig=.mp4"), "webm");
        assert_eq!(file_ext("https://cdn/x/4434.mp4/?v=1"), "mp4");
        assert_eq!(file_ext("https://cdn/get?id=5"), "mp4");
    }

    #[test]
    fn the_file_being_played_is_the_one_to_take() {
        let file = |url: &str, size, playing| crate::capture::MediaStream { url: url.into(), kind: "file".into(), mime: None, size, playing };
        let advert_first = [file("ad", Some(9_000_000), false), file("film", Some(2_000_000), true)];
        assert_eq!(playing_file(&advert_first).map(|s| s.url.as_str()), Some("film"));
        let unknown = [file("preview", Some(700_000), false), file("film", Some(90_000_000), false)];
        assert_eq!(playing_file(&unknown).map(|s| s.url.as_str()), Some("film"), "the biggest");
        let stream = [crate::capture::MediaStream { kind: "hls".into(), ..file("a.m3u8", None, true) }];
        assert!(playing_file(&stream).is_none(), "a stream isn't a file");
    }

    #[test]
    fn programs_are_found_where_winget_puts_them() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |p: &str| {
            let p = tmp.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"exe").unwrap();
            p
        };
        assert_eq!(find_in_winget(tmp.path(), "ffmpeg.exe"), None, "no winget at all");
        let inner = make("Packages/Gyan.FFmpeg_x/ffmpeg-9.1-full_build/bin/ffmpeg.exe");
        assert_eq!(find_in_winget(tmp.path(), "ffmpeg.exe"), Some(inner));
        let direct = make("Packages/yt-dlp.yt-dlp_x/yt-dlp.exe");
        assert_eq!(find_in_winget(tmp.path(), "yt-dlp.exe"), Some(direct));
        let link = make("Links/ffmpeg.exe");
        assert_eq!(find_in_winget(tmp.path(), "ffmpeg.exe"), Some(link), "the link when there is one");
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
        std::fs::create_dir(dir.path().join("Clip.swoop")).unwrap();
        std::fs::write(dir.path().join("Clip.swoop").join("137.mp4.part"), vec![0u8; 700]).unwrap();
        assert_eq!(bytes_on_disk(dir.path(), "Clip"), 3950);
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
        remember_lookup(url, Lookup { info: serde_json::json!({"id": "1"}), picks: HashMap::new() });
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
                .get_or_fetch("https://site/watch?v=1", &[], || async {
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
        let failed = cache.get_or_fetch("k", &[], || async { Err("network down".to_string()) }).await;
        assert!(failed.is_err());
        assert!(!cache.is_known("k"), "a failure must not stick");
        let ok = cache.get_or_fetch("k", &["https://cdn/a.m3u8".into()], || async { Ok((fake_info("B"), "k".to_string())) }).await;
        assert_eq!(ok.unwrap().0.title, "B");
        assert!(cache.knew("k", "https://cdn/a.m3u8") && !cache.knew("k", "https://cdn/b.m3u8"), "a stream that's new since then is another video");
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
            limiter: None,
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
        let info = info(url, Access { prefer_mp4: true, ..Default::default() }).await.unwrap();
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
            limiter: None,
            proxy: None,
        };
        let path = download(job, CancellationToken::new(), |p| {
            updates += 1;
            // Starting and joining it come without numbers.
            if p.phase.is_none() {
                last = p;
            }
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
