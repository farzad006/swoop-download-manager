//! Messages from the browser extension (via the native host) and from the
//! clipboard monitor, and the pending dialogs they open.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::manager::Manager;
use crate::video::BrowserCookie;
use crate::windows;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadCapture {
    pub url: String,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub page_url: Option<String>,
    /// `name=value; name2=value2` for the download URL.
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
    #[serde(default)]
    pub mime: Option<String>,
    /// Always ask, even when the "show dialog" option is off (context menu).
    #[serde(default)]
    pub force_dialog: bool,
    /// Only copied to the clipboard: nothing is fetched before the user agrees.
    #[serde(default)]
    pub copied: bool,
    /// The download behind the window that asks (see prompt.rs).
    #[serde(default)]
    pub download_id: Option<i64>,
}

impl DownloadCapture {
    pub fn headers(&self) -> Vec<(String, String)> {
        let mut h = Vec::new();
        if let Some(c) = self.cookies.as_ref().filter(|c| !c.is_empty()) {
            h.push(("Cookie".into(), c.clone()));
        }
        if let Some(r) = self.referrer.as_ref().or(self.page_url.as_ref()).filter(|r| !r.is_empty()) {
            h.push(("Referer".into(), r.clone()));
        }
        if let Some(ua) = self.user_agent.as_ref().filter(|u| !u.is_empty()) {
            h.push(("User-Agent".into(), ua.clone()));
        }
        h
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaStream {
    pub url: String,
    /// `hls`, `dash` or `file`.
    pub kind: String,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    /// The page's player has this very address open.
    #[serde(default)]
    pub playing: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoCapture {
    pub page_url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub streams: Vec<MediaStream>,
    #[serde(default, skip_serializing)]
    pub cookies: Vec<BrowserCookie>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// The quality picked on the page (`best`, `h720`, `audio`), or `ask` for
    /// the window with all options; without it the setting decides.
    #[serde(default)]
    pub choice: Option<String>,
    /// The page's player asked the browser to decrypt the video (DRM).
    #[serde(default)]
    pub protected: bool,
    /// The user asked for the qualities: look it up now, whatever the settings say.
    #[serde(default)]
    pub wanted: bool,
    /// The failed download that what's picked in the window takes the place of.
    #[serde(default)]
    pub replaces: Option<i64>,
}

impl VideoCapture {
    pub fn headers(&self) -> Vec<(String, String)> {
        let mut h = vec![("Referer".to_string(), self.page_url.clone())];
        if let Some(ua) = self.user_agent.as_ref().filter(|u| !u.is_empty()) {
            h.push(("User-Agent".into(), ua.clone()));
        }
        h
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub url: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinksCapture {
    pub page_url: String,
    /// Typed into "Add URL": all of them are wanted.
    #[serde(default)]
    pub typed: bool,
    pub links: Vec<Link>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Pending {
    Download(DownloadCapture),
    Video(VideoCapture),
    Links(LinksCapture),
}

pub async fn handle_browser(mgr: &Arc<Manager>, v: Value) -> Value {
    match v["type"].as_str() {
        Some("ping") => json!({ "ok": true, "app": "Swoop", "version": env!("CARGO_PKG_VERSION") }),
        Some("hello") => {
            if let Some(b) = v["browser"].as_str() {
                mgr.browser_connected(b);
            }
            json!({ "ok": true, "app": "Swoop", "version": env!("CARGO_PKG_VERSION") })
        }
        Some("video-prefetch") => {
            // The page shows a video: look it up now, ahead of the click.
            match serde_json::from_value::<VideoCapture>(v) {
                Ok(cap) => {
                    let mut known = mgr.prefetch_video(cap);
                    known["ok"] = true.into();
                    known
                }
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
        Some("config") => {
            let mut config = mgr.browser_config();
            config["ok"] = true.into();
            config
        }
        Some(_) => match serde_json::from_value::<Pending>(v) {
            Ok(p) => match capture(mgr, p) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => json!({ "ok": false, "running": true, "error": e }),
            },
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        },
        None => json!({ "ok": false, "error": "missing message type" }),
    }
}

/// Something to download: starts it, or opens the window that asks about it.
/// Quick in either case; windows open on their own. An error is for the user.
pub fn capture(mgr: &Arc<Manager>, p: Pending) -> Result<(), String> {
    let failed = |e: anyhow::Error| e.to_string();
    let (route, pending) = match p {
        Pending::Video(cap) => {
            if let Some(site) = crate::video::locked_site(&cap.page_url) {
                return Err(crate::video::locked_message(site));
            }
            let action = cap.choice.clone().unwrap_or_else(|| mgr.settings().video_click_action);
            if action != "ask" && !action.is_empty() {
                return mgr.quick_video(cap, action).map(|_| ()).map_err(failed);
            }
            ("video", Pending::Video(cap))
        }
        Pending::Download(mut d) => {
            if !mgr.settings().show_capture_dialog && !d.force_dialog {
                let (new, guessed) = crate::prompt::as_download(mgr, &d);
                return mgr.add_as(new, guessed, true, true).map(|_| ()).map_err(failed);
            }
            d.download_id = Some(mgr.propose(&d, !d.copied).map_err(failed)?);
            ("capture", Pending::Download(d))
        }
        links => ("grabber", links),
    };
    let token = mgr.put_pending(pending);
    let app = mgr.app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = windows::open_dialog(&app, route, &token) {
            log::warn!("couldn't open {route} window: {e}");
        }
    });
    Ok(())
}

async fn probe(proxy: Option<&str>, url: &str, headers: &[(String, String)]) -> Result<swoop_engine::Probe, String> {
    let client = client(proxy).map_err(|e| e.to_string())?;
    swoop_engine::probe(&client, url, &swoop_engine::header_map(headers)).await.map_err(|e| e.to_string())
}

fn client(proxy: Option<&str>) -> swoop_engine::Result<swoop_engine::Client> {
    swoop_engine::client_for(&swoop_engine::Options { proxy: proxy.map(str::to_owned), ..Default::default() })
}

/// The video files a page links to (see `video::videos_in_page`), best
/// first. Sends the given headers: the page's own Referer matters, some sites
/// (mydaddy.cc) answer "This domain has been blocked" without one. A dropped
/// connection is tried again; the whole thing takes 24 seconds at most.
pub async fn page_videos(mgr: &Manager, page_url: &str, headers: &[(String, String)]) -> Vec<String> {
    let Ok(client) = client(mgr.settings().proxy()) else { return vec![] };
    let mut headers = headers.to_vec();
    for _ in 0..3 {
        let map = swoop_engine::header_map(&headers);
        let fetch = async {
            let resp = client.get(page_url).headers(map).send().await.ok()?;
            Some((resp.status().as_u16(), resp.text().await.ok()?))
        };
        match tokio::time::timeout(Duration::from_secs(8), fetch).await {
            // Refused with a Referer: ask again without (see `Manager::run_http_refused`).
            Ok(Some((403, _))) if crate::manager::without_referer(&headers).is_some() => {
                headers = crate::manager::without_referer(&headers).unwrap_or_default();
            }
            Ok(Some((_, html))) => return crate::video::videos_in_page(&html, page_url),
            _ => {}
        }
    }
    vec![]
}

/// `probe`, once more without the Referer when the answer is a refusal or a
/// web page instead of the file (see `Manager::run_http_refused`).
pub async fn probe_refused(proxy: Option<&str>, url: &str, headers: &[(String, String)]) -> Result<swoop_engine::Probe, String> {
    let first = probe(proxy, url, headers).await;
    let bad = match &first {
        Ok(p) => p.content_type.as_deref().is_some_and(|t| t.starts_with("text/")),
        Err(e) => e.contains("(HTTP 403)"),
    };
    match crate::manager::without_referer(headers) {
        Some(bare) if bad => probe(proxy, url, &bare).await.or(first),
        _ => first,
    }
}

/// When yt-dlp can't read a video page, look for the video files written into
/// it ourselves. They're asked for their size side by side (one that takes over
/// 5 seconds is listed without); dead links are dropped.
pub async fn videos_on_page(mgr: &Manager, cap: &VideoCapture) -> Vec<MediaStream> {
    let headers = cap.headers();
    let found = page_videos(mgr, &cap.page_url, &headers).await;
    let checks: Vec<_> = found
        .into_iter()
        .take(6)
        .map(|url| {
            let (settings, headers) = (mgr.settings(), headers.clone());
            tokio::spawn(async move {
                let probed = tokio::time::timeout(Duration::from_secs(5), probe_refused(settings.proxy(), &url, &headers)).await;
                let (size, mime) = match probed {
                    Ok(Ok(p)) if p.content_type.as_deref().is_some_and(|t| t.starts_with("text/")) => return None,
                    Ok(Err(e)) if e.contains("HTTP 4") => return None,
                    Ok(Ok(p)) => (p.size, p.content_type),
                    _ => (None, None),
                };
                Some(MediaStream { url, kind: "file".into(), mime, size, playing: false })
            })
        })
        .collect();
    let mut out = Vec::new();
    for c in checks {
        out.extend(c.await.ok().flatten());
    }
    out
}

/// The most addresses one batch may make.
pub const BATCH_LIMIT: usize = 10_000;

/// IDM's "batch download": an address with a range in square brackets
/// stands for one address per number (or letter) in it.
/// `…/img[001-120].jpg` → `img001.jpg` … `img120.jpg` (zero-padded like the
/// first number), `…/part[a-d].zip` → `parta.zip` … `partd.zip`. Several
/// ranges multiply. `None` when there's no range, or it's too big.
pub fn expand_batch(url: &str) -> Option<Vec<String>> {
    let (open, close, values) = first_range(url)?;
    let (head, tail) = (&url[..open], &url[close + 1..]);
    let tails = match expand_batch(tail) {
        Some(t) => t,
        None if first_range(tail).is_none() => vec![tail.to_string()],
        None => return None, // a later range is too big
    };
    if values.len().checked_mul(tails.len())? > BATCH_LIMIT {
        return None;
    }
    Some(values.iter().flat_map(|v| tails.iter().map(move |t| format!("{head}{v}{t}"))).collect())
}

/// The first `[from-to]` in `s`: where it opens and closes, and its values.
fn first_range(s: &str) -> Option<(usize, usize, Vec<String>)> {
    let mut from = 0;
    while let Some(o) = s[from..].find('[').map(|i| i + from) {
        let Some(c) = s[o..].find(']').map(|i| i + o) else { return None };
        if let Some(values) = range_values(&s[o + 1..c]) {
            return Some((o, c, values));
        }
        from = o + 1;
    }
    None
}

fn range_values(inner: &str) -> Option<Vec<String>> {
    let (a, b) = inner.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if !a.is_empty() && !b.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && b.bytes().all(|c| c.is_ascii_digit()) {
        let (lo, hi): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
        if hi < lo || hi - lo >= BATCH_LIMIT as u64 {
            return None;
        }
        let width = if a.len() > 1 && a.starts_with('0') { a.len() } else { 0 };
        return Some((lo..=hi).map(|n| format!("{n:0width$}")).collect());
    }
    let (ca, cb) = (a.chars().collect::<Vec<_>>(), b.chars().collect::<Vec<_>>());
    match (ca.as_slice(), cb.as_slice()) {
        ([x], [y]) if x.is_ascii_alphabetic() && y.is_ascii_alphabetic() && x.is_ascii_lowercase() == y.is_ascii_lowercase() && x <= y => {
            Some((*x..=*y).map(String::from).collect())
        }
        _ => None,
    }
}

/// True for http(s) URLs whose path ends in one of the capture extensions
/// (wildcards like `R0*` allowed), used by the clipboard monitor.
pub fn looks_downloadable(text: &str, extensions: &[String]) -> bool {
    let Ok(url) = url::Url::parse(text.trim()) else { return false };
    if !matches!(url.scheme(), "http" | "https") || text.trim().contains(char::is_whitespace) {
        return false;
    }
    let Some(ext) = url.path().rsplit('/').next().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_uppercase()) else {
        return false;
    };
    extensions.iter().any(|pat| {
        let pat = pat.trim().to_ascii_uppercase();
        match pat.strip_suffix('*') {
            Some(prefix) => ext.starts_with(prefix),
            None => ext == pat,
        }
    })
}

/// `Cookie` header value for `url` from browser cookies.
pub fn cookie_header_for(url: &str, cookies: &[BrowserCookie]) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|c| {
            let d = c.domain.trim_start_matches('.').to_ascii_lowercase();
            let domain_ok = if c.host_only { host == d } else { host == d || host.ends_with(&format!(".{d}")) };
            domain_ok && u.path().starts_with(&c.path) && (!c.secure || u.scheme() == "https")
        })
        .map(|c| format!("{}={}", c.name, c.value))
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_address_becomes_one_per_number() {
        let urls = expand_batch("https://cdn.example/photos/img[008-011].jpg?s=1").unwrap();
        assert_eq!(urls, ["https://cdn.example/photos/img008.jpg?s=1", "https://cdn.example/photos/img009.jpg?s=1", "https://cdn.example/photos/img010.jpg?s=1", "https://cdn.example/photos/img011.jpg?s=1"]);
        assert_eq!(expand_batch("https://x.example/[9-10].mp3").unwrap(), ["https://x.example/9.mp3", "https://x.example/10.mp3"], "no padding unless the first number has it");
        assert_eq!(expand_batch("https://x.example/part[a-c].zip").unwrap(), ["https://x.example/parta.zip", "https://x.example/partb.zip", "https://x.example/partc.zip"]);
        assert_eq!(expand_batch("https://x.example/s[1-2]/e[1-2].mp4").unwrap(), ["https://x.example/s1/e1.mp4", "https://x.example/s1/e2.mp4", "https://x.example/s2/e1.mp4", "https://x.example/s2/e2.mp4"], "ranges multiply");
        assert_eq!(expand_batch("https://x.example/[tag]/v[1-2].mp4").unwrap(), ["https://x.example/[tag]/v1.mp4", "https://x.example/[tag]/v2.mp4"], "brackets that aren't a range stay");
        assert_eq!(expand_batch("https://x.example/file.zip"), None, "no range");
        assert_eq!(expand_batch("https://x.example/[5-1].zip"), None, "backwards");
        assert_eq!(expand_batch(&format!("https://x.example/[1-{}].zip", BATCH_LIMIT + 1)), None, "too many");
        assert_eq!(expand_batch("https://x.example/[1-200]/[1-200].zip"), None, "too many together");
        assert_eq!(expand_batch("https://x.example/[a-Z].zip"), None, "mixed case letters");
    }

    fn exts() -> Vec<String> {
        crate::model::Settings::default().capture_extensions
    }

    #[test]
    fn clipboard_urls() {
        assert!(looks_downloadable("https://x.com/a/file.ZIP", &exts()));
        assert!(looks_downloadable("https://x.com/a/archive.r01", &exts()), "wildcard R0*");
        assert!(!looks_downloadable("https://x.com/page.html", &exts()));
        assert!(!looks_downloadable("just text file.zip", &exts()));
        assert!(!looks_downloadable("ftp://x.com/a.zip", &exts()));
    }

    #[test]
    fn cookie_matching() {
        let c = |name: &str, domain: &str, host_only: bool, secure: bool| BrowserCookie {
            name: name.into(),
            value: "1".into(),
            domain: domain.into(),
            path: "/".into(),
            secure,
            host_only,
            expiration_date: None,
        };
        let jar = vec![c("a", ".example.com", false, false), c("b", "example.com", true, false), c("s", ".example.com", false, true)];
        assert_eq!(cookie_header_for("https://cdn.example.com/v.mp4", &jar).unwrap(), "a=1; s=1");
        assert_eq!(cookie_header_for("http://example.com/v.mp4", &jar).unwrap(), "a=1; b=1");
        assert!(cookie_header_for("https://other.com/", &jar).is_none());
    }

    #[test]
    fn pending_tagging_matches_extension_messages() {
        let p: Pending = serde_json::from_value(json!({"type": "download", "url": "https://x/a.zip", "fileSize": 5})).unwrap();
        assert!(matches!(p, Pending::Download(DownloadCapture { file_size: Some(5), .. })));
        let p: Pending = serde_json::from_value(json!({
            "type": "video", "pageUrl": "https://x/watch", "streams": [{"url": "https://x/m.m3u8", "kind": "hls"}],
            "cookies": [{"name": "n", "value": "v", "domain": ".x", "hostOnly": false, "expirationDate": 1.0}]
        }))
        .unwrap();
        assert!(matches!(p, Pending::Video(VideoCapture { ref streams, ref cookies, .. }) if streams.len() == 1 && cookies.len() == 1));
    }
}
