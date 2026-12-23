use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::limiter::RateLimiter;
use crate::probe::{ONE_BYTE, Probe, ask, parse_content_range_end, parse_content_range_start, sanitize_file_name, status_error};
use crate::segments::{MAX_WRITE, Segment, SegmentTable};

pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub url: String,
    /// Extra headers forwarded from the browser: Cookie, Referer, User-Agent, ...
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub dest_dir: PathBuf,
    /// Overrides the server-provided name. Pass the name reported in
    /// `Progress::file_name` to resume an earlier download.
    pub file_name: Option<String>,
}

/// Decides folder and file name once the server has said what the file is
/// called, for a request without a `file_name`.
pub type Place = Arc<dyn Fn(&str) -> Option<(PathBuf, String)> + Send + Sync>;

#[derive(Clone)]
pub struct Options {
    pub connections: usize,
    pub max_retries: u32,
    pub connect_timeout: Duration,
    /// How long a server may take to begin its answer.
    pub read_timeout: Duration,
    /// A connection that delivers nothing for this long is replaced.
    pub stall_timeout: Duration,
    /// `http://`, `https://` or `socks5://` proxy. `None` uses the system proxy.
    pub proxy: Option<String>,
    pub min_split: u64,
    /// The most bytes to ask for at once; some servers slow down long answers.
    pub max_request: Option<u64>,
    pub global_limiter: Option<Arc<RateLimiter>>,
    pub limiter: Arc<RateLimiter>,
    pub place: Option<Place>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            connections: 8,
            max_retries: 10,
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(60),
            stall_timeout: Duration::from_secs(10),
            proxy: None,
            min_split: 256 * 1024,
            max_request: None,
            global_limiter: None,
            limiter: Arc::new(RateLimiter::new(0)),
            place: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Probing,
    Downloading,
    Paused,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct Progress {
    pub status: Status,
    pub downloaded: u64,
    pub total: Option<u64>,
    /// Bytes per second, smoothed.
    pub speed: f64,
    pub eta_secs: Option<u64>,
    pub connections: usize,
    pub resumable: bool,
    pub segments: Vec<Segment>,
    pub file_name: Option<String>,
    pub path: Option<PathBuf>,
    pub content_type: Option<String>,
    pub error: Option<String>,
}

impl Progress {
    fn initial() -> Self {
        Self {
            status: Status::Probing,
            downloaded: 0,
            total: None,
            speed: 0.0,
            eta_secs: None,
            connections: 0,
            resumable: false,
            segments: vec![],
            file_name: None,
            path: None,
            content_type: None,
            error: None,
        }
    }
}

#[derive(Debug)]
pub struct Outcome {
    /// `Completed` or `Paused`.
    pub status: Status,
    pub path: Option<PathBuf>,
    pub bytes: u64,
    /// How many times an idle connection took over half of another's range.
    pub splits: usize,
    /// Bytes already on disk when this run started.
    pub resumed_from: u64,
}

pub struct DownloadHandle {
    pub progress: watch::Receiver<Progress>,
    cancel: CancellationToken,
    task: JoinHandle<Result<Outcome>>,
}

impl DownloadHandle {
    /// Stops all connections and keeps the partial file for a later resume.
    pub fn pause(&self) {
        self.cancel.cancel();
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub async fn wait(self) -> Result<Outcome> {
        match self.task.await {
            Ok(r) => r,
            Err(e) => Err(Error::Io(io::Error::other(e))),
        }
    }
}

/// Starts (or resumes, if a matching `.part.meta` exists) a download.
pub fn start(req: Request, opts: Options) -> DownloadHandle {
    start_with_cancel(req, opts, CancellationToken::new())
}

/// Like [`start`], pausing when `cancel` fires.
pub fn start_with_cancel(req: Request, opts: Options, cancel: CancellationToken) -> DownloadHandle {
    let (tx, rx) = watch::channel(Progress::initial());
    let c = cancel.clone();
    let task = tokio::spawn(async move {
        let r = run(&req, &opts, &tx, &c).await;
        if let Err(e) = &r {
            let msg = e.to_string();
            tx.send_modify(|p| {
                p.status = Status::Failed;
                p.speed = 0.0;
                p.error = Some(msg);
            });
        }
        r
    });
    DownloadHandle { progress: rx, cancel, task }
}

#[derive(Serialize, Deserialize)]
struct Meta {
    url: String,
    probe: Probe,
    segments: Vec<Segment>,
}

/// Two ways to the server: the usual one and IPv4 only, for networks whose
/// IPv6 drops connections (browsers hide that by trying both).
struct Net {
    any: Client,
    v4: Option<Client>,
}

impl Net {
    fn new(opts: &Options) -> Result<Self> {
        Ok(Self { any: shared_client(opts, false)?, v4: opts.proxy.is_none().then(|| shared_client(opts, true).ok()).flatten() })
    }

    fn client(&self, v4: bool) -> &Client {
        self.v4.as_ref().filter(|_| v4).unwrap_or(&self.any)
    }
}

struct Ctx {
    net: Net,
    /// The first request only got through over IPv4.
    v4: bool,
    url: String,
    headers: HeaderMap,
    resumable: bool,
    validator: Option<String>,
    table: Mutex<SegmentTable>,
    file: File,
    opts: Options,
    cancel: CancellationToken,
    /// Rung when ranges change hands or a connection is done with one.
    changed: Notify,
}

impl Ctx {
    /// Whether it's Swoop that holds the connections back.
    fn limited(&self) -> bool {
        self.opts.limiter.rate() > 0 || self.opts.global_limiter.as_ref().is_some_and(|g| g.rate() > 0)
    }
}

/// A client for these options. It's shared between downloads for a couple of
/// minutes, so that the next request to the same server finds its connections
/// open. (Not for good: a client keeps the Windows proxy it started with.)
pub fn client_for(opts: &Options) -> Result<Client> {
    shared_client(opts, false)
}

/// The same, never using IPv6: for networks where that drops connections.
pub fn ipv4_client_for(opts: &Options) -> Result<Client> {
    shared_client(opts, true)
}

fn shared_client(opts: &Options, v4: bool) -> Result<Client> {
    type Key = (Option<String>, Duration, Duration, bool);
    static CLIENTS: Mutex<Vec<(Key, Client, Instant)>> = Mutex::new(Vec::new());
    const KEEP: Duration = Duration::from_secs(120);
    let key = (opts.proxy.clone(), opts.connect_timeout, opts.read_timeout, v4);
    let mut clients = CLIENTS.lock().unwrap();
    clients.retain(|(_, _, at)| at.elapsed() < KEEP);
    if let Some((_, c, _)) = clients.iter().find(|(k, _, _)| *k == key) {
        return Ok(c.clone());
    }
    // HTTP/1.1 only: HTTP/2 would multiplex every range onto one TCP
    // connection, which defeats the point of parallel connections.
    let mut b = Client::builder()
        .http1_only()
        .tcp_nodelay(true)
        .connect_timeout(opts.connect_timeout)
        .read_timeout(opts.read_timeout)
        .pool_max_idle_per_host(32);
    if let Some(p) = &opts.proxy {
        b = b.proxy(reqwest::Proxy::all(p)?);
    }
    if v4 {
        b = b.local_address(std::net::IpAddr::from(std::net::Ipv4Addr::UNSPECIFIED));
    }
    let client = b.build()?;
    clients.push((key, client.clone(), Instant::now()));
    Ok(client)
}

pub fn header_map(pairs: &[(String, String)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.trim().as_bytes()), HeaderValue::from_str(v.trim())) {
            h.insert(k, v);
        }
    }
    h.entry(header::USER_AGENT).or_insert(HeaderValue::from_static(DEFAULT_USER_AGENT));
    // Byte offsets must refer to the stored file, not a decompressed view of it.
    h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    h
}

async fn run(req: &Request, opts: &Options, tx: &watch::Sender<Progress>, cancel: &CancellationToken) -> Result<Outcome> {
    reqwest::Url::parse(&req.url).map_err(|e| Error::InvalidUrl(e.to_string()))?;
    let headers = header_map(&req.headers);
    // Its answers didn't fit together: the file was replaced meanwhile, or the
    // server doesn't do ranges the way it says. Start over, trusting it less.
    for approach in [Approach::Eager, Approach::Careful] {
        match attempt(&headers, req, opts, tx, cancel, approach).await {
            Err(Error::RemoteChanged) => {}
            r => return r,
        }
    }
    attempt(&headers, req, opts, tx, cancel, Approach::Plain).await
}

#[derive(Clone, Copy, PartialEq)]
enum Approach {
    /// Data comes with the first answer already.
    Eager,
    /// One byte first, to see for certain whether the server does ranges.
    Careful,
    /// The whole file over one connection.
    Plain,
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s: OsString = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// `name.ext` → `name (1).ext`, `name (2).ext`, ... until neither the file
/// nor its `.part` exists.
pub fn unique_path(target: &Path) -> PathBuf {
    if !target.exists() && !with_suffix(target, ".part").exists() {
        return target.to_path_buf();
    }
    let stem = target.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = target.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let dir = target.parent().unwrap_or(Path::new("."));
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists() && !with_suffix(p, ".part").exists())
        .unwrap()
}

fn read_meta(path: &Path) -> Option<Meta> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_meta(path: &Path, meta: &Meta) -> io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    std::fs::write(&tmp, serde_json::to_vec(meta)?)?;
    std::fs::rename(tmp, path)
}

fn same_remote(a: &Probe, b: &Probe) -> bool {
    a.size.is_some() && a.size == b.size && a.etag == b.etag && (a.etag.is_some() || a.last_modified == b.last_modified)
}

/// Does `first`, and `second` beside it when that takes long: on a bad line one
/// connection can get stuck while the next one goes straight through. The first
/// success counts, and a failure only when the other one has failed, too.
pub async fn with_second_try<T, E, S>(first: impl Future<Output = std::result::Result<T, E>>, second: impl FnOnce() -> S) -> std::result::Result<T, E>
where
    S: Future<Output = std::result::Result<T, E>>,
{
    const LONG: Duration = Duration::from_millis(2500);
    let mut first = std::pin::pin!(first);
    if let Ok(r) = tokio::time::timeout(LONG, &mut first).await {
        return r;
    }
    let mut second = std::pin::pin!(second());
    tokio::select! {
        r = &mut first => if r.is_ok() { r } else { second.await },
        r = &mut second => if r.is_ok() { r } else { first.await },
    }
}

/// The first request, again a few times if the connection fails. Returns the
/// answer too, and whether it took IPv4 to get it.
async fn first_answer(net: &Net, url: &str, headers: &HeaderMap, range: Option<&str>) -> Result<(Probe, Response, bool)> {
    const PAUSES: [u64; 4] = [100, 500, 1500, 3000];
    let started = Instant::now();
    let (mut v4, mut tries) = (false, PAUSES.iter());
    let over = async |v4: bool| ask(net.client(v4), url, headers, range).await.map(|(probe, resp)| (probe, resp, v4));
    loop {
        match with_second_try(over(v4), || over(!v4)).await {
            Ok(answer) => return Ok(answer),
            Err(e) => match tries.next() {
                Some(ms) if e.is_retryable() && started.elapsed() < Duration::from_secs(25) => {
                    v4 = !v4 && e.is_connection();
                    tokio::time::sleep(Duration::from_millis(*ms)).await;
                }
                _ => return Err(e),
            },
        }
    }
}

async fn attempt(
    headers: &HeaderMap,
    req: &Request,
    opts: &Options,
    tx: &watch::Sender<Progress>,
    cancel: &CancellationToken,
    approach: Approach,
) -> Result<Outcome> {
    tx.send_modify(|p| {
        p.status = Status::Probing;
        p.error = None;
    });
    let net = Net::new(opts)?;
    // Starting afresh, the first request asks for everything: its answer says
    // what a probe would, and the first range's data follows at once. Resuming,
    // one byte is enough to see that the file is still the same.
    let named = req.file_name.as_deref().map(sanitize_file_name);
    let resuming = named.as_ref().is_some_and(|n| with_suffix(&req.dest_dir.join(n), ".part.meta").exists());
    let range = match opts.max_request {
        _ if approach == Approach::Plain => None,
        _ if approach == Approach::Careful || resuming => Some(ONE_BYTE.to_string()),
        Some(n) => Some(format!("bytes=0-{}", n.max(2) - 1)),
        None => Some("bytes=0-".to_string()),
    };
    let (probed, answer, v4) = tokio::select! {
        _ = cancel.cancelled() => {
            return Ok(Outcome { status: Status::Paused, path: None, bytes: 0, splits: 0, resumed_from: 0 });
        }
        r = first_answer(&net, &req.url, headers, range.as_deref()) => r?,
    };

    let (dest_dir, name) = match named {
        Some(n) => (req.dest_dir.clone(), n),
        None => match opts.place.as_ref().and_then(|place| place(&probed.file_name)) {
            Some((dir, n)) => (dir, sanitize_file_name(&n)),
            None => (req.dest_dir.clone(), probed.file_name.clone()),
        },
    };
    std::fs::create_dir_all(&dest_dir)?;
    let mut target = dest_dir.join(&name);

    let saved = read_meta(&with_suffix(&target, ".part.meta"))
        .filter(|m| probed.resumable && with_suffix(&target, ".part").exists() && same_remote(&m.probe, &probed));
    if saved.is_none() {
        // A leftover .part we can't trust is ours to replace only if we wrote it.
        if read_meta(&with_suffix(&target, ".part.meta")).is_some() {
            let _ = std::fs::remove_file(with_suffix(&target, ".part"));
            let _ = std::fs::remove_file(with_suffix(&target, ".part.meta"));
        }
        target = unique_path(&target);
    }
    let part_path = with_suffix(&target, ".part");
    let meta_path = with_suffix(&target, ".part.meta");

    let file = OpenOptions::new().read(true).write(true).create(true).truncate(saved.is_none()).open(&part_path)?;
    let mut first = (saved.is_none() && has_beginning(&answer)).then_some(answer);
    let table = match &saved {
        Some(m) => SegmentTable::from_saved(&m.segments, opts.min_split),
        None => {
            if let Some(size) = probed.size {
                file.set_len(size)?;
            }
            let parts = if probed.resumable { opts.connections.max(1) } else { 1 };
            SegmentTable::new(probed.size, parts, opts.min_split)
        }
    };
    let resumed_from = table.downloaded();
    let file_name = target.file_name().map(|n| n.to_string_lossy().into_owned());

    let ctx = Arc::new(Ctx {
        net,
        v4,
        url: probed.final_url.clone(),
        headers: headers.clone(),
        resumable: probed.resumable,
        validator: probed.validator().map(str::to_owned),
        table: Mutex::new(table),
        file,
        opts: opts.clone(),
        cancel: cancel.child_token(),
        changed: Notify::new(),
    });
    let save = |ctx: &Ctx| -> io::Result<()> {
        if !ctx.resumable {
            return Ok(());
        }
        let segments = ctx.table.lock().unwrap().snapshot();
        write_meta(&meta_path, &Meta { url: req.url.clone(), probe: probed.clone(), segments })
    };
    save(&ctx)?;

    tx.send_modify(|p| {
        p.status = Status::Downloading;
        p.total = probed.size;
        p.resumable = probed.resumable;
        p.file_name = file_name.clone();
        p.path = Some(target.clone());
        p.content_type = probed.content_type.clone();
        p.downloaded = resumed_from;
    });

    let mut workers = JoinSet::new();
    for _ in 0..(if probed.resumable { opts.connections.max(1) } else { 1 }) {
        let Some(idx) = ctx.table.lock().unwrap().claim(ctx.limited()) else { break };
        // The first range claimed is the file's beginning.
        workers.spawn(worker(ctx.clone(), idx, first.take()));
    }

    let mut failure: Option<Error> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let begun = Instant::now();
    let (mut last_t, mut last_d, mut speed, mut ticks) = (begun, resumed_from, 0.0f64, 0u64);
    loop {
        tokio::select! {
            joined = workers.join_next() => match joined {
                None => break,
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(e))) => {
                    if failure.is_none() {
                        failure = Some(e);
                    }
                    ctx.cancel.cancel();
                }
                Some(Err(e)) => {
                    failure.get_or_insert(Error::Io(io::Error::other(e)));
                    ctx.cancel.cancel();
                }
            },
            _ = tick.tick() => {
                let (downloaded, segments, busy) = {
                    let t = ctx.table.lock().unwrap();
                    (t.downloaded(), t.snapshot(), t.busy_count())
                };
                let now = Instant::now();
                let dt = now.duration_since(last_t).as_secs_f64().max(1e-3);
                let inst = downloaded.saturating_sub(last_d) as f64 / dt;
                speed = if ticks < 4 { downloaded.saturating_sub(resumed_from) as f64 / begun.elapsed().as_secs_f64().max(0.1) } else { 0.85 * speed + 0.15 * inst };
                (last_t, last_d) = (now, downloaded);
                let eta = probed.size.filter(|_| speed > 1.0).map(|t| (t.saturating_sub(downloaded) as f64 / speed) as u64);
                tx.send_modify(|p| {
                    p.downloaded = downloaded;
                    p.speed = speed;
                    p.eta_secs = eta;
                    p.connections = busy;
                    p.segments = segments;
                });
                ticks += 1;
                if ticks % 4 == 0 {
                    save(&ctx)?;
                }
            }
        }
    }

    let (downloaded, segments, complete, splits) = {
        let t = ctx.table.lock().unwrap();
        (t.downloaded(), t.snapshot(), t.is_complete(), t.splits())
    };
    let done = |status: Status| {
        tx.send_modify(|p| {
            p.status = status;
            p.downloaded = downloaded;
            p.segments = segments.clone();
            p.speed = 0.0;
            p.eta_secs = None;
            p.connections = 0;
        })
    };

    if let Some(e) = failure {
        if matches!(e, Error::RemoteChanged) {
            drop(ctx);
            let _ = std::fs::remove_file(&part_path);
            let _ = std::fs::remove_file(&meta_path);
        } else {
            save(&ctx)?;
        }
        return Err(e);
    }
    if !complete {
        save(&ctx)?;
        if cancel.is_cancelled() {
            done(Status::Paused);
            return Ok(Outcome { status: Status::Paused, path: Some(target), bytes: downloaded, splits, resumed_from });
        }
        return Err(Error::Incomplete);
    }

    if probed.size.is_none() {
        ctx.file.set_len(downloaded)?;
    }
    // Make sure it's on the disk, not just in memory, before calling it done;
    // but a slow disk may finish that on its own time.
    if let Some(ctx) = Arc::into_inner(ctx) {
        let flushed = tokio::task::spawn_blocking(move || ctx.file.sync_all());
        if let Ok(r) = tokio::time::timeout(Duration::from_millis(1500), flushed).await {
            r.map_err(io::Error::other)??;
        }
    }
    let final_path = if target.exists() { unique_path(&target) } else { target };
    std::fs::rename(&part_path, &final_path)?;
    let _ = std::fs::remove_file(&meta_path);
    tx.send_modify(|p| {
        p.path = Some(final_path.clone());
        p.file_name = final_path.file_name().map(|n| n.to_string_lossy().into_owned());
    });
    done(Status::Completed);
    Ok(Outcome { status: Status::Completed, path: Some(final_path), bytes: downloaded, splits, resumed_from })
}

/// Whether an answer carries the file from its beginning (not just one byte).
fn has_beginning(answer: &Response) -> bool {
    if answer.status() != StatusCode::PARTIAL_CONTENT {
        return answer.status() == StatusCode::OK;
    }
    let range = answer.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok());
    range.and_then(parse_content_range_start) == Some(0) && range.and_then(parse_content_range_end) > Some(1)
}

/// One connection: works on ranges until there are none left. `first` is an
/// answer already on its way for its first range.
async fn worker(ctx: Arc<Ctx>, mut idx: usize, mut first: Option<Response>) -> Result<()> {
    let mut failures = 0u32;
    let mut served = first.is_some();
    loop {
        if ctx.cancel.is_cancelled() {
            ctx.table.lock().unwrap().release(idx);
            return Ok(());
        }
        let before = ctx.table.lock().unwrap().get(idx).pos;
        let result = fetch(&ctx, idx, first.take(), ctx.v4 || failures >= 2).await;
        let got = ctx.table.lock().unwrap().get(idx).pos.saturating_sub(before);
        served |= got > 0;
        match result {
            Ok(()) => failures = 0,
            Err(e) => {
                if got > 0 {
                    failures = 0;
                }
                {
                    let mut t = ctx.table.lock().unwrap();
                    // Others get data but this one never did: the server allows
                    // only so many connections. Those it does allow take over
                    // the range.
                    let refused = !matches!(e, Error::RemoteChanged) && (!e.is_connection() || failures >= 2);
                    if !served && refused && t.others_busy(idx) {
                        t.release(idx);
                        return Ok(());
                    }
                    if !e.is_retryable() || failures >= ctx.opts.max_retries {
                        t.release(idx);
                        return Err(e);
                    }
                }
                failures += 1;
                // A connection cut off mid-way is simply replaced; one that gets
                // nowhere is given more time each round.
                let wait = match failures {
                    1 if got >= MAX_WRITE as u64 => 0,
                    1 => 150,
                    n => 500 * 2u64.pow((n - 1).min(5)),
                };
                tokio::select! {
                    _ = ctx.cancel.cancelled() => {}
                    _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
                }
                continue;
            }
        }
        ctx.table.lock().unwrap().release(idx);
        ctx.changed.notify_waiters();
        idx = loop {
            // Listen before looking, so that nothing in between is missed.
            let changed = ctx.changed.notified();
            {
                let mut t = ctx.table.lock().unwrap();
                if ctx.cancel.is_cancelled() || t.is_complete() {
                    return Ok(());
                }
                if let Some(i) = t.claim(ctx.limited()) {
                    break i;
                }
            }
            // Nothing to do right now, but a connection may yet turn out slow.
            tokio::select! {
                _ = ctx.cancel.cancelled() => {}
                _ = changed => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        };
        // A connection gone quiet should notice that its range was taken.
        ctx.changed.notify_waiters();
    }
}

/// Downloads (the next part of) one range.
async fn fetch(ctx: &Ctx, idx: usize, first: Option<Response>, v4: bool) -> Result<()> {
    let mut seg = ctx.table.lock().unwrap().get(idx);
    if seg.done() {
        return Ok(());
    }
    let begun = first.is_some();
    let resp = match first {
        Some(resp) => resp,
        None => {
            let mut rb = ctx.net.client(v4).get(&ctx.url).headers(ctx.headers.clone());
            if ctx.resumable {
                let end = seg.end.min(ctx.opts.max_request.map_or(u64::MAX, |n| seg.pos.saturating_add(n.max(1))));
                let range = if end == u64::MAX { format!("bytes={}-", seg.pos) } else { format!("bytes={}-{}", seg.pos, end - 1) };
                rb = rb.header(header::RANGE, range);
                if let Some(v) = &ctx.validator {
                    rb = rb.header(header::IF_RANGE, v);
                }
            } else if seg.pos > 0 {
                // No ranges: a broken connection means starting over.
                let mut t = ctx.table.lock().unwrap();
                t.rewind(idx);
                seg = t.get(idx);
            }
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(()),
                r = until_taken(ctx, idx, rb.send()) => match r {
                    Some(r) => r?,
                    None => return Ok(()),
                },
            }
        }
    };
    let status = resp.status();
    // Where this answer ends, if it says so.
    let mut until = None;
    if ctx.resumable {
        if status == StatusCode::OK && !begun {
            // Range ignored: If-Range didn't match, so the file changed upstream.
            return Err(Error::RemoteChanged);
        }
        if status == StatusCode::PARTIAL_CONTENT {
            let range = resp.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok());
            if range.and_then(parse_content_range_start) != Some(seg.pos) {
                return Err(Error::BadRange);
            }
            until = range.and_then(parse_content_range_end);
        }
    }
    if !status.is_success() {
        return Err(status_error(status.as_u16()));
    }

    // Without ranges a new connection starts from zero: only when it's hopeless.
    let patience = if ctx.resumable { ctx.opts.stall_timeout } else { ctx.opts.read_timeout };
    let mut stream = std::pin::pin!(resp.bytes_stream());
    let mut pos = seg.pos;
    loop {
        let next = tokio::select! {
            _ = ctx.cancel.cancelled() => return Ok(()),
            n = until_taken(ctx, idx, tokio::time::timeout(patience, stream.next())) => match n {
                Some(n) => n.map_err(|_| Error::Stalled)?,
                None => return Ok(()),
            },
        };
        let Some(chunk) = next else { break };
        let chunk = chunk?;
        for piece in chunk.chunks(MAX_WRITE) {
            let len = piece.len() as u64;
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(()),
                _ = async {
                    if let Some(g) = &ctx.opts.global_limiter {
                        g.acquire(len).await;
                    }
                    ctx.opts.limiter.acquire(len).await;
                } => {}
            }
            // Claimed and written under one lock: another connection can take
            // over the rest of the range at any moment.
            let n = {
                let mut t = ctx.table.lock().unwrap();
                let n = t.allowed(idx, piece.len());
                if n > 0 {
                    write_at(&ctx.file, &piece[..n], pos)?;
                    t.commit(idx, n as u64);
                }
                n
            };
            pos += n as u64;
            if n < piece.len() {
                // The rest of this range now belongs to another connection.
                return Ok(());
            }
        }
    }
    let mut t = ctx.table.lock().unwrap();
    let seg = t.get(idx);
    if seg.end == u64::MAX {
        t.close_at_eof(idx);
        return Ok(());
    }
    if seg.done() || until.is_some_and(|u| pos >= u) { Ok(()) } else { Err(Error::Incomplete) }
}

/// Waits for `f`, unless another connection takes over range `idx` meanwhile
/// (`None`).
async fn until_taken<T>(ctx: &Ctx, idx: usize, f: impl Future<Output = T>) -> Option<T> {
    let mut f = std::pin::pin!(f);
    loop {
        let changed = ctx.changed.notified();
        if ctx.table.lock().unwrap().get(idx).done() {
            return None;
        }
        tokio::select! {
            r = &mut f => return Some(r),
            _ = changed => {}
        }
    }
}

#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
}
