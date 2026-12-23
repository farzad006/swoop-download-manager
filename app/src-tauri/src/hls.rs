//! HLS streams (`.m3u8`): reads their playlists, so that Swoop can offer the
//! qualities and fetch the pieces itself (see fetch.rs) instead of having
//! yt-dlp read it all again. Anything unusual (encrypted pieces, live streams)
//! is left to yt-dlp.

use std::time::Duration;

use url::Url;

use crate::fetch::{Fail, Piece, Plan, Source, Track};
use crate::video::{Choice, VideoInfo, VideoJob};

/// True for addresses whose path ends in `.m3u8`.
pub fn is_hls(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".m3u8"))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Variant {
    pub url: String,
    pub bandwidth: u64,
    /// Bits per second on average, when it says so.
    pub average: Option<u64>,
    pub height: Option<u32>,
    /// The playlist with its sound, when that's a stream of its own.
    pub sound: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    pub pieces: Vec<Piece>,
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

/// `length@offset`; without an offset it carries on from `after`, the end of
/// the piece before.
fn byte_range(s: &str, after: Option<u64>) -> Result<(u64, u64), String> {
    let (length, offset) = s.split_once('@').map_or((s, None), |(l, o)| (l, Some(o)));
    let length: u64 = length.trim().parse().ok().filter(|l| *l > 0).ok_or("a piece of no length")?;
    let from = match offset {
        Some(o) => o.trim().parse().map_err(|_| "a piece that starts nowhere")?,
        None => after.ok_or("a piece that follows nothing")?,
    };
    Ok((from, from + length - 1))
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
    let mut quality: Option<(Variant, Option<String>)> = None;
    // Sound of its own: (group, address, whether it's the usual one).
    let mut sounds: Vec<(String, String, bool)> = Vec::new();
    let mut header: Option<Piece> = None;
    let mut range: Option<String> = None;
    for line in lines {
        if let Some(a) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let a = attributes(a);
            let number = |k: &str| attr(&a, k).and_then(|b| b.parse().ok());
            let height = attr(&a, "RESOLUTION").and_then(|r| r.split(['x', 'X']).nth(1)).and_then(|h| h.trim().parse().ok());
            let v = Variant { bandwidth: number("BANDWIDTH").unwrap_or(0), average: number("AVERAGE-BANDWIDTH"), height, ..Default::default() };
            quality = Some((v, attr(&a, "AUDIO").map(str::to_owned)));
        } else if let Some(a) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attributes(a);
            if let (Some("AUDIO"), Some(uri)) = (attr(&a, "TYPE"), attr(&a, "URI")) {
                sounds.push((attr(&a, "GROUP-ID").unwrap_or_default().into(), join(uri)?, attr(&a, "DEFAULT") == Some("YES")));
            }
        } else if let Some(a) = line.strip_prefix("#EXT-X-KEY:") {
            if attr(&attributes(a), "METHOD").is_some_and(|m| m != "NONE") {
                return Err("the stream is encrypted".into());
            }
        } else if let Some(a) = line.strip_prefix("#EXT-X-MAP:") {
            // The header piece of fMP4 streams goes in front of what follows.
            let a = attributes(a);
            let url = join(attr(&a, "URI").ok_or("a header piece without an address")?)?;
            let piece = Piece { url, range: attr(&a, "BYTERANGE").map(|r| byte_range(r, Some(0))).transpose()? };
            if header.as_ref() != Some(&piece) {
                media.pieces.push(piece.clone());
                header = Some(piece);
            }
        } else if let Some(r) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = Some(r.to_string());
        } else if let Some(d) = line.strip_prefix("#EXTINF:") {
            media.duration += d.split(',').next().and_then(|x| x.trim().parse::<f64>().ok()).unwrap_or(0.0);
        } else if line == "#EXT-X-ENDLIST" || line == "#EXT-X-PLAYLIST-TYPE:VOD" {
            ended = true;
        } else if line.starts_with('#') {
            // Other tags don't matter here.
        } else if let Some((v, group)) = quality.take() {
            variants.push((Variant { url: join(line)?, ..v }, group));
        } else {
            let url = join(line)?;
            let after = media.pieces.last().filter(|p| p.url == url).and_then(|p| p.range).map(|(_, to)| to + 1);
            let range = range.take().map(|r| byte_range(&r, after)).transpose()?;
            media.pieces.push(Piece { url, range });
        }
    }
    if !variants.is_empty() {
        let sound_of = |group: &str| sounds.iter().filter(|(g, _, _)| g == group).min_by_key(|(_, _, usual)| !usual).map(|(_, url, _)| url.clone());
        return Ok(Playlist::Master(variants.into_iter().map(|(v, group)| Variant { sound: group.and_then(|g| sound_of(&g)), ..v }).collect()));
    }
    if media.duration == 0.0 {
        return Err("the playlist is empty".into());
    }
    if !ended {
        return Err("a live stream".into());
    }
    Ok(Playlist::Media(media))
}

/// The quality to download: `best` (also for its sound alone), or the tallest
/// no taller than `h<height>` (the smallest if all are taller).
pub fn pick<'a>(variants: &'a [Variant], choice: &str) -> Option<&'a Variant> {
    let rank = |v: &&Variant| (v.height.unwrap_or(0), v.bandwidth);
    match choice.strip_prefix('h').and_then(|h| h.parse::<u32>().ok()) {
        Some(want) => variants.iter().filter(|v| v.height.is_some_and(|h| h <= want)).max_by_key(rank).or_else(|| variants.iter().min_by_key(rank)),
        None => variants.iter().max_by_key(rank),
    }
}

/// The quality list for the download window, like `video::parse_info`'s. With
/// a duration in seconds, sizes are worked out from the bit rates.
pub fn choices(variants: &[Variant], duration: Option<f64>) -> Vec<Choice> {
    let mut heights: Vec<u32> = variants.iter().filter_map(|v| v.height).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    let choice = |id: String, label: String| {
        let v = pick(variants, &id);
        let rate = v.map(|v| v.average.unwrap_or(v.bandwidth)).filter(|r| *r > 0 && id != "audio");
        let size = rate.zip(duration).map(|(bits, secs)| (bits as f64 / 8.0 * secs) as u64);
        let ext = if id == "audio" { "mp3" } else { "mp4" };
        Choice { height: v.and_then(|v| v.height).filter(|_| id != "audio"), size, approx: size.is_some(), ext: Some(ext.into()), id, label }
    };
    let mut c = vec![choice("best".into(), "Best quality".into())];
    c.extend(heights.into_iter().map(|h| choice(format!("h{h}"), format!("{h}p"))));
    c.push(choice("audio".into(), "Audio only (MP3)".into()));
    c
}

async fn read(url: &str, headers: &[(String, String)], proxy: Option<&str>) -> Result<Playlist, Fail> {
    let (at, text) = crate::fetch::text(url, headers, proxy).await?;
    parse(&text, &at).map_err(Fail::Other)
}

/// The quality list of a stream, read in a second or less (yt-dlp needs three
/// or more). The title is a placeholder: the browser tab's is used (see
/// `Manager::video_info`).
pub async fn info(url: &str, headers: &[(String, String)], proxy: Option<&str>) -> Result<VideoInfo, String> {
    let look = async {
        let (variants, duration) = match read(url, headers, proxy).await? {
            Playlist::Media(m) => (vec![], Some(m.duration)),
            Playlist::Master(v) => {
                // One quality's playlist says how long it is.
                let first = pick(&v, "best").map(|v| v.url.clone()).unwrap_or_default();
                let media = tokio::time::timeout(Duration::from_secs(4), read(&first, headers, proxy)).await;
                let duration = if let Ok(Ok(Playlist::Media(m))) = media { Some(m.duration) } else { None };
                (v, duration)
            }
        };
        Ok::<_, Fail>((choices(&variants, duration), duration))
    };
    let (choices, duration) = match tokio::time::timeout(Duration::from_secs(25), look).await {
        Ok(found) => found.map_err(Fail::text)?,
        Err(_) => return Err(crate::video::TOO_SLOW.into()),
    };
    Ok(VideoInfo { title: "video".into(), thumbnail: None, duration, extractor: "HLS".into(), webpage_url: url.into(), is_live: false, choices })
}

/// The pieces of a stream; the best quality's, if it offers several.
pub async fn pieces(url: &str, headers_for: impl Fn(&str) -> Vec<(String, String)>, proxy: Option<&str>) -> Result<Vec<Piece>, Fail> {
    let mut url = url.to_string();
    for _ in 0..2 {
        match read(&url, &headers_for(&url), proxy).await? {
            Playlist::Media(m) => return Ok(m.pieces),
            Playlist::Master(v) => match pick(&v, "best") {
                Some(Variant { url: next, sound: None, .. }) => url = next.clone(),
                _ => break,
            },
        }
    }
    Err(Fail::Other("a playlist of playlists".into()))
}

/// What to fetch for a job whose address is a stream's.
pub async fn plan(job: &VideoJob<'_>) -> Result<Plan, String> {
    let cookies = job.cookies_file.map(crate::video::read_cookies).unwrap_or_default();
    let track = |id: String, source: Source, picture: bool, sound: bool| Track {
        id,
        ext: "stream".into(),
        source,
        headers: job.headers.to_vec(),
        cookies: cookies.clone(),
        size: None,
        picture,
        sound,
    };
    let first = track(String::new(), Source::Playlist(job.url.into()), true, true);
    let tracks = match read(job.url, &first.headers_for(job.url), job.proxy).await.map_err(Fail::text)? {
        Playlist::Media(m) => vec![track("video".into(), Source::Pieces(m.pieces), true, true)],
        Playlist::Master(variants) => {
            let v = pick(&variants, job.choice).ok_or("no matching quality")?;
            let id = format!("video-{}-{}", v.height.unwrap_or(0), v.bandwidth);
            let picture = |sound| track(id, Source::Playlist(v.url.clone()), true, sound);
            let sound = v.sound.clone().map(|url| track("sound".into(), Source::Playlist(url), false, true));
            match sound {
                Some(sound) if job.choice == "audio" => vec![sound],
                Some(sound) => vec![picture(false), sound],
                None => vec![picture(true)],
            }
        }
    };
    Ok(Plan { tracks, ext: if job.choice == "audio" { "mp3" } else { "mp4" }.into(), opens: None })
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
        assert_eq!(v[0], Variant { url: "https://cdn.example/hls/abc/360/index.m3u8?t=1".into(), bandwidth: 800_000, height: Some(360), ..Default::default() }, "relative to the playlist");
        assert_eq!(v[1].url, "https://cdn2.example/720/index.m3u8");
        assert_eq!(v[2].url, "https://cdn.example/hls/480/index.m3u8");
        assert_eq!(pick(&v, "best").and_then(|v| v.height), Some(720));
        assert_eq!(pick(&v, "h480").and_then(|v| v.height), Some(480));
        assert_eq!(pick(&v, "h500").and_then(|v| v.height), Some(480), "the tallest that isn't taller");
        assert_eq!(pick(&v, "h240").and_then(|v| v.height), Some(360), "all taller: the smallest");
        assert_eq!(pick(&v, "audio").and_then(|v| v.height), Some(720), "the best one's sound");
        let list = choices(&v, Some(80.0));
        let ids: Vec<&str> = list.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["best", "h720", "h480", "h360", "audio"]);
        let size = |id: &str| list.iter().find(|c| c.id == id).unwrap().size;
        assert_eq!((size("best"), size("h360"), size("audio")), (Some(25_000_000), Some(8_000_000), None), "bit rate times duration");
        assert!(choices(&v, None).iter().all(|c| c.size.is_none() && !c.approx));
    }

    #[test]
    fn sound_can_be_a_stream_of_its_own() {
        let media = |more: &str| format!("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",{more}\n");
        let master = |tags: &str| MASTER.replace("CODECS=\"avc1.4d401f,mp4a.40.2\"", "CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"a\"").replace("#EXT-X-VERSION:3\n", &format!("#EXT-X-VERSION:3\n{tags}"));
        let sound = |tags: &str| {
            let Ok(Playlist::Master(v)) = parse(&master(tags), "https://cdn.example/hls/master.m3u8") else { panic!("a master playlist") };
            assert_eq!(v[0].sound, None, "only for qualities that say so");
            v[1].sound.clone()
        };
        let both = media("NAME=\"fr\",URI=\"fr.m3u8\"") + &media("NAME=\"en\",DEFAULT=YES,URI=\"en.m3u8\"");
        assert_eq!(sound(&both).as_deref(), Some("https://cdn.example/hls/en.m3u8"), "the default language");
        assert_eq!(sound(&media("NAME=\"en\",DEFAULT=YES")), None, "without an address it's in the video");
        assert_eq!(sound(""), None);
    }

    #[test]
    fn reads_the_pieces_of_a_stream() {
        let Ok(Playlist::Media(m)) = parse(MEDIA, "https://cdn.example/hls/abc/720/index.m3u8") else { panic!("a media playlist") };
        let urls = |m: &Media| m.pieces.iter().map(|p| p.url.clone()).collect::<Vec<_>>();
        assert_eq!(urls(&m), ["https://cdn.example/hls/abc/720/seg-0.ts", "https://cdn.example/hls/abc/720/seg-1.ts?x=1", "https://other.example/seg-2.ts"]);
        assert!(m.pieces.iter().all(|p| p.range.is_none()));
        assert!((m.duration - 24.5).abs() < 1e-9);
        let fmp4 = MEDIA.replace("#EXT-X-TARGETDURATION:10\n", "#EXT-X-TARGETDURATION:10\n#EXT-X-MAP:URI=\"init.mp4\"\n");
        let Ok(Playlist::Media(m)) = parse(&fmp4, "https://cdn.example/v/index.m3u8") else { panic!("fMP4") };
        assert_eq!(urls(&m)[..2], ["https://cdn.example/v/init.mp4", "https://cdn.example/v/seg-0.ts"], "the header piece in front");
    }

    #[test]
    fn pieces_can_be_stretches_of_one_file() {
        let list = "#EXTM3U\n#EXT-X-MAP:URI=\"all.mp4\",BYTERANGE=\"600@0\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:1000@600\nall.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:500\nall.mp4\n#EXT-X-ENDLIST\n";
        let Ok(Playlist::Media(m)) = parse(list, "https://cdn.example/v/i.m3u8") else { panic!("byte ranges") };
        assert_eq!(m.pieces.iter().map(|p| p.range).collect::<Vec<_>>(), [Some((0, 599)), Some((600, 1599)), Some((1600, 2099))], "one without an offset follows the one before");
        assert!(parse(&list.replace("1000@600", "1000").replace("all.mp4\",BYTERANGE", "init.mp4\",BYTERANGE"), "https://cdn.example/v/i.m3u8").is_err(), "nothing before it");
    }

    #[test]
    fn leaves_unusual_streams_to_ytdlp() {
        let base = "https://cdn.example/index.m3u8";
        let with = |tag: &str| MEDIA.replace("#EXT-X-TARGETDURATION:10\n", &format!("#EXT-X-TARGETDURATION:10\n{tag}\n"));
        assert!(parse(&with("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x01"), base).is_err(), "encrypted");
        assert!(parse(&with("#EXT-X-KEY:METHOD=NONE"), base).is_ok(), "METHOD=NONE isn't encryption");
        assert!(parse(&MEDIA.replace("#EXT-X-ENDLIST\n", ""), base).is_err(), "live");
        assert!(parse("<html>not found</html>", base).is_err());
        assert!(parse("#EXTM3U\n#EXT-X-ENDLIST\n", base).is_err(), "nothing in it");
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
