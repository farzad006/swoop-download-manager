//! Local HTTP server for engine tests. Serves deterministic bytes with knobs for
//! range support, throttling, dropped connections and changing ETags.
//!
//! `GET /file/{size}?ranges=0|1&rate=<bytes/s per connection>&drop=<bytes>&name=<file name>`
//! `&slow_from=<offset>` throttles only requests starting at or after the offset;
//! `&status=<code>` answers with that status and no body;
//! `&whole=200` answers a range covering the whole file with a plain 200, as Apache does;
//! `&lies=1` claims to do ranges but always sends the whole file;
//! `&max=<n>` allows n connections at a time and answers 503 to the rest;
//! `&stall=<bytes>` stops sending after so many bytes, once, but keeps the connection open;
//! `&late=<ms>` lets the server's very first request wait that long for its answer.
//!
//! `GET /dir/{path}` serves the folder given to `serve_dir`; with `?cookie=<name=value>`
//! only to requests that carry that cookie, with `?ms=<n>` after a pause, with `?late=<ms>` as above.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use bytes::Bytes;

/// Byte at offset `i` of the file served while the server is at `version`.
pub fn pattern_byte(i: u64, version: u64) -> u8 {
    let x = i.wrapping_add(version.wrapping_mul(0x9E37_79B9)).wrapping_mul(0x2545_F491_4F6C_DD1D);
    (x >> 56) as u8
}

pub fn pattern(len: u64, version: u64) -> Vec<u8> {
    (0..len).map(|i| pattern_byte(i, version)).collect()
}

#[derive(Clone, Default)]
pub struct Stats {
    pub bytes_served: Arc<AtomicU64>,
    pub requests: Arc<AtomicU64>,
    pub version: Arc<AtomicU64>,
    open: Arc<AtomicU64>,
    stalled: Arc<AtomicU64>,
    dir: Arc<Mutex<PathBuf>>,
}

/// Counts a connection for as long as its answer is being sent.
struct Open(Arc<AtomicU64>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct TestServer {
    pub addr: SocketAddr,
    pub stats: Stats,
}

impl TestServer {
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
    /// Changes the served content and its ETag, as if the file was replaced upstream.
    pub fn set_version(&self, v: u64) {
        self.stats.version.store(v, Ordering::SeqCst);
    }
    pub fn version(&self) -> u64 {
        self.stats.version.load(Ordering::SeqCst)
    }
    pub fn bytes_served(&self) -> u64 {
        self.stats.bytes_served.load(Ordering::SeqCst)
    }
    pub fn requests(&self) -> u64 {
        self.stats.requests.load(Ordering::SeqCst)
    }
    pub fn serve_dir(&self, dir: impl Into<PathBuf>) {
        *self.stats.dir.lock().unwrap() = dir.into();
    }
}

pub async fn spawn() -> TestServer {
    spawn_on("127.0.0.1:0").await
}

pub async fn spawn_on(bind: &str) -> TestServer {
    let stats = Stats::default();
    let app = Router::new()
        .route("/file/{size}", get(serve))
        .route("/dir/{*path}", get(from_dir))
        .route("/page", get(page))
        .route("/video-page", get(video_page))
        .with_state(stats.clone());
    let listener = tokio::net::TcpListener::bind(bind).await.expect("bind test server");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    TestServer { addr, stats }
}

fn parse_range(h: &str, size: u64) -> Option<(u64, u64)> {
    let spec = h.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let start: u64 = a.trim().parse().ok()?;
    let end = if b.trim().is_empty() { size - 1 } else { b.trim().parse::<u64>().ok()?.min(size - 1) };
    (start <= end && start < size).then_some((start, end))
}

/// Counts a request; the first one may have to wait (`late`).
async fn late(stats: &Stats, q: &HashMap<String, String>) {
    let ms = q.get("late").and_then(|v| v.parse().ok()).unwrap_or(0);
    if stats.requests.fetch_add(1, Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

async fn from_dir(State(stats): State<Stats>, Path(path): Path<String>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap) -> Response {
    late(&stats, &q).await;
    let reply = |status: StatusCode, body: Vec<u8>| {
        stats.bytes_served.fetch_add(body.len() as u64, Ordering::SeqCst);
        let mut resp = Response::new(Body::from(body));
        *resp.status_mut() = status;
        resp
    };
    let header = |h: header::HeaderName| headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if q.get("cookie").is_some_and(|c| !header(header::COOKIE).split("; ").any(|have| have == c)) {
        return reply(StatusCode::FORBIDDEN, vec![]);
    }
    if let Some(ms) = q.get("ms").and_then(|v| v.parse().ok()) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    let file = stats.dir.lock().unwrap().join(path);
    let Ok(data) = std::fs::read(file) else { return reply(StatusCode::NOT_FOUND, vec![]) };
    let size = data.len() as u64;
    let mut resp = match parse_range(header(header::RANGE), size) {
        Some((from, to)) => {
            let mut resp = reply(StatusCode::PARTIAL_CONTENT, data[from as usize..=to as usize].to_vec());
            resp.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {from}-{to}/{size}")).unwrap());
            resp
        }
        None => reply(StatusCode::OK, data),
    };
    resp.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp
}

async fn serve(
    State(stats): State<Stats>,
    Path(size): Path<u64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let version = stats.version.load(Ordering::SeqCst);
    let etag = format!("\"v{version}\"");
    let ranges = q.get("ranges").map(|v| v != "0").unwrap_or(true);
    let number = |name: &str| q.get(name).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let (rate, slow_from) = (number("rate"), number("slow_from"));
    let empty = |code: u16| {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::from_u16(code).unwrap();
        resp
    };
    if number("status") > 0 {
        return empty(number("status") as u16);
    }
    if size == 0 && headers.contains_key(header::RANGE) {
        return empty(416);
    }
    let open = Open(stats.open.clone());
    let now_open = stats.open.fetch_add(1, Ordering::SeqCst) + 1;
    if number("max") > 0 && now_open > number("max") {
        return empty(503);
    }
    late(&stats, &q).await;

    let if_range_ok = headers
        .get(header::IF_RANGE)
        .map(|v| v.to_str().unwrap_or("") == etag)
        .unwrap_or(true);
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|_| ranges && if_range_ok && number("lies") == 0)
        .and_then(|h| parse_range(h, size))
        .filter(|&(s, e)| number("whole") != 200 || s > 0 || e < size - 1);

    let (status, start, end) = match range {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
        None => (StatusCode::OK, 0, size.saturating_sub(1)),
    };
    let len = if size == 0 { 0 } else { end - start + 1 };

    let rate = if start >= slow_from { rate } else { 0 };
    let stall_after = Some(number("stall")).filter(|n| *n > 0 && stats.stalled.fetch_add(1, Ordering::SeqCst) == 0);
    let stream = async_stream(stats.clone(), open, start, len, version, rate, number("drop"), stall_after);
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    let ct = q.get("type").map(String::as_str).unwrap_or("application/octet-stream");
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(ct).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    if ranges {
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if status == StatusCode::PARTIAL_CONTENT {
        let cr = format!("bytes {start}-{end}/{size}");
        h.insert(header::CONTENT_RANGE, HeaderValue::from_str(&cr).unwrap());
    }
    if let Some(name) = q.get("name") {
        let cd = format!("attachment; filename=\"{name}\"");
        h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&cd).unwrap());
    }
    resp
}

/// A video page whose title has characters outside the Windows code page, the
/// kind of title that made finished videos look failed before 1.0.2.
async fn video_page() -> axum::response::Html<&'static str> {
    axum::response::Html(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Friend\u{2019}s clip \u{2013} test</title></head><body>\
         <h1>Video page</h1>\
         <video id=\"v\" width=\"640\" height=\"360\" muted preload=\"auto\" src=\"/file/3000000?name=clip.mp4&type=video/mp4\"></video>\
         </body></html>",
    )
}

/// A page with download links and a video, for browser-extension tests.
async fn page() -> axum::response::Html<&'static str> {
    axum::response::Html(
        r#"<!doctype html><html><head><title>Swoop test page</title></head><body>
<h1>Swoop test page</h1>
<p><a id="zip" href="/file/3000000?name=from-browser.zip">Download from-browser.zip</a></p>
<p><a id="html" href="/file/2000?name=notes.html&type=text/html">A link the browser keeps</a></p>
<video id="v" width="640" height="360" muted preload="auto" src="/file/4000000?name=clip.mp4&type=video/mp4"></video>
</body></html>"#,
    )
}

#[allow(clippy::too_many_arguments)]
fn async_stream(
    stats: Stats,
    open: Open,
    start: u64,
    len: u64,
    version: u64,
    rate: u64,
    drop_after: u64,
    stall_after: Option<u64>,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    const CHUNK: u64 = 16 * 1024;
    let open = Arc::new(open);
    futures_util::stream::unfold(0u64, move |sent| {
        let stats = stats.clone();
        let _open = open.clone();
        async move {
            if sent >= len {
                return None;
            }
            if drop_after > 0 && sent >= drop_after {
                return Some((Err(std::io::Error::other("simulated drop")), len));
            }
            if stall_after.is_some_and(|n| sent >= n) {
                std::future::pending::<()>().await;
            }
            let n = CHUNK.min(len - sent);
            if rate > 0 {
                tokio::time::sleep(Duration::from_secs_f64(n as f64 / rate as f64)).await;
            }
            let off = start + sent;
            let buf: Vec<u8> = (off..off + n).map(|i| pattern_byte(i, version)).collect();
            stats.bytes_served.fetch_add(n, Ordering::SeqCst);
            Some((Ok(Bytes::from(buf)), sent + n))
        }
    })
}
