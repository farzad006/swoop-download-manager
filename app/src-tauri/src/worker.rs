//! yt-dlp kept loaded in a helper process (`ytdlp_worker.py`), so a video
//! lookup starts at once instead of after the one to three seconds yt-dlp
//! needs to start. With a yt-dlp from pip the helper runs in its Python; a
//! standalone yt-dlp.exe loads it as a plugin. Whenever the helper isn't there
//! (can't start, just crashed, yt-dlp being updated) the caller runs yt-dlp
//! itself, as Swoop always used to.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const SCRIPT: &str = include_str!("ytdlp_worker.py");
/// How long the helper may take to load yt-dlp.
const START_LIMIT: Duration = Duration::from_secs(25);
/// After failing to start, how long until it's tried again.
const REST: Duration = Duration::from_secs(120);
/// A helper nobody asked anything for this long is stopped (it holds ~70 MB).
const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Lookups given up on but still running in the helper before it's replaced.
const MAX_STUCK: usize = 4;

/// Swoop's data folder, where the script is written for Python to run.
static HOME: OnceLock<PathBuf> = OnceLock::new();
static HELPER: tokio::sync::Mutex<State> = tokio::sync::Mutex::const_new(State { helper: None, failed_at: None });
/// Above zero while yt-dlp is replaced (an update may end in a repair): a
/// running helper would hold its files.
static UPDATING: AtomicUsize = AtomicUsize::new(0);
static LAST_LOOKUP: Mutex<Option<Instant>> = Mutex::new(None);

struct State {
    helper: Option<Helper>,
    failed_at: Option<Instant>,
}

#[derive(Clone)]
struct Helper {
    /// Closing this (dropping every clone) ends the process.
    requests: mpsc::UnboundedSender<String>,
    waiting: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    stuck: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
    /// Fired to end the process whatever it's doing, and once it has ended.
    stop: CancellationToken,
    gone: CancellationToken,
}

/// Where the script goes; call once at start.
pub fn set_home(data_dir: &Path) {
    let _ = HOME.set(data_dir.join("helper"));
}

/// Loads the helper now, so the first video doesn't wait for it.
pub async fn warm_up() {
    let _ = helper().await;
}

/// Looks `url` up with yt-dlp's `args`. `Some(Ok)` is the helper's answer
/// (`info` and `picks`), `Some(Err)` what yt-dlp printed when it failed;
/// `None` means there's no helper and the caller has to run yt-dlp itself.
pub async fn look_up(url: &str, args: &[String], js: bool, picks: &Value, limit: Duration) -> Option<Result<Value, String>> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    *LAST_LOOKUP.lock().unwrap() = Some(Instant::now());
    let h = helper().await?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    h.waiting.lock().unwrap().insert(id, tx);
    *h.last_used.lock().unwrap() = Instant::now();
    let line = format!("{}\n", json!({ "id": id, "url": url, "args": args, "js": js, "picks": picks }));
    if h.requests.send(line).is_err() {
        return None;
    }
    let answer = tokio::select! {
        biased;
        a = tokio::time::timeout(limit, rx) => a,
        // It ended just as this was sent: nobody will answer.
        _ = h.gone.cancelled() => return None,
    };
    match answer {
        Ok(Ok(mut v)) if v["ok"] == true => Some(Ok(v.take())),
        Ok(Ok(v)) => Some(Err(v["stderr"].as_str().unwrap_or("yt-dlp failed").to_string())),
        Ok(Err(_)) => None, // the helper went away
        Err(_) => {
            // Python can't stop a lookup half-way; with too many of those the
            // helper is replaced by a fresh one.
            h.waiting.lock().unwrap().remove(&id);
            if h.stuck.fetch_add(1, Ordering::Relaxed) + 1 >= MAX_STUCK {
                HELPER.lock().await.helper = None;
            }
            Some(Err(format!("ERROR: {}", crate::video::TOO_SLOW)))
        }
    }
}

/// Tells the helper that its visitor of YouTube doesn't get the videos.
const NOT_ANY_MORE: &str = "{\"refused\": true}\n";

/// YouTube refused the addresses it gave: the next lookups are made as another
/// visitor (see `visitor` in the script).
pub async fn change_visitor() {
    if let Some(h) = &HELPER.lock().await.helper {
        let _ = h.requests.send(NOT_ANY_MORE.into());
    }
}

/// How long ago somebody last looked a video up (`None`: not since the start).
pub fn quiet_for() -> Option<Duration> {
    LAST_LOOKUP.lock().unwrap().map(|at| at.elapsed())
}

/// Ends the helper and keeps it from starting for as long as the returned
/// value lives: Windows can't replace files that are in use.
pub async fn stop_for_update() -> Paused {
    UPDATING.fetch_add(1, Ordering::SeqCst);
    let paused = Paused;
    let mut state = HELPER.lock().await;
    if let Some(h) = state.helper.take() {
        h.stop.cancel();
        h.gone.cancelled().await;
    }
    // Whatever kept it from starting may be put right now.
    state.failed_at = None;
    paused
}

pub struct Paused;

impl Drop for Paused {
    fn drop(&mut self) {
        UPDATING.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn helper() -> Option<Helper> {
    if UPDATING.load(Ordering::SeqCst) > 0 {
        return None;
    }
    // Several lookups at once wait here for the one helper to load.
    let mut state = HELPER.lock().await;
    if let Some(h) = state.helper.as_ref().filter(|h| !h.requests.is_closed()) {
        return Some(h.clone());
    }
    state.helper = None;
    if UPDATING.load(Ordering::SeqCst) > 0 || state.failed_at.is_some_and(|at| at.elapsed() < REST) {
        return None;
    }
    match start().await {
        Ok(h) => {
            state.failed_at = None;
            state.helper = Some(h.clone());
            drop(state);
            tokio::spawn(stop_when_idle(h.clone()));
            Some(h)
        }
        Err(e) => {
            log::warn!("yt-dlp helper not started ({e}); running yt-dlp for each video");
            state.failed_at = Some(Instant::now());
            None
        }
    }
}

async fn stop_when_idle(h: Helper) {
    let last_used = h.last_used.clone();
    let requests = h.requests.downgrade();
    drop(h);
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let Some(running) = requests.upgrade().filter(|r| !r.is_closed()) else { return };
        if last_used.lock().unwrap().elapsed() > IDLE_LIMIT {
            let mut state = HELPER.lock().await;
            if state.helper.as_ref().is_some_and(|h| h.requests.same_channel(&running)) {
                state.helper = None;
            }
            return;
        }
    }
}

/// Writes the script under the helper folder, where both ways of starting it
/// find it: `helper\swoop\yt_dlp_plugins\extractor\swoop_helper.py`.
fn write_script() -> std::io::Result<(PathBuf, PathBuf)> {
    let home = HOME.get().cloned().unwrap_or_else(|| std::env::temp_dir().join("swoop-helper"));
    let dir = home.join("swoop").join("yt_dlp_plugins").join("extractor");
    let script = dir.join("swoop_helper.py");
    if std::fs::read_to_string(&script).ok().as_deref() != Some(SCRIPT) {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&script, SCRIPT)?;
    }
    Ok((home, script))
}

async fn start() -> Result<Helper, String> {
    let exe = crate::video::find_binary("yt-dlp").ok_or("yt-dlp was not found")?;
    let (home, script) = write_script().map_err(|e| e.to_string())?;
    let mut cmd = match crate::video::pip_python(&exe) {
        Some(py) => {
            let mut c = crate::video::command(&py);
            // Python must not look for its own modules in the script's folder.
            c.env("PYTHONSAFEPATH", "1").arg("-u").arg(&script);
            c
        }
        None => {
            let mut c = crate::video::command(&exe);
            c.args(["--ignore-config", "-q", "--no-warnings", "--plugin-dirs"]).arg(&home).arg("swoop:serve");
            c
        }
    };
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("no input")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no output")?).lines();

    let ready = async {
        while let Ok(Some(line)) = lines.next_line().await {
            // Anything else printed on the way isn't ours.
            match serde_json::from_str::<Value>(&line) {
                Ok(v) if v["ready"] == true => return Ok(v),
                Ok(v) if v["ready"] == false => return Err(v["error"].as_str().unwrap_or("yt-dlp couldn't be loaded").to_string()),
                _ => {}
            }
        }
        Err("it ended at once".to_string())
    };
    let ready = tokio::time::timeout(START_LIMIT, ready).await.map_err(|_| "it took too long to load".to_string())??;
    log::info!("yt-dlp {} loaded", ready["version"].as_str().unwrap_or("?"));

    let (requests, mut rx) = mpsc::unbounded_channel::<String>();
    let h = Helper {
        requests,
        waiting: Default::default(),
        stuck: Default::default(),
        last_used: Arc::new(Mutex::new(Instant::now())),
        stop: CancellationToken::new(),
        gone: CancellationToken::new(),
    };
    // Ends, closing the helper's input, when the last `Helper` is dropped.
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });
    let (waiting, stuck, stop, gone) = (h.waiting.clone(), h.stuck.clone(), h.stop.clone(), h.gone.clone());
    tokio::spawn(async move {
        loop {
            let line = tokio::select! {
                _ = stop.cancelled() => break,
                l = lines.next_line() => l,
            };
            let Ok(Some(line)) = line else { break };
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(id) = v["id"].as_u64() else { continue };
            match waiting.lock().unwrap().remove(&id) {
                Some(tx) => {
                    let _ = tx.send(v);
                }
                None => {
                    // One that had been given up on ended after all.
                    if stuck.load(Ordering::Relaxed) > 0 {
                        stuck.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
        }
        // Closing its input ends it. Whoever still waits runs yt-dlp instead.
        writer.abort();
        waiting.lock().unwrap().clear();
        if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
        gone.cancel();
    });
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Offline (local test server); skipped when yt-dlp isn't installed.
    #[tokio::test(flavor = "multi_thread")]
    async fn answers_lookups_side_by_side_and_reports_failures() {
        if crate::video::find_binary("yt-dlp").is_none() {
            eprintln!("yt-dlp not installed; skipping");
            return;
        }
        let srv = swoop_testserver::spawn().await;
        let args: Vec<String> = ["-J", "--no-playlist", "--no-warnings"].map(String::from).to_vec();
        let picks = json!([{ "id": "best", "format": "bv*+ba/b", "sort": "ext:mp4:m4a", "merge": "mp4" }]);
        let good = srv.url("/file/200000?name=clip.mp4&type=video/mp4");
        let bad = srv.url("/file/1000?status=404");
        let limit = Duration::from_secs(30);
        let (a, b, c) = tokio::join!(
            look_up(&good, &args, false, &picks, limit),
            look_up(&bad, &args, false, &picks, limit),
            look_up(&good, &args, true, &picks, limit)
        );
        let a = a.expect("the helper runs").expect("the file is found");
        let format = a["info"]["formats"][0]["format_id"].as_str().or(a["info"]["format_id"].as_str()).unwrap();
        assert_eq!(a["picks"]["best"]["formats"], json!([format]), "yt-dlp's own choice comes along");
        assert!(c.unwrap().is_ok());
        let e = b.expect("the helper runs").expect_err("nothing there");
        assert!(e.lines().any(|l| l.starts_with("ERROR:")) && e.contains("404"), "{e}");

        // The next lookup uses the same process: no second start.
        let started = Instant::now();
        assert!(look_up(&good, &args, false, &picks, limit).await.unwrap().is_ok());
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    }

    /// Stands in for yt-dlp and for YouTube, which knows its visitors by their
    /// cookies and gives some of them only the first minute of a video.
    const PICKY_YOUTUBE: &str = r#"
import types
visitors, tried_out = 0, {1, 2, 5, 6, 7, 8, 9}
def parse_options(args): return types.SimpleNamespace(ydl_opts={})
class Refused(Exception): status = 403
class Jar(list): set_cookie = list.append
class YoutubeDL:
    def __init__(self, params): self.params, self.cookiejar = dict(params), Jar()
    def __enter__(self): return self
    def __exit__(self, *_): pass
    def extract_info(self, url, download):
        global visitors
        if not self.cookiejar:
            visitors += 1
            self.cookiejar.append(types.SimpleNamespace(value=visitors, domain=".youtube.com"))
        seconds = 30 if "short" in url else 600
        link = {"format_id": "140", "protocol": "https", "url": "https://video.example/", "filesize": seconds * 1000}
        return {"extractor_key": "Youtube", "title": f"visitor {self.cookiejar[0].value}", "duration": seconds, "formats": [link]}
    def urlopen(self, request):
        first = int(request.headers["Range"].removeprefix("bytes=").split("-")[0])
        if first >= 60 * 1000 and self.cookiejar[0].value in tried_out: raise Refused()
        return types.SimpleNamespace(close=lambda: None)
    def post_extract(self, info): pass
    def sanitize_info(self, info): return info
    def close(self): pass
"#;

    #[test]
    fn finds_a_visitor_who_gets_whole_videos_and_keeps_to_it() {
        use std::io::{BufRead, Write};
        use std::process::Command;
        let Some(python) = ["python", "python3"].into_iter().find(|p| Command::new(p).args(["-c", ""]).output().is_ok_and(|o| o.status.success())) else {
            eprintln!("Python not installed; skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("yt_dlp");
        std::fs::create_dir(&fake).unwrap();
        let request = "class Request:\n    def __init__(self, url, headers, extensions): self.headers = headers\n";
        for (name, text) in [("__init__.py", PICKY_YOUTUBE), ("version.py", "__version__ = '1'"), ("networking.py", request)] {
            std::fs::write(fake.join(name), text).unwrap();
        }
        let script = dir.path().join("helper.py");
        std::fs::write(&script, SCRIPT).unwrap();
        let mut helper = Command::new(python).arg(&script).env("PYTHONPATH", dir.path()).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut ask, mut answers) = (helper.stdin.take().unwrap(), std::io::BufReader::new(helper.stdout.take().unwrap()).lines());
        assert!(answers.next().unwrap().unwrap().contains("\"ready\": true"));
        let mut visitor = |before: &str, page: &str, option: &str| {
            write!(ask, "{before}{}\n", json!({ "id": 1, "url": page, "args": ["-J", option], "js": false, "picks": [] })).unwrap();
            let v: Value = serde_json::from_str(&answers.next().unwrap().unwrap()).unwrap();
            v["info"]["title"].as_str().unwrap_or("nobody").to_string()
        };
        assert_eq!(visitor("", "https://short.example/", ""), "visitor 1", "gets all of a short video, which says nothing about longer ones");
        assert_eq!(visitor("", "https://a.example/", ""), "visitor 3", "the first one who gets all of a long one");
        assert_eq!(visitor("", "https://b.example/", ""), "visitor 3", "who is kept");
        assert_eq!(visitor("", "https://c.example/", "--force-ipv4"), "visitor 3", "for lookups of every kind");
        assert_eq!(visitor(NOT_ANY_MORE, "https://b.example/", ""), "visitor 4", "a download was refused all the same: somebody else");
        assert_eq!(visitor(NOT_ANY_MORE, "https://b.example/", ""), "visitor 9", "nobody gets everything: don't try for ever");
        assert_eq!(visitor(NOT_ANY_MORE, "https://b.example/", ""), "visitor 10", "and not for every video");
        drop(ask);
        helper.wait().unwrap();
    }
}
