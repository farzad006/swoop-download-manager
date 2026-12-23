//! Site videos fetched by Swoop itself. A lookup (see `video::Lookup`) says
//! where a video's files are; Swoop gets them over several connections each,
//! where yt-dlp uses one, and without yt-dlp having to start first. ffmpeg then
//! puts picture and sound into one file, without re-encoding. What this can't
//! do (encrypted or live streams, unusual formats) is left to yt-dlp, and so is
//! whatever goes wrong here.
//!
//! Until it's finished, a video lives in a folder of its own next to where it
//! will be saved: `<name>.swoop`. A file in there without `.part` is complete.

use std::collections::{HashMap, VecDeque};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use swoop_engine::{CancellationToken, Client, Error, HeaderMap, Options, RateLimiter, Segment};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

use crate::manager::append;
use crate::video::{self, Access, BrowserCookie, Lookup, VideoJob, VideoProgress};

/// A stretch of a stream: one request.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub url: String,
    /// First and last byte, when it's only part of a file.
    pub range: Option<(u64, u64)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// A plain file. Some servers slow down answers longer than `max_request`.
    File { url: String, max_request: Option<u64> },
    /// A stream whose pieces are known.
    Pieces(Vec<Piece>),
    /// A stream whose pieces are listed at an address (`.m3u8`).
    Playlist(String),
}

/// One of the files or streams that make up a video: picture, sound or both.
#[derive(Clone, Debug)]
pub struct Track {
    /// The format's name; it also names the temporary file.
    pub id: String,
    pub ext: String,
    pub source: Source,
    pub headers: Vec<(String, String)>,
    pub cookies: Vec<BrowserCookie>,
    pub size: Option<u64>,
    pub picture: bool,
    pub sound: bool,
}

impl Track {
    pub fn headers_for(&self, url: &str) -> Vec<(String, String)> {
        let mut h = self.headers.clone();
        if let Some(c) = crate::capture::cookie_header_for(url, &self.cookies) {
            h.push(("Cookie".into(), c));
        }
        h
    }

    fn file_name(&self) -> String {
        swoop_engine::sanitize_file_name(&format!("{}.{}", self.id.chars().take(60).collect::<String>(), self.ext))
    }
}

/// Everything needed for one quality of a video.
#[derive(Clone, Debug)]
pub struct Plan {
    pub tracks: Vec<Track>,
    /// The type of the finished file.
    pub ext: String,
    /// When the site starts to give it out, if it said so: YouTube, after the
    /// advert before the video.
    pub opens: Option<SystemTime>,
}

impl Plan {
    fn needs_ffmpeg(&self) -> bool {
        !matches!(self.tracks.as_slice(), [t] if matches!(t.source, Source::File { .. }) && t.ext == self.ext)
    }
}

/// How a download ended that Swoop couldn't finish itself.
#[derive(Debug)]
pub enum Trouble {
    /// yt-dlp may still manage.
    Elsewhere(String),
    /// Trying differently won't help.
    Final(String),
}

/// What went wrong with a track.
#[derive(Debug)]
pub enum Fail {
    /// The server refused it: its address may have expired.
    Refused(String),
    Disk(String),
    Other(String),
}

impl Fail {
    pub fn text(self) -> String {
        match self {
            Fail::Refused(e) | Fail::Disk(e) | Fail::Other(e) => e,
        }
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        match e {
            Error::LinkExpired(_) | Error::Http(400..=499) => Fail::Refused(e.to_string()),
            Error::Io(_) => Fail::Disk(e.to_string()),
            e => Fail::Other(e.to_string()),
        }
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e).into()
    }
}

/// How servers have treated Swoop: when one refused it though the address was
/// fresh, or `None` for one that has served it. yt-dlp can imitate a browser's
/// connection where that's what they insist on.
static SERVERS: LazyLock<Mutex<HashMap<String, Option<Instant>>>> = LazyLock::new(Default::default);
const REMEMBER_REFUSAL: Duration = Duration::from_secs(30 * 60);

fn remember_server(site: &str, served: bool) {
    let mut servers = SERVERS.lock().unwrap();
    // One that has served Swoop doesn't insist on a browser: this refusal has
    // some other reason.
    if served || servers.get(site) != Some(&None) {
        servers.insert(site.into(), (!served).then(Instant::now));
    }
}

fn wants_a_browser(site: &str) -> bool {
    SERVERS.lock().unwrap().get(site).copied().flatten().is_some_and(|at| at.elapsed() < REMEMBER_REFUSAL)
}

/// The longest wait for a site to open a video: adverts are shorter.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// "googlevideo.com" for "rr4---sn-x.googlevideo.com": big sites use many hosts.
fn site_of(url: &str) -> Option<String> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_string();
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Some(host);
    }
    let labels: Vec<&str> = host.split('.').collect();
    // Three for names like "cdn.site.co.uk".
    let keep = if labels.len() > 2 && labels[labels.len() - 2].len() <= 3 { 3 } else { 2 };
    Some(labels[labels.len().saturating_sub(keep)..].join("."))
}

impl Source {
    fn address(&self) -> &str {
        match self {
            Source::File { url, .. } | Source::Playlist(url) => url,
            Source::Pieces(p) => p.first().map_or("", |p| &p.url),
        }
    }
}

/// Where a video keeps its files while it's being downloaded.
pub fn work_dir(dest_dir: &Path, stem: &str) -> PathBuf {
    dest_dir.join(format!("{stem}.swoop"))
}

/// The formats of a lookup that make up `choice`, as things to fetch. An error
/// says why they're not for Swoop.
pub fn plan(lookup: &Lookup, choice: &str) -> Result<Plan, String> {
    let info = &lookup.info;
    if info["is_live"] == true || matches!(info["live_status"].as_str(), Some("is_live" | "is_upcoming" | "post_live")) {
        return Err("a live stream".into());
    }
    let pick = lookup.pick(choice).ok_or("yt-dlp hasn't said which formats make up this quality")?;
    let tracks = pick
        .formats
        .iter()
        .map(|id| track(lookup.format(id).ok_or_else(|| format!("format {id} is missing"))?))
        .collect::<Result<Vec<_>, String>>()?;
    if tracks.is_empty() || tracks.len() > 2 {
        return Err(format!("{} formats in one", tracks.len()));
    }
    let ext = if choice == "audio" { "mp3".to_string() } else { pick.ext.clone().unwrap_or_else(|| tracks[0].ext.clone()) };
    let opens = pick.formats.iter().filter_map(|id| lookup.format(id)?["available_at"].as_f64()).fold(0.0, f64::max) as u64;
    Ok(Plan { tracks, ext, opens: (opens > 0).then(|| UNIX_EPOCH + Duration::from_secs(opens)) })
}

/// One of yt-dlp's formats.
fn track(f: &Value) -> Result<Track, String> {
    let text = |k: &str| f[k].as_str().unwrap_or_default().to_string();
    // Things yt-dlp has to do to it that Swoop doesn't know how to.
    for special in ["hls_aes", "extra_param_to_segment_url", "extra_param_to_key_url", "request_data", "hls_media_playlist_data", "ism_params"] {
        if !f[special].is_null() {
            return Err(format!("the format needs {special}"));
        }
    }
    let options = f["downloader_options"].as_object();
    if let Some(k) = options.and_then(|o| o.keys().find(|k| *k != "http_chunk_size")) {
        return Err(format!("the format needs {k}"));
    }
    if f["has_drm"] == true {
        return Err("DRM".into());
    }
    let url = text("url");
    let file = || Source::File { url: url.clone(), max_request: f["downloader_options"]["http_chunk_size"].as_u64() };
    let source = match f["protocol"].as_str().unwrap_or("https") {
        "http" | "https" => file(),
        "http_dash_segments" => match f["fragments"].as_array() {
            Some(list) => Source::Pieces(list.iter().map(|p| fragment(p, &f["fragment_base_url"])).collect::<Option<_>>().ok_or("a piece without an address")?),
            None => file(),
        },
        "m3u8" | "m3u8_native" => Source::Playlist(url.clone()),
        other => return Err(format!("{other} isn't something Swoop can fetch")),
    };
    if !source.address().starts_with("http") {
        return Err("no address to fetch".into());
    }
    let headers = f["http_headers"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())));
    // yt-dlp's DASH files play only in some players until they're rewritten.
    let ext = if text("container").ends_with("_dash") || matches!(source, Source::Pieces(_)) { "dash".into() } else { text("ext") };
    Ok(Track {
        id: text("format_id"),
        ext: if matches!(source, Source::Playlist(_)) { "stream".into() } else { ext },
        source,
        headers: headers.filter(|(k, _)| !k.eq_ignore_ascii_case("cookie")).collect(),
        cookies: cookies_of(f["cookies"].as_str().unwrap_or_default()),
        size: video::fsize(f),
        picture: f["vcodec"] != "none",
        sound: f["acodec"] != "none",
    })
}

fn fragment(p: &Value, base: &Value) -> Option<Piece> {
    let url = match (p["url"].as_str(), p["path"].as_str(), base.as_str()) {
        (Some(u), _, _) => u.to_string(),
        (None, Some(path), Some(base)) => url::Url::parse(base).ok()?.join(path).ok()?.to_string(),
        _ => return None,
    };
    Some(Piece { url, range: None })
}

/// yt-dlp writes the cookies for a format as
/// `a=1; Domain=.site.com; Path=/; Secure; Expires=…; b="x y"; Domain=…`.
fn cookies_of(s: &str) -> Vec<BrowserCookie> {
    let (mut parts, mut quoted, mut from) = (Vec::new(), false, 0);
    for (i, c) in s.char_indices() {
        match c {
            '"' if !s[..i].ends_with('\\') => quoted = !quoted,
            ';' if !quoted => {
                parts.push(&s[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[from..]);
    let mut out: Vec<BrowserCookie> = Vec::new();
    for part in parts.into_iter().map(str::trim).filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        let v = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).map(|v| v.replace("\\\"", "\"").replace("\\\\", "\\")).unwrap_or_else(|| v.to_string());
        match (k.to_ascii_lowercase().as_str(), out.last_mut()) {
            ("domain", Some(c)) => {
                c.host_only = !v.starts_with('.');
                c.domain = v;
            }
            ("path", Some(c)) => c.path = v,
            ("secure", Some(c)) => c.secure = true,
            ("expires" | "version", Some(_)) => {}
            _ => out.push(BrowserCookie { name: k.into(), value: v, domain: String::new(), path: "/".into(), secure: false, host_only: true, expiration_date: None }),
        }
    }
    out
}

/// Whether to try here first: not when an earlier version of Swoop left it to
/// yt-dlp and it's half done, as yt-dlp can carry on from there.
pub fn takes(job: &VideoJob<'_>) -> bool {
    let prefix = format!("{}.", job.stem);
    !std::fs::read_dir(job.dest_dir).into_iter().flatten().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.starts_with(&prefix)
            && e.path().is_file()
            && (name.ends_with(".ytdl") || (name.ends_with(".part") && !append(&e.path(), ".meta").exists()))
    })
}

/// Downloads `job`. `Ok(None)` when it was cancelled; what's there is kept
/// and used next time.
pub async fn download(job: &VideoJob<'_>, cancel: &CancellationToken, on_progress: &mut impl FnMut(VideoProgress)) -> Result<Option<PathBuf>, Trouble> {
    let work = work_dir(job.dest_dir, job.stem);
    // What versions before 1.1 left of a paused stream.
    let _ = std::fs::remove_dir_all(job.dest_dir.join(format!("{}.hls.part", job.stem)));
    let phase = |name: &str| VideoProgress { phase: Some(name.into()), ..Default::default() };
    on_progress(phase("Starting"));
    let give_up = |e: String| {
        let _ = std::fs::remove_dir_all(&work);
        Err(Trouble::Elsewhere(e))
    };
    let (mut fresh, mut refusals) = (false, 0);
    loop {
        let plan = tokio::select! {
            _ = cancel.cancelled() => return Ok(None),
            p = plan_for(job, &mut fresh) => match p {
                Ok(p) => p,
                Err(Trouble::Elsewhere(e)) => return give_up(e),
                Err(e) => return Err(e),
            },
        };
        let sites: Vec<String> = plan.tracks.iter().filter_map(|t| site_of(t.source.address())).collect();
        if sites.iter().any(|s| wants_a_browser(s)) {
            return give_up("this server only answers browsers".into());
        }
        if let Some(wait) = plan.opens.and_then(|at| at.duration_since(SystemTime::now()).ok()) {
            on_progress(phase("Waiting"));
            tokio::select! {
                _ = cancel.cancelled() => return Ok(None),
                _ = tokio::time::sleep(wait.min(LONGEST_WAIT)) => on_progress(phase("Starting")),
            }
        }
        let mut served = false;
        let end = run(job, &plan, &work, cancel, &mut |p: VideoProgress| {
            served |= p.downloaded > 0;
            on_progress(p);
        })
        .await;
        if served {
            sites.iter().for_each(|s| remember_server(s, true));
        }
        match end {
            Ok(done) => return Ok(done),
            Err(Fail::Disk(e)) => return Err(Trouble::Final(e)),
            Err(Fail::Other(e)) => return give_up(e),
            // Signed addresses last a few hours at most: read the page again,
            // once, and carry on from there. YouTube's can also be refused when
            // they're fresh, to some of its visitors: come back as another one.
            Err(Fail::Refused(e)) => {
                video::forget_lookup(job.url).await;
                refusals += 1;
                let youtube = video::is_youtube(job.url);
                if fresh && (refusals > 1 || !youtube) {
                    if e.contains("403") && !youtube && !crate::hls::is_hls(job.url) {
                        sites.iter().for_each(|s| remember_server(s, false));
                    }
                    return give_up(e);
                }
                fresh = true;
            }
        }
    }
}

/// `fresh` is set when the page was read just now.
async fn plan_for(job: &VideoJob<'_>, fresh: &mut bool) -> Result<Plan, Trouble> {
    if crate::hls::is_hls(job.url) {
        *fresh = true;
        return crate::hls::plan(job).await.map_err(Trouble::Elsewhere);
    }
    if video::recent_lookup(job.url).is_none() {
        *fresh = true;
        let access = Access { headers: job.headers, cookies_file: job.cookies_file, proxy: job.proxy, prefer_mp4: job.prefer_mp4 };
        // It fails for yt-dlp's own reasons, after its own retries.
        video::info(job.url, access).await.map_err(|e| if e == video::TOO_SLOW { Trouble::Elsewhere(e) } else { Trouble::Final(e) })?;
    }
    let lookup = video::recent_lookup(job.url).ok_or_else(|| Trouble::Elsewhere("nothing was found".into()))?;
    plan(&lookup, job.choice).map_err(Trouble::Elsewhere)
}

async fn run(job: &VideoJob<'_>, plan: &Plan, work: &Path, cancel: &CancellationToken, on_progress: &mut impl FnMut(VideoProgress)) -> Result<Option<PathBuf>, Fail> {
    // Better to know now than after the download.
    let ffmpeg = match plan.needs_ffmpeg() {
        true => Some(video::find_binary("ffmpeg").ok_or_else(|| Fail::Other("ffmpeg was not found".into()))?),
        false => None,
    };
    std::fs::create_dir_all(work)?;
    let Some(files) = fetch_all(job, plan, work, cancel, on_progress).await? else { return Ok(None) };
    let out = |ext: &str| swoop_engine::unique_path(&job.dest_dir.join(format!("{}.{ext}", job.stem)));
    let saved = match ffmpeg {
        None => {
            let out = out(&plan.ext);
            std::fs::rename(&files[0], &out)?;
            out
        }
        Some(ffmpeg) => {
            on_progress(VideoProgress { phase: Some("Processing".into()), ..Default::default() });
            let joined = tokio::select! {
                _ = cancel.cancelled() => return Ok(None),
                j = join(&ffmpeg, plan, &files, work) => j?,
            };
            let out = out(&joined.extension().map(|e| e.to_string_lossy()).unwrap_or_default());
            std::fs::rename(&joined, &out)?;
            out
        }
    };
    let _ = std::fs::remove_dir_all(work);
    Ok(Some(saved))
}

/// Puts the tracks into one file. If the type yt-dlp chose can't hold them,
/// an .mkv holds anything.
async fn join(ffmpeg: &Path, plan: &Plan, files: &[PathBuf], work: &Path) -> Result<PathBuf, Fail> {
    let mut why = String::new();
    for ext in [plan.ext.as_str(), "mkv"] {
        let joined = work.join(format!("joined.{ext}"));
        let mut cmd = video::command(ffmpeg);
        cmd.current_dir(work).args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        for f in files {
            cmd.arg("-i").arg(f.file_name().unwrap_or(f.as_os_str()));
        }
        if ext == "mp3" {
            let codec = if plan.tracks[0].ext == "mp3" { "copy" } else { "libmp3lame" };
            cmd.args(["-map", "0:a:0", "-c:a", codec, "-q:a", "5"]);
        } else {
            for (i, t) in plan.tracks.iter().enumerate() {
                if t.picture {
                    cmd.args(["-map", &format!("{i}:v:0?")]);
                }
                if t.sound {
                    cmd.args(["-map", &format!("{i}:a:0?")]);
                }
            }
            cmd.args(["-c", "copy"]);
            if matches!(ext, "mp4" | "m4a" | "mov") {
                cmd.args(["-movflags", "+faststart"]);
            }
        }
        let run = cmd.arg(format!("joined.{ext}")).stdout(Stdio::null()).stderr(Stdio::piped()).output().await.map_err(|e| Fail::Other(e.to_string()))?;
        if run.status.success() && joined.metadata().is_ok_and(|m| m.len() > 0) {
            return Ok(joined);
        }
        let _ = std::fs::remove_file(&joined);
        why = String::from_utf8_lossy(&run.stderr).lines().last().unwrap_or("it ended without a word").to_string();
        if video::is_postprocess_failure(&why) {
            return Err(Fail::Disk(why));
        }
        if ext == "mp3" {
            break;
        }
    }
    Err(Fail::Other(format!("ffmpeg couldn't join the parts: {why}")))
}

/// How far a track is.
#[derive(Default)]
struct Meter {
    got: AtomicU64,
    /// Of `got`, what an earlier run had already fetched.
    before: AtomicU64,
    /// 0: unknown.
    total: AtomicU64,
    connections: AtomicUsize,
    segments: Mutex<Vec<Segment>>,
}

impl Meter {
    fn total(&self) -> Option<u64> {
        Some(self.total.load(Ordering::Relaxed)).filter(|t| *t > 0).map(|t| t.max(self.got.load(Ordering::Relaxed)))
    }
}

/// All tracks as one download, for the progress window.
fn overall(meters: &[Arc<Meter>], speed: f64) -> VideoProgress {
    let downloaded = meters.iter().map(|m| m.got.load(Ordering::Relaxed)).sum();
    let total: Option<u64> = meters.iter().map(|m| m.total()).sum();
    let mut segments = Vec::new();
    let mut offset = 0;
    for m in meters {
        let Some(size) = m.total() else { break };
        let own = m.segments.lock().unwrap();
        let whole = [Segment { start: 0, end: size, pos: m.got.load(Ordering::Relaxed) }];
        let list = if own.is_empty() { &whole[..] } else { &own[..] };
        segments.extend(list.iter().map(|s| Segment { start: s.start + offset, end: s.end + offset, pos: s.pos + offset }));
        offset += size;
    }
    VideoProgress {
        downloaded,
        total,
        speed,
        eta_secs: total.filter(|_| speed > 1.0).map(|t| (t.saturating_sub(downloaded) as f64 / speed) as u64),
        phase: None,
        connections: meters.iter().map(|m| m.connections.load(Ordering::Relaxed)).sum(),
        segments,
    }
}

/// What every connection of a download shares.
#[derive(Clone)]
struct Line {
    proxy: Option<String>,
    limiter: Option<Arc<RateLimiter>>,
    stop: CancellationToken,
}

impl Line {
    fn options(&self) -> Options {
        Options { proxy: self.proxy.clone(), global_limiter: self.limiter.clone(), ..Default::default() }
    }
}

/// Fetches all tracks side by side. `None` when cancelled.
async fn fetch_all(job: &VideoJob<'_>, plan: &Plan, work: &Path, cancel: &CancellationToken, on_progress: &mut impl FnMut(VideoProgress)) -> Result<Option<Vec<PathBuf>>, Fail> {
    let line = Line { proxy: job.proxy.map(str::to_owned), limiter: job.limiter.clone(), stop: cancel.child_token() };
    let mut meters = Vec::new();
    let mut tasks = JoinSet::new();
    for (i, track) in plan.tracks.iter().enumerate() {
        // Sound is about a tenth of the picture; it needs fewer connections.
        let connections = if track.picture || plan.tracks.len() == 1 { job.connections } else { job.connections / 4 }.clamp(1, 32);
        let meter = Arc::new(Meter { total: track.size.unwrap_or(0).into(), ..Default::default() });
        meters.push(meter.clone());
        let (track, path, line) = (track.clone(), work.join(track.file_name()), line.clone());
        tasks.spawn(async move { (i, fetch(&track, &path, connections, &line, &meter).await.map(|done| done.then_some(path))) });
    }

    let mut files = vec![None; plan.tracks.len()];
    let mut failed = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let fetched = |meters: &[Arc<Meter>]| -> u64 { meters.iter().map(|m| m.got.load(Ordering::Relaxed).saturating_sub(m.before.load(Ordering::Relaxed))).sum() };
    let (mut last_at, mut last, mut speed) = (Instant::now(), 0, 0f64);
    loop {
        tokio::select! {
            r = tasks.join_next() => match r {
                None => break,
                Some(Ok((i, Ok(path)))) => files[i] = path,
                Some(Ok((_, Err(e)))) => {
                    // The other track only stopped because of this one.
                    failed.get_or_insert(e);
                    line.stop.cancel();
                }
                Some(Err(e)) => {
                    failed.get_or_insert(Fail::Other(e.to_string()));
                    line.stop.cancel();
                }
            },
            _ = tick.tick() => {
                let (now, secs) = (fetched(&meters), last_at.elapsed().as_secs_f64());
                if secs > 0.05 {
                    let rate = now.saturating_sub(last) as f64 / secs;
                    speed = if speed == 0.0 { rate } else { speed * 0.8 + rate * 0.2 };
                    (last_at, last) = (Instant::now(), now);
                }
                on_progress(overall(&meters, speed));
            }
        }
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    match failed {
        Some(e) => Err(e),
        None => files.into_iter().collect::<Option<Vec<_>>>().map(Some).ok_or_else(|| Fail::Other("a part is missing".into())),
    }
}

/// Fetches one track to `path`. `false` when it was stopped.
async fn fetch(track: &Track, path: &Path, connections: usize, line: &Line, meter: &Meter) -> Result<bool, Fail> {
    if let Ok(m) = path.metadata() {
        // From before it was paused.
        for n in [&meter.got, &meter.before, &meter.total] {
            n.store(m.len(), Ordering::Relaxed);
        }
        return Ok(true);
    }
    let pieces = match &track.source {
        Source::File { url, max_request } => return fetch_file(track, url, *max_request, path, connections, line, meter).await,
        Source::Pieces(p) => p.clone(),
        Source::Playlist(url) => tokio::select! {
            _ = line.stop.cancelled() => return Ok(false),
            p = crate::hls::pieces(url, |u| track.headers_for(u), line.proxy.as_deref()) => p?,
        },
    };
    fetch_pieces(track, pieces, path, connections, line, meter).await
}

async fn fetch_file(track: &Track, url: &str, max_request: Option<u64>, path: &Path, connections: usize, line: &Line, meter: &Meter) -> Result<bool, Fail> {
    let headers = track.headers_for(url);
    // Some servers refuse links that come with their page's address (see
    // `Manager::run_http_refused`).
    let mut ways = vec![headers.clone()];
    ways.extend(crate::manager::without_referer(&headers));
    let mut refused = None;
    for headers in ways {
        let req = swoop_engine::Request {
            url: url.into(),
            headers,
            dest_dir: path.parent().unwrap_or(Path::new(".")).into(),
            file_name: path.file_name().map(|n| n.to_string_lossy().into_owned()),
        };
        let stop = line.stop.child_token();
        let handle = swoop_engine::start_with_cancel(req, Options { connections, max_request, ..line.options() }, stop.clone());
        let mut progress = handle.progress.clone();
        let follow = async {
            let (mut started, mut is_page) = (false, false);
            while progress.changed().await.is_ok() {
                let p = progress.borrow_and_update().clone();
                if p.status == swoop_engine::Status::Probing {
                    continue;
                }
                if !started {
                    started = true;
                    meter.before.store(p.downloaded, Ordering::Relaxed);
                    // A dead link can answer with a web page.
                    if p.content_type.as_deref().is_some_and(|t| t.starts_with("text/html")) {
                        is_page = true;
                        stop.cancel();
                    }
                }
                meter.got.store(p.downloaded, Ordering::Relaxed);
                if let Some(t) = p.total {
                    meter.total.store(t, Ordering::Relaxed);
                }
                meter.connections.store(p.connections, Ordering::Relaxed);
                *meter.segments.lock().unwrap() = p.segments;
            }
            is_page
        };
        let (result, is_page) = tokio::join!(handle.wait(), follow);
        if is_page {
            for suffix in ["", ".part", ".part.meta"] {
                let _ = std::fs::remove_file(append(path, suffix));
            }
            return Err(Fail::Refused("a web page came instead of the video".into()));
        }
        match result {
            Err(Error::LinkExpired(403)) if refused.is_none() => refused = Some(Error::LinkExpired(403)),
            Err(e) => return Err(e.into()),
            Ok(o) => return Ok(o.status == swoop_engine::Status::Completed),
        }
    }
    Err(refused.unwrap_or(Error::LinkExpired(403)).into())
}

/// How far a stream got, kept next to its `.part`.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    pieces: usize,
    done: usize,
    bytes: u64,
}

/// Fetches a stream's pieces, several at a time, and writes them one after the
/// other into one file.
async fn fetch_pieces(track: &Track, pieces: Vec<Piece>, path: &Path, connections: usize, line: &Line, meter: &Meter) -> Result<bool, Fail> {
    let (part, meta) = (append(path, ".part"), append(path, ".part.meta"));
    let mut saved: Saved = std::fs::read(&meta).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if saved.pieces != pieces.len() || part.metadata().map_or(0, |m| m.len()) < saved.bytes {
        saved = Saved { pieces: pieces.len(), ..Default::default() };
    }
    let mut out = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&part)?;
    out.set_len(saved.bytes)?; // whatever came after that isn't certain
    out.seek(SeekFrom::End(0))?;
    meter.got.store(saved.bytes, Ordering::Relaxed);
    meter.before.store(saved.bytes, Ordering::Relaxed);
    let known_size = track.size.is_some();

    let net = Net::new(line)?;
    let at_once = Arc::new(Semaphore::new(connections));
    let count = Arc::new(AtomicU64::new(0));
    // In order; the ones behind the first can't be written yet, so there's a
    // limit to how far ahead they may be.
    let mut ahead: VecDeque<JoinHandle<Result<Vec<u8>, Fail>>> = VecDeque::new();
    let (mut next, mut saved_at) = (saved.done, Instant::now());
    let keep = |saved: &Saved| std::fs::write(&meta, serde_json::to_vec(saved).unwrap_or_default());
    let result = loop {
        while ahead.len() < connections * 2 && next < pieces.len() {
            let piece = pieces[next].clone();
            let headers = swoop_engine::header_map(&track.headers_for(&piece.url));
            let (net, at_once, count, limiter) = (net.clone(), at_once.clone(), count.clone(), line.limiter.clone());
            ahead.push_back(tokio::spawn(async move {
                let _place = at_once.acquire_owned().await;
                net.get(&piece, &headers, limiter.as_deref(), &count).await.map(|(_, data)| data)
            }));
            next += 1;
        }
        meter.connections.store(ahead.len().min(connections), Ordering::Relaxed);
        let Some(first) = ahead.front_mut() else { break Ok(true) };
        let data = tokio::select! {
            _ = line.stop.cancelled() => break Ok(false),
            r = first => match r {
                Ok(Ok(data)) => data,
                Ok(Err(e)) => break Err(e),
                Err(e) => break Err(Fail::Other(e.to_string())),
            },
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                meter.got.store(meter.before.load(Ordering::Relaxed) + count.load(Ordering::Relaxed), Ordering::Relaxed);
                continue;
            }
        };
        ahead.pop_front();
        if let Err(e) = out.write_all(&data) {
            break Err(e.into());
        }
        saved.done += 1;
        saved.bytes += data.len() as u64;
        meter.got.store((meter.before.load(Ordering::Relaxed) + count.load(Ordering::Relaxed)).max(saved.bytes), Ordering::Relaxed);
        if !known_size || saved.done == pieces.len() {
            // Pieces are about the same length: the ones done tell the total.
            meter.total.store(saved.bytes / saved.done as u64 * pieces.len() as u64, Ordering::Relaxed);
        }
        if saved_at.elapsed() > Duration::from_secs(1) {
            let _ = keep(&saved);
            saved_at = Instant::now();
        }
    };
    for t in ahead {
        t.abort();
    }
    drop(out);
    if !matches!(result, Ok(true)) {
        let _ = keep(&saved);
        return result;
    }
    std::fs::rename(&part, path)?;
    let _ = std::fs::remove_file(&meta);
    Ok(true)
}

/// The way to a server for small requests: the usual one, and IPv4 for
/// networks whose IPv6 drops connections.
#[derive(Clone)]
pub struct Net {
    any: Client,
    v4: Option<Client>,
}

impl Net {
    fn new(line: &Line) -> Result<Self, Fail> {
        Self::through(line.proxy.as_deref())
    }

    fn through(proxy: Option<&str>) -> Result<Self, Fail> {
        let opts = Options { proxy: proxy.map(str::to_owned), ..Default::default() };
        Ok(Self { any: swoop_engine::client_for(&opts)?, v4: opts.proxy.is_none().then(|| swoop_engine::ipv4_client_for(&opts).ok()).flatten() })
    }

    /// Gets a piece, trying again when the connection fails. `count` grows as
    /// data comes in. Also returns the address it came from in the end.
    async fn get(&self, piece: &Piece, headers: &HeaderMap, limiter: Option<&RateLimiter>, count: &AtomicU64) -> Result<(String, Vec<u8>), Fail> {
        let mut last = String::new();
        for attempt in 0..6u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(150 * u64::from(attempt * attempt))).await;
            }
            let mut data = Vec::new();
            match self.get_once(attempt % 2 == 1, piece, headers, limiter, count, &mut data).await {
                Ok(at) => return Ok((at, data)),
                Err(Fail::Other(e)) => {
                    count.fetch_sub(data.len() as u64, Ordering::Relaxed);
                    last = e;
                }
                Err(e) => return Err(e),
            }
        }
        Err(Fail::Other(last))
    }

    async fn get_once(&self, v4: bool, piece: &Piece, headers: &HeaderMap, limiter: Option<&RateLimiter>, count: &AtomicU64, data: &mut Vec<u8>) -> Result<String, Fail> {
        /// A server that sends nothing for this long is asked again.
        const PATIENCE: Duration = Duration::from_secs(12);
        let slow = |_| Fail::Other("the server stopped answering".into());
        let over = async |v4: bool| {
            let mut req = self.v4.as_ref().filter(|_| v4).unwrap_or(&self.any).get(&piece.url).headers(headers.clone());
            if let Some((from, to)) = piece.range {
                req = req.header("Range", format!("bytes={from}-{to}"));
            }
            let resp = req.send().await.map_err(Error::Network)?;
            match resp.status().as_u16() {
                200..=299 => Ok(resp),
                s @ (408 | 429 | 500..) => Err(Fail::Other(format!("the server answered HTTP {s}"))),
                s => Err(Fail::Refused(format!("the server answered HTTP {s}"))),
            }
        };
        let mut resp = tokio::time::timeout(PATIENCE, swoop_engine::with_second_try(over(v4), || over(!v4))).await.map_err(slow)??;
        let whole = resp.status().as_u16() == 200;
        while let Some(chunk) = tokio::time::timeout(PATIENCE, resp.chunk()).await.map_err(slow)?.map_err(Error::Network)? {
            if let Some(l) = limiter {
                l.acquire(chunk.len() as u64).await;
            }
            count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            data.extend_from_slice(&chunk);
        }
        if let Some((from, to)) = piece.range {
            // A server that doesn't do ranges sent the whole file.
            if whole {
                let piece = data.get(from as usize..=to as usize).unwrap_or_default().to_vec();
                count.fetch_sub((data.len() - piece.len()) as u64, Ordering::Relaxed);
                *data = piece;
            }
            if data.len() as u64 != to - from + 1 {
                return Err(Fail::Other("part of a piece is missing".into()));
            }
        }
        Ok(resp.url().to_string())
    }
}

/// A small text file, such as a playlist, and the address it came from.
pub async fn text(url: &str, headers: &[(String, String)], proxy: Option<&str>) -> Result<(String, String), Fail> {
    let piece = Piece { url: url.into(), range: None };
    let (at, body) = Net::through(proxy)?.get(&piece, &swoop_engine::header_map(headers), None, &AtomicU64::new(0)).await?;
    Ok((at, String::from_utf8_lossy(&body).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::Pick;
    use serde_json::json;

    fn lookup(formats: Value, picks: &[(&str, &[&str], &str)]) -> Lookup {
        let pick = |(id, formats, ext): &(&str, &[&str], &str)| (id.to_string(), Pick { formats: formats.iter().map(|f| f.to_string()).collect(), ext: Some(ext.to_string()) });
        Lookup { info: json!({ "title": "t", "formats": formats }), picks: picks.iter().map(pick).collect() }
    }

    #[test]
    fn a_quality_becomes_a_list_of_things_to_fetch() {
        let l = lookup(
            json!([
                { "format_id": "137", "url": "https://cdn.example/v", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "filesize": 900, "available_at": 1800000000,
                  "downloader_options": { "http_chunk_size": 10485760 }, "http_headers": { "User-Agent": "UA", "Referer": "https://site.example/" }, "container": "mp4_dash",
                  "cookies": "a=1; Domain=.cdn.example; Path=/; Expires=9; b=2; Domain=other.example; Path=/" },
                { "format_id": "140", "url": "https://cdn.example/a", "protocol": "https", "ext": "m4a", "vcodec": "none", "acodec": "mp4a", "filesize_approx": 100, "available_at": 1700000000 },
                { "format_id": "18", "url": "https://cdn.example/both", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a" },
                { "format_id": "dash 1", "url": "https://cdn.example/x.mpd", "protocol": "http_dash_segments", "ext": "webm", "vcodec": "vp9", "acodec": "none",
                  "fragment_base_url": "https://cdn.example/d/", "fragments": [{ "path": "init.webm" }, { "url": "https://cdn2.example/1.webm", "duration": 2.0 }] },
                { "format_id": "locked", "url": "https://cdn.example/x.m3u8", "protocol": "m3u8_native", "ext": "mp4", "hls_aes": { "key": "00" } },
                { "format_id": "old", "url": "rtmp://cdn.example/x", "protocol": "rtmp", "ext": "flv" }
            ]),
            &[("best", &["137", "140"], "mp4"), ("h1080", &["137", "140"], "mp4"), ("h360", &["18"], "mp4"), ("audio", &["140"], "m4a"), ("h2160", &["dash 1", "140"], "mkv"), ("h144", &["locked"], "mp4"), ("h100", &["old"], "flv")],
        );
        let p = plan(&l, "best").unwrap();
        assert_eq!((p.tracks.len(), p.ext.as_str(), p.needs_ffmpeg()), (2, "mp4", true));
        assert_eq!(p.opens, Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000)), "when both can be fetched");
        let video = &p.tracks[0];
        assert_eq!(video.source, Source::File { url: "https://cdn.example/v".into(), max_request: Some(10485760) });
        assert_eq!((video.picture, video.sound, video.size), (true, false, Some(900)));
        assert_eq!((p.tracks[1].picture, p.tracks[1].sound, p.tracks[1].size), (false, true, Some(100)));
        let headers = video.headers_for("https://cdn.example/v");
        assert!(headers.contains(&("Cookie".into(), "a=1".into())) && headers.contains(&("Referer".into(), "https://site.example/".into())), "only that server's cookies: {headers:?}");

        let one = plan(&l, "h720").unwrap();
        assert_eq!((one.tracks[0].id.as_str(), one.needs_ffmpeg(), one.opens), ("18", false, None), "no 720p: the next lower, saved as it is");
        let dash = plan(&l, "h2160").unwrap();
        let piece = |url: &str| Piece { url: url.into(), range: None };
        assert_eq!(dash.tracks[0].source, Source::Pieces(vec![piece("https://cdn.example/d/init.webm"), piece("https://cdn2.example/1.webm")]));
        let audio = plan(&l, "audio").unwrap();
        assert_eq!((audio.ext.as_str(), audio.needs_ffmpeg()), ("mp3", true));

        assert!(plan(&l, "h144").is_err(), "yt-dlp knows how to decrypt it");
        assert!(plan(&l, "h100").is_err(), "not something fetched over HTTP");
        assert!(plan(&Lookup { picks: HashMap::new(), info: l.info.clone() }, "best").is_err(), "looked up without the helper");
        let mut live = l;
        live.info["live_status"] = "is_live".into();
        assert!(plan(&live, "best").is_err());
    }

    #[test]
    fn reads_the_cookies_ytdlp_writes() {
        let c = cookies_of("sid=\"a; \\\"b\\\"\"; Domain=.site.example; Path=/v; Secure; Expires=1800000000; lang=en; Domain=www.site.example; Path=/");
        let got: Vec<_> = c.iter().map(|c| (c.name.as_str(), c.value.as_str(), c.domain.as_str(), c.path.as_str(), c.secure, c.host_only)).collect();
        assert_eq!(got, [("sid", "a; \"b\"", ".site.example", "/v", true, false), ("lang", "en", "www.site.example", "/", false, true)]);
        assert!(cookies_of("").is_empty());
        assert_eq!(site_of("https://rr4---sn-x.googlevideo.com/videoplayback?x").as_deref(), Some("googlevideo.com"));
        assert_eq!(site_of("https://v.cdn.site.co.uk/1").as_deref(), Some("site.co.uk"));
        assert_eq!(site_of("http://127.0.0.1:80/1").as_deref(), Some("127.0.0.1"));
    }

    #[test]
    fn only_a_server_that_never_served_swoop_wants_a_browser() {
        remember_server("strict.example", false);
        assert!(wants_a_browser("strict.example") && !wants_a_browser("new.example"));
        remember_server("strict.example", true);
        assert!(!wants_a_browser("strict.example"), "it has changed its mind");
        remember_server("strict.example", false);
        assert!(!wants_a_browser("strict.example"), "one refused video says nothing about the others there");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waits_until_the_site_opens_a_video() {
        let srv = swoop_testserver::spawn().await;
        let page = srv.url("/page-that-opens-soon");
        let opens = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 2;
        let clip = json!([{ "format_id": "0", "url": srv.url("/file/90000"), "protocol": "http", "ext": "mp4", "available_at": opens }]);
        video::remember_lookup(&page, lookup(clip, &[("best", &["0"], "mp4")]));
        let out = tempfile::tempdir().unwrap();
        let (job, stop, mut phases) = (job(&page, out.path(), "best"), CancellationToken::new(), Vec::new());
        let saved = download(&job, &stop, &mut |p| {
            let early = SystemTime::now() < UNIX_EPOCH + Duration::from_secs(opens);
            assert!(!early || srv.bytes_served() == 0, "asked too early");
            phases.extend(p.phase);
        })
        .await;
        assert_eq!(std::fs::read(saved.unwrap().unwrap()).unwrap(), swoop_testserver::pattern(90_000, 0));
        assert_eq!(phases, ["Starting", "Waiting", "Starting"]);
    }

    #[test]
    fn a_video_ytdlp_began_is_left_to_it() {
        let tmp = tempfile::tempdir().unwrap();
        let begun = |file: &str, more: &[&str]| {
            let dir = tmp.path().join(file);
            std::fs::create_dir_all(&dir).unwrap();
            for f in more.iter().chain([&file]) {
                std::fs::write(dir.join(f), b"x").unwrap();
            }
            let took = takes(&job("https://x.example/v", &dir, "best"));
            !took
        };
        assert!(begun("Clip.f137.mp4.part", &[]) && begun("Clip.mp4.ytdl", &[]));
        assert!(!begun("Clip.mp4.part", &["Clip.mp4.part.meta"]), "Swoop's own, from when it was a plain file");
        assert!(!begun("Clip two.f137.mp4.part", &[]) && !begun("Clip.srt", &[]), "somebody else's");
    }

    fn job<'a>(url: &'a str, dir: &'a Path, choice: &'a str) -> VideoJob<'a> {
        VideoJob { url, headers: &[], cookies_file: None, dest_dir: dir, stem: "Clip", choice, prefer_mp4: true, connections: 4, speed_limit_kbps: 0, limiter: None, proxy: None }
    }

    /// A folder with a short video cut up in every way the tests need, and
    /// where ffmpeg is. `None` when ffmpeg isn't installed.
    async fn media() -> Option<(tempfile::TempDir, PathBuf)> {
        let Some(ffmpeg) = video::find_binary("ffmpeg") else {
            eprintln!("ffmpeg not installed; skipping");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let make = |args: String| {
            let mut c = video::command(&ffmpeg);
            c.current_dir(dir.path()).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args.split_whitespace().map(str::to_owned));
            async move {
                let out = c.output().await.unwrap();
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            }
        };
        make("-f lavfi -i testsrc=size=320x180:rate=25:duration=8 -c:v libx264 -preset ultrafast -g 25 -pix_fmt yuv420p video.mp4".into()).await;
        make("-f lavfi -i sine=frequency=440:duration=8 -c:a aac sound.m4a".into()).await;
        make("-i video.mp4 -c copy -f hls -hls_time 1 -hls_playlist_type vod -hls_segment_type fmp4 -hls_fmp4_init_filename v-init.mp4 -hls_segment_filename v-%d.m4s v.m3u8".into()).await;
        make("-i sound.m4a -c copy -f hls -hls_time 1 -hls_playlist_type vod -hls_segment_filename s-%d.ts s.m3u8".into()).await;
        let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"s.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x180,AUDIO=\"a\"\nv.m3u8\n";
        std::fs::write(dir.path().join("master.m3u8"), master).unwrap();
        Some((dir, ffmpeg))
    }

    /// What ffmpeg says is in a file: "Video", "Audio" and the length in seconds.
    async fn contents(ffmpeg: &Path, file: &Path) -> (Vec<String>, f64) {
        let out = video::command(ffmpeg).args(["-hide_banner", "-i"]).arg(file).args(["-f", "null", "-"]).output().await.unwrap();
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{text}");
        let input = text.split("Stream mapping:").next().unwrap();
        let streams = input.lines().filter(|l| l.trim().starts_with("Stream #0")).map(|l| l.split(": ").nth(1).unwrap_or(l).to_string()).collect();
        let time = input.split("Duration: ").nth(1).unwrap().split(',').next().unwrap().to_string();
        let secs = time.split(':').fold(0.0, |all, part| all * 60.0 + part.parse::<f64>().unwrap());
        (streams, secs)
    }

    async fn get(job: &VideoJob<'_>) -> PathBuf {
        let saved = download(job, &CancellationToken::new(), &mut |_| {}).await.unwrap().unwrap();
        assert!(!work_dir(job.dest_dir, job.stem).exists(), "nothing is left behind");
        saved
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn picture_and_sound_are_fetched_and_joined() {
        let Some((dir, ffmpeg)) = media().await else { return };
        let srv = swoop_testserver::spawn().await;
        srv.serve_dir(dir.path());
        let host = srv.addr.ip().to_string();
        let list = std::fs::read_to_string(dir.path().join("v.m3u8")).unwrap();
        let fragments: Vec<Value> = std::iter::once("v-init.mp4").chain(list.lines().filter(|l| l.ends_with(".m4s"))).map(|f| json!({ "path": f })).collect();
        assert!(fragments.len() > 5);
        let l = lookup(
            json!([
                { "format_id": "v", "url": srv.url("/dir/video.mp4"), "protocol": "http", "ext": "mp4", "vcodec": "avc1", "acodec": "none" },
                { "format_id": "d", "url": "http://x.example/m.mpd", "protocol": "http_dash_segments", "fragment_base_url": srv.url("/dir/"), "fragments": fragments, "ext": "mp4", "vcodec": "avc1", "acodec": "none" },
                { "format_id": "a", "url": srv.url("/dir/sound.m4a?cookie=k=v"), "protocol": "http", "ext": "m4a", "vcodec": "none", "acodec": "mp4a", "cookies": format!("k=v; Domain={host}; Path=/") }
            ]),
            &[("best", &["v", "a"], "mp4"), ("h90", &["d", "a"], "mp4"), ("audio", &["a"], "m4a"), ("h50", &["v"], "mp4")],
        );
        let page = srv.url("/page-1");
        video::remember_lookup(&page, l);
        let out = tempfile::tempdir().unwrap();
        for (choice, name, streams) in [("best", "Clip.mp4", &["Video", "Audio"][..]), ("h90", "Clip (1).mp4", &["Video", "Audio"]), ("audio", "Clip.mp3", &["Audio"]), ("h50", "Clip (2).mp4", &["Video"])] {
            let saved = get(&job(&page, out.path(), choice)).await;
            assert_eq!(saved, out.path().join(name), "{choice}: no file replaces another");
            let (found, secs) = contents(&ffmpeg, &saved).await;
            assert_eq!(found, streams, "{choice}");
            assert!((secs - 8.0).abs() < 0.3, "{choice}: {secs} s");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_with_separate_sound_is_put_together() {
        let Some((dir, ffmpeg)) = media().await else { return };
        let srv = swoop_testserver::spawn().await;
        srv.serve_dir(dir.path());
        let out = tempfile::tempdir().unwrap();
        for (path, choice, streams) in [("master.m3u8", "best", &["Video", "Audio"][..]), ("master.m3u8", "audio", &["Audio"]), ("v.m3u8", "h1080", &["Video"])] {
            let url = srv.url(&format!("/dir/{path}"));
            let saved = get(&job(&url, out.path(), choice)).await;
            let (found, secs) = contents(&ffmpeg, &saved).await;
            assert_eq!(found, streams, "{path} {choice}");
            assert!((secs - 8.0).abs() < 0.3, "{path} {choice}: {secs} s");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_that_gets_stuck_is_not_waited_for() {
        let srv = swoop_testserver::spawn().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("list.txt"), "here").unwrap();
        srv.serve_dir(dir.path());
        let t = Instant::now();
        let (_, got) = text(&srv.url("/dir/list.txt?late=600000"), &[], None).await.unwrap();
        assert_eq!(got, "here");
        assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_paused_video_carries_on_where_it_was() {
        let Some((dir, ffmpeg)) = media().await else { return };
        let srv = swoop_testserver::spawn().await;
        srv.serve_dir(dir.path());
        // Slow enough to be stopped half-way.
        let list = std::fs::read_to_string(dir.path().join("v.m3u8")).unwrap();
        std::fs::write(dir.path().join("slow.m3u8"), list.replace(".m4s", ".m4s?ms=300")).unwrap();
        let url = srv.url("/dir/slow.m3u8");
        let out = tempfile::tempdir().unwrap();
        let job = VideoJob { connections: 2, ..job(&url, out.path(), "best") };
        let stop = CancellationToken::new();
        let halfway = stop.clone();
        let mut last = VideoProgress::default();
        let paused = download(&job, &stop, &mut |p| {
            if p.downloaded > 0 && p.total.is_some_and(|t| p.downloaded * 3 > t) {
                halfway.cancel();
            }
            last = p;
        })
        .await;
        assert!(paused.unwrap().is_none(), "stopped");
        assert!(last.connections > 0 && !last.segments.is_empty(), "{last:?}");
        let work = work_dir(job.dest_dir, job.stem);
        let kept: u64 = std::fs::read_dir(&work).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".part")).map(|e| e.metadata().unwrap().len()).sum();
        assert!(kept > 0);

        let served = srv.bytes_served();
        let saved = get(&job).await;
        let whole: u64 = std::fs::read_dir(dir.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("v-")).map(|e| e.metadata().unwrap().len()).sum();
        let again = srv.bytes_served() - served;
        assert!(again <= whole - kept + 4096, "only the rest: {again} of {whole}, {kept} kept");
        assert_eq!(contents(&ffmpeg, &saved).await.0, ["Video"]);
    }

    /// Offline, but asks yt-dlp again; skipped when it isn't installed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_expired_address_is_looked_up_again() {
        if video::find_binary("yt-dlp").is_none() {
            eprintln!("yt-dlp not installed; skipping");
            return;
        }
        let srv = swoop_testserver::spawn().await;
        let page = srv.url("/file/600000?name=clip.mp4&type=video/mp4");
        let dead = |status: &str| lookup(json!([{ "format_id": "0", "url": srv.url(&format!("/file/600000?{status}")), "protocol": "http", "ext": "mp4" }]), &[("best", &["0"], "mp4")]);
        let out = tempfile::tempdir().unwrap();
        for status in ["status=410", "type=text/html"] {
            video::remember_lookup(&page, dead(status));
            let saved = get(&job(&page, out.path(), "best")).await;
            assert_eq!(std::fs::read(saved).unwrap(), swoop_testserver::pattern(600_000, 0), "{status}");
        }
    }

    /// Real downloads over the internet, timed, for a dozen seconds at most:
    /// `SWOOP_LIVE="<address> <quality>" cargo test -p swoop -- --ignored live_speed --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_speed() {
        const LIMIT: Duration = Duration::from_secs(12);
        let want = std::env::var("SWOOP_LIVE").unwrap_or_else(|_| "https://www.youtube.com/watch?v=YE7VzlLtp-4 h720".into());
        let (url, choice) = want.split_once(' ').unwrap();
        let out = tempfile::tempdir().unwrap();
        let job = VideoJob { connections: 8, ..job(url, out.path(), choice) };
        crate::worker::warm_up().await;
        let started = Instant::now();
        let access = Access { headers: &[], cookies_file: None, proxy: None, prefer_mp4: true };
        let info = video::info(url, access).await.unwrap();
        println!("lookup {:?}: {}", started.elapsed(), info.title);
        let (started, mut first, mut last) = (Instant::now(), None, VideoProgress::default());
        let stop = CancellationToken::new();
        let full = download(&job, &stop.clone(), &mut |p| {
            if p.downloaded > 0 {
                first.get_or_insert(started.elapsed());
            }
            if started.elapsed() > LIMIT {
                stop.cancel();
            }
            if p.phase.is_none() {
                last = p;
            }
        })
        .await
        .unwrap();
        let (got, took) = (last.downloaded as f64 / 1e6, started.elapsed());
        println!("{got:.1} of {:.1} MB in {took:?}: {:.1} MB/s; first bytes after {first:?}; finished: {}", last.total.unwrap_or(0) as f64 / 1e6, got / took.as_secs_f64(), full.is_some());
    }
}
