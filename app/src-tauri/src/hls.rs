//! HLS streams (`.m3u8`) downloaded by Swoop itself: the playlist is read,
//! its pieces fetched several at a time, and ffmpeg joins them without
//! re-encoding. Starting yt-dlp costs ~5 s on a slow PC before it reads a
//! byte, and it then reads the playlist again; this way a typical 30 MB
//! stream takes a few seconds in all. Anything unusual (encrypted pieces,
//! byte ranges, live streams, audio in its own playlist, audio only) is left
//! to yt-dlp, and so is any stream this can't finish.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use swoop_engine::{Client, HeaderMap};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::video::{Choice, VideoInfo, VideoJob, VideoProgress};

/// True for addresses whose path ends in `.m3u8`.
pub fn is_hls(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".m3u8"))
}

/// Whether a download is one this module takes on (before yt-dlp).
pub fn takes(job: &VideoJob<'_>) -> bool {
    is_hls(job.url) && job.choice != "audio" && job.speed_limit_kbps == 0
}

#[derive(Clone, Debug, PartialEq)]
pub struct Variant {
    pub url: String,
    pub bandwidth: u64,
    pub height: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    /// fMP4 streams' header piece (`#EXT-X-MAP`), joined in front.
    pub init: Option<String>,
    pub segments: Vec<String>,
    pub duration: f64,
}

#[derive(Debug, PartialEq)]
pub enum Playlist {
    /// The qualities on offer, each its own playlist.
    Master(Vec<Variant>),
    Media(Media),
}

/// `KEY=value,KEY="quoted, value"` → pairs (keys upper-cased).
fn attributes(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().trim_start_matches(',').trim().to_ascii_uppercase();
        rest = &rest[eq + 1..];
        let value = if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            rest = r.get(end + 1..).unwrap_or("");
            r[..end].to_string()
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            let v = rest[..end].trim().to_string();
            rest = &rest[end..];
            v
        };
        rest = rest.strip_prefix(',').unwrap_or(rest);
        out.push((key, value));
    }
    out
}

fn attr<'a>(a: &'a [(String, String)], key: &str) -> Option<&'a str> {
    a.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Reads a playlist; `base` is the address it came from (pieces may be
/// relative to it). An error means "not for us": yt-dlp takes over.
pub fn parse(text: &str, base: &str) -> Result<Playlist, String> {
    let base = Url::parse(base).map_err(|e| e.to_string())?;
    let join = |u: &str| base.join(u).map(|u| u.to_string()).map_err(|e| e.to_string());
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next().map(|l| l.trim_start_matches('\u{feff}')) != Some("#EXTM3U") {
        return Err("not an HLS playlist".into());
    }
    let (mut variants, mut media, mut ended) = (Vec::new(), Media::default(), false);
    let mut quality: Option<(u64, Option<u32>)> = None;
    for line in lines {
        if let Some(a) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let a = attributes(a);
            let bandwidth = attr(&a, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0);
            let height = attr(&a, "RESOLUTION").and_then(|r| r.split(['x', 'X']).nth(1)).and_then(|h| h.trim().parse().ok());
            quality = Some((bandwidth, height));
        } else if let Some(a) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attributes(a);
            if attr(&a, "TYPE") == Some("AUDIO") && attr(&a, "URI").is_some() {
                return Err("the sound is a separate stream".into());
            }
        } else if let Some(a) = line.strip_prefix("#EXT-X-KEY:") {
            if attr(&attributes(a), "METHOD").is_some_and(|m| m != "NONE") {
                return Err("the stream is encrypted".into());
            }
        } else if let Some(a) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attributes(a);
            if attr(&a, "BYTERANGE").is_some() {
                return Err("the stream uses byte ranges".into());
            }
            media.init = Some(join(attr(&a, "URI").ok_or("a header piece without an address")?)?);
        } else if line.starts_with("#EXT-X-BYTERANGE") {
            return Err("the stream uses byte ranges".into());
        } else if let Some(d) = line.strip_prefix("#EXTINF:") {
            media.duration += d.split(',').next().and_then(|x| x.trim().parse::<f64>().ok()).unwrap_or(0.0);
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if line.starts_with('#') {
            // Other tags don't matter here.
        } else if let Some((bandwidth, height)) = quality.take() {
            variants.push(Variant { url: join(line)?, bandwidth, height });
        } else {
            media.segments.push(join(line)?);
        }
    }
    if !variants.is_empty() {
        return Ok(Playlist::Master(variants));
    }
    if media.segments.is_empty() {
        return Err("the playlist is empty".into());
    }
    if !ended {
        return Err("a live stream".into());
    }
    Ok(Playlist::Media(media))
}

/// The quality to download: `best`, or the tallest no taller than `h<height>`
/// (the smallest if all are taller). `None` for audio only.
pub fn pick<'a>(variants: &'a [Variant], choice: &str) -> Option<&'a Variant> {
    let rank = |v: &&Variant| (v.height.unwrap_or(0), v.bandwidth);
    match choice {
        "audio" => None,
        c if c.starts_with('h') => {
            let want: u32 = c[1..].parse().ok()?;
            variants.iter().filter(|v| v.height.is_some_and(|h| h <= want)).max_by_key(rank).or_else(|| variants.iter().min_by_key(rank))
        }
        _ => variants.iter().max_by_key(rank),
    }
}

/// The quality list for the download window, like `video::parse_info`'s.
pub fn choices(variants: &[Variant]) -> Vec<Choice> {
    let mut heights: Vec<u32> = variants.iter().filter_map(|v| v.height).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    let mut c = vec![Choice { id: "best".into(), label: "Best quality".into(), height: heights.first().copied(), size: None }];
    c.extend(heights.into_iter().map(|h| Choice { id: format!("h{h}"), label: format!("{h}p"), height: Some(h), size: None }));
    c
}

enum Failure {
    Retry(String),
    Fatal(String),
}

async fn get_once(client: &Client, url: &str, headers: &HeaderMap) -> Result<(String, Vec<u8>), Failure> {
    let resp = client.get(url).headers(headers.clone()).send().await.map_err(|e| Failure::Retry(e.to_string()))?;
    let status = resp.status().as_u16();
    if status >= 400 {
        let msg = format!("the server answered HTTP {status}");
        return Err(if status >= 500 || status == 429 { Failure::Retry(msg) } else { Failure::Fatal(msg) });
    }
    let final_url = resp.url().to_string();
    let body = resp.bytes().await.map_err(|e| Failure::Retry(e.to_string()))?;
    Ok((final_url, body.to_vec()))
}

/// GET with a few retries for dropped connections; refusals end it at once.
/// Returns the address it ended up at (after redirects) and the body.
async fn get(client: &Client, url: &str, headers: &HeaderMap) -> Result<(String, Vec<u8>), String> {
    let mut last = String::new();
    for attempt in 0..5u64 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
        }
        match tokio::time::timeout(Duration::from_secs(30), get_once(client, url, headers)).await {
            Ok(Ok(r)) => return Ok(r),
            Ok(Err(Failure::Fatal(e))) => return Err(e),
            Ok(Err(Failure::Retry(e))) => last = e,
            Err(_) => last = "the server stopped answering".into(),
        }
    }
    Err(last)
}

async fn playlist(client: &Client, url: &str, headers: &HeaderMap) -> Result<Playlist, String> {
    let (at, body) = get(client, url, headers).await?;
    parse(&String::from_utf8_lossy(&body), &at)
}

/// The quality list of a stream, read in a second or two (yt-dlp needs ten).
/// The title is a placeholder: the browser tab's is used (see `Manager::video_info`).
pub async fn info(url: &str, headers: &[(String, String)]) -> Result<VideoInfo, String> {
    let client = swoop_engine::build_client(&swoop_engine::Options::default()).map_err(|e| e.to_string())?;
    let (choices, duration) = match playlist(&client, url, &swoop_engine::header_map(headers)).await? {
        Playlist::Master(v) => (choices(&v), None),
        Playlist::Media(m) => (choices(&[]), Some(m.duration)),
    };
    Ok(VideoInfo {
        title: "video".into(),
        thumbnail: None,
        duration,
        extractor: "HLS".into(),
        webpage_url: url.into(),
        is_live: false,
        choices,
    })
}

fn piece_path(work: &Path, i: usize) -> PathBuf {
    work.join(format!("{i:05}.seg"))
}

/// The folder for a download's pieces. Pieces from an earlier, paused run are
/// kept if the stream still has the same number of them.
fn work_dir(job: &VideoJob<'_>, pieces: usize) -> Result<PathBuf, String> {
    let work = job.dest_dir.join(format!("{}.hls.part", job.stem));
    let plan = pieces.to_string();
    let plan_file = work.join("plan.txt");
    if std::fs::read_to_string(&plan_file).ok().as_deref() != Some(plan.as_str()) {
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        std::fs::write(&plan_file, &plan).map_err(|e| e.to_string())?;
    }
    Ok(work)
}

/// Downloads `job` (an `.m3u8`) to `<stem>.mp4`. `Ok(None)` when cancelled
/// (pieces kept for next time); an error means "let yt-dlp do it".
pub async fn download(job: &VideoJob<'_>, cancel: &CancellationToken, on_progress: &mut impl FnMut(VideoProgress)) -> Result<Option<PathBuf>, String> {
    let ffmpeg = crate::video::find_binary("ffmpeg").ok_or("ffmpeg was not found")?;
    let workers = job.connections.clamp(1, 16);
    let opts = swoop_engine::Options { connections: workers, proxy: job.proxy.map(str::to_owned), ..Default::default() };
    let client = swoop_engine::build_client(&opts).map_err(|e| e.to_string())?;
    let headers = swoop_engine::header_map(job.headers);
    on_progress(VideoProgress { phase: Some("Starting".into()), ..Default::default() });

    let media = match playlist(&client, job.url, &headers).await? {
        Playlist::Media(m) => m,
        Playlist::Master(variants) => {
            let v = pick(&variants, job.choice).ok_or("no matching quality")?;
            match playlist(&client, &v.url, &headers).await? {
                Playlist::Media(m) => m,
                Playlist::Master(_) => return Err("a playlist of playlists of playlists".into()),
            }
        }
    };
    let pieces: Arc<Vec<String>> = Arc::new(media.init.iter().chain(media.segments.iter()).cloned().collect());
    let work = work_dir(job, pieces.len())?;
    match fetch_pieces(&client, &headers, &pieces, &work, workers, cancel, on_progress).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&work);
            return Err(e);
        }
    }

    on_progress(VideoProgress { phase: Some("Processing".into()), ..Default::default() });
    let joined = work.join(if media.init.is_some() { "joined.mp4" } else { "joined.ts" });
    let (dir, count, out) = (work.clone(), pieces.len(), joined.clone());
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut w = std::io::BufWriter::new(std::fs::File::create(&out)?);
        for i in 0..count {
            std::io::copy(&mut std::fs::File::open(piece_path(&dir, i))?, &mut w)?;
        }
        w.flush()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    let target = job.dest_dir.join(format!("{}.mp4", job.stem));
    let run = crate::video::command(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-n", "-i"])
        .arg(&joined)
        // Video and sound only: timed metadata in .ts streams can't go into an .mp4.
        .args(["-map", "0:v?", "-map", "0:a?", "-c", "copy", "-movflags", "+faststart"])
        .arg(&target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&work);
    if !run.status.success() {
        let _ = std::fs::remove_file(&target);
        let why = String::from_utf8_lossy(&run.stderr);
        return Err(format!("ffmpeg couldn't join the pieces: {}", why.lines().last().unwrap_or("")));
    }
    Ok(Some(target))
}

/// Fetches every piece not already in `work`, `workers` at a time, reporting
/// progress twice a second. `Ok(false)` when cancelled.
async fn fetch_pieces(
    client: &Client,
    headers: &HeaderMap,
    pieces: &Arc<Vec<String>>,
    work: &Path,
    workers: usize,
    cancel: &CancellationToken,
    on_progress: &mut impl FnMut(VideoProgress),
) -> Result<bool, String> {
    let (next, bytes, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(AtomicUsize::new(0)));
    for i in 0..pieces.len() {
        if let Ok(m) = std::fs::metadata(piece_path(work, i)) {
            bytes.fetch_add(m.len(), Ordering::Relaxed);
            done.fetch_add(1, Ordering::Relaxed);
        }
    }
    let stop = cancel.child_token();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..workers.min(pieces.len()) {
        let (client, headers, pieces, work) = (client.clone(), headers.clone(), pieces.clone(), work.to_path_buf());
        let (next, bytes, done, stop) = (next.clone(), bytes.clone(), done.clone(), stop.clone());
        tasks.spawn(async move {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= pieces.len() || stop.is_cancelled() {
                    return Ok::<(), String>(());
                }
                let path = piece_path(&work, i);
                if path.is_file() {
                    continue;
                }
                let data = tokio::select! {
                    _ = stop.cancelled() => return Ok(()),
                    r = get(&client, &pieces[i], &headers) => r?.1,
                };
                let tmp = path.with_extension("tmp");
                std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
                std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
                bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                done.fetch_add(1, Ordering::Relaxed);
            }
        });
    }

    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let (mut last_at, mut last_bytes, mut speed) = (Instant::now(), bytes.load(Ordering::Relaxed), 0f64);
    let mut failed: Option<String> = None;
    loop {
        tokio::select! {
            r = tasks.join_next() => match r {
                None => break,
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(e))) => {
                    failed.get_or_insert(e);
                    stop.cancel();
                }
                Some(Err(e)) => {
                    failed.get_or_insert(e.to_string());
                    stop.cancel();
                }
            },
            _ = tick.tick() => {
                let (b, d) = (bytes.load(Ordering::Relaxed), done.load(Ordering::Relaxed));
                let secs = last_at.elapsed().as_secs_f64().max(0.001);
                let now = (b - last_bytes) as f64 / secs;
                speed = if speed == 0.0 { now } else { speed * 0.6 + now * 0.4 };
                (last_at, last_bytes) = (Instant::now(), b);
                // Pieces are about the same length: the ones done tell the total.
                let total = (d > 0).then(|| b / d as u64 * pieces.len() as u64).map(|t| t.max(b));
                let eta = total.filter(|_| speed > 1.0).map(|t| ((t - b) as f64 / speed) as u64);
                on_progress(VideoProgress { downloaded: b, total, speed, eta_secs: eta, phase: None });
            }
        }
    }
    if cancel.is_cancelled() {
        return Ok(false);
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\n360/index.m3u8?t=1\n#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"\nhttps://cdn2.example/720/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1400000,RESOLUTION=842x480\n/hls/480/index.m3u8\n";
    const MEDIA: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\nseg-0.ts\n#EXTINF:10.0,\nseg-1.ts?x=1\n#EXTINF:4.5,\nhttps://other.example/seg-2.ts\n#EXT-X-ENDLIST\n";

    #[test]
    fn reads_the_qualities_a_stream_offers() {
        let Ok(Playlist::Master(v)) = parse(MASTER, "https://cdn.example/hls/abc/master.m3u8?token=x") else { panic!("a master playlist") };
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], Variant { url: "https://cdn.example/hls/abc/360/index.m3u8?t=1".into(), bandwidth: 800_000, height: Some(360) }, "relative to the playlist");
        assert_eq!(v[1].url, "https://cdn2.example/720/index.m3u8");
        assert_eq!(v[2].url, "https://cdn.example/hls/480/index.m3u8");
        assert_eq!(pick(&v, "best").and_then(|v| v.height), Some(720));
        assert_eq!(pick(&v, "h480").and_then(|v| v.height), Some(480));
        assert_eq!(pick(&v, "h500").and_then(|v| v.height), Some(480), "the tallest that isn't taller");
        assert_eq!(pick(&v, "h240").and_then(|v| v.height), Some(360), "all taller: the smallest");
        assert_eq!(pick(&v, "audio"), None);
        let ids: Vec<String> = choices(&v).into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["best", "h720", "h480", "h360"]);
    }

    #[test]
    fn reads_the_pieces_of_a_stream() {
        let Ok(Playlist::Media(m)) = parse(MEDIA, "https://cdn.example/hls/abc/720/index.m3u8") else { panic!("a media playlist") };
        assert_eq!(m.segments, ["https://cdn.example/hls/abc/720/seg-0.ts", "https://cdn.example/hls/abc/720/seg-1.ts?x=1", "https://other.example/seg-2.ts"]);
        assert_eq!(m.init, None);
        assert!((m.duration - 24.5).abs() < 1e-9);
        let fmp4 = MEDIA.replace("#EXT-X-TARGETDURATION:10\n", "#EXT-X-TARGETDURATION:10\n#EXT-X-MAP:URI=\"init.mp4\"\n");
        let Ok(Playlist::Media(m)) = parse(&fmp4, "https://cdn.example/v/index.m3u8") else { panic!("fMP4") };
        assert_eq!(m.init.as_deref(), Some("https://cdn.example/v/init.mp4"));
    }

    #[test]
    fn leaves_unusual_streams_to_ytdlp() {
        let base = "https://cdn.example/index.m3u8";
        let with = |tag: &str| MEDIA.replace("#EXT-X-TARGETDURATION:10\n", &format!("#EXT-X-TARGETDURATION:10\n{tag}\n"));
        assert!(parse(&with("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x01"), base).is_err(), "encrypted");
        assert!(parse(&with("#EXT-X-KEY:METHOD=NONE"), base).is_ok(), "METHOD=NONE isn't encryption");
        assert!(parse(&with("#EXT-X-BYTERANGE:1000@0"), base).is_err(), "byte ranges");
        assert!(parse(&MEDIA.replace("#EXT-X-ENDLIST\n", ""), base).is_err(), "live");
        assert!(parse("<html>not found</html>", base).is_err());
        let split_audio = format!("{}#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",URI=\"audio/en.m3u8\"\n", MASTER);
        assert!(parse(&split_audio, base).is_err(), "sound in its own playlist");
        let muxed_audio = format!("{}#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES\n", MASTER);
        assert!(parse(&muxed_audio, base).is_ok(), "an audio rendition without its own playlist is in the video");
    }

    #[test]
    fn attribute_lists_with_quoted_commas() {
        let a = attributes("BANDWIDTH=1,CODECS=\"avc1.4d401e,mp4a.40.2\",RESOLUTION=640x360");
        assert_eq!(attr(&a, "CODECS"), Some("avc1.4d401e,mp4a.40.2"));
        assert_eq!(attr(&a, "RESOLUTION"), Some("640x360"));
        assert_eq!(attr(&a, "BANDWIDTH"), Some("1"));
    }

    #[test]
    fn only_streams_go_this_way() {
        assert!(is_hls("https://s12.example.com/hls/abc/master.m3u8?t=1"));
        assert!(is_hls("https://s12.example.com/hls/abc/INDEX.M3U8"));
        assert!(!is_hls("https://example.com/watch?v=master.m3u8"), "the page, not a stream");
        assert!(!is_hls("https://example.com/video.mp4"));
    }
}
