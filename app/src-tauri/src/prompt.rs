//! The "Download file info" window. As in IDM, a file starts downloading the
//! moment the browser hands it over, while the window still asks where it
//! should go; by the time the answer comes, a small file is already there.
//! Until then the download is "undecided": it isn't in the list, finishes
//! quietly, and Cancel removes it again with whatever it saved.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::Deserialize;
use swoop_engine::Status;

use crate::capture::DownloadCapture;
use crate::manager::{Manager, append};
use crate::model::{DownloadRecord, Kind, NewDownload};

/// What the user chose. Anything left out stays as it is.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Decision {
    pub file_name: Option<String>,
    pub dest_dir: Option<String>,
    pub category: Option<String>,
    pub description: Option<String>,
    /// False: "Download later".
    pub start: bool,
    pub queue_id: Option<i64>,
}

/// A captured file as a download, named and placed by what the browser said.
/// The second value is true when that's only a guess from the address (the
/// server's own name then replaces it, see `Manager::add_as`).
pub fn as_download(mgr: &Manager, d: &DownloadCapture) -> (NewDownload, bool) {
    let told = d.file_name.as_deref().filter(|n| !n.trim().is_empty());
    let name = told
        .map(swoop_engine::sanitize_file_name)
        .or_else(|| url::Url::parse(&d.url).ok().and_then(|u| swoop_engine::filename_from_url(&u)).map(|n| swoop_engine::sanitize_file_name(&n)))
        .unwrap_or_else(|| "download".into());
    let (category, dir) = mgr.placement_for(&name);
    let new = NewDownload {
        url: d.url.clone(),
        page_url: d.page_url.clone().or_else(|| d.referrer.clone()).filter(|p| !p.is_empty()),
        file_name: name,
        dest_dir: dir.to_string_lossy().into_owned(),
        category,
        size: d.file_size,
        headers: d.headers(),
        kind: Kind::Http,
        video_format: None,
        cookies_file: None,
        queue_id: None,
        description: String::new(),
        resumable: false,
    };
    (new, told.is_none())
}

impl Manager {
    /// Adds a captured file as undecided. With `fetch` it starts downloading;
    /// without (a link that was merely copied), Swoop only asks the server
    /// about it.
    pub fn propose(self: &Arc<Self>, d: &DownloadCapture, fetch: bool) -> Result<i64> {
        let (new, guessed) = as_download(self, d);
        let id = self.db().insert(&new, Status::Paused)?;
        self.hide(id);
        if guessed {
            self.unnamed.lock().unwrap().insert(id);
        }
        if fetch {
            self.start_inner(id, false, None)?;
        } else {
            let me = self.clone();
            tauri::async_runtime::spawn(async move { me.ask_server(id, guessed).await });
        }
        Ok(id)
    }

    /// Name, size and whether it can resume, without downloading.
    async fn ask_server(self: Arc<Self>, id: i64, guessed: bool) {
        let Ok(Some(rec)) = self.db().get(id) else { return };
        let found = crate::capture::probe_refused(self.settings().proxy(), &rec.url, &rec.headers).await;
        if !self.is_undecided(id) || self.is_active(id) {
            return; // decided meanwhile
        }
        match found {
            Ok(p) => {
                if guessed {
                    let (category, dir) = self.placement_for(&p.file_name);
                    let _ = self.db().set_place(id, &p.file_name, &dir.to_string_lossy(), &category);
                }
                let db = self.db();
                let _ = db.set_file(id, if guessed { &p.file_name } else { &rec.file_name }, Some(p.resumable));
                let _ = db.set_progress(id, 0, p.size);
            }
            Err(e) => {
                let _ = self.db().set_status(id, Status::Failed, Some(&e));
            }
        }
        self.emit_record(id);
    }

    /// The user answered: put the file where they want it and carry on, or
    /// leave it for later.
    pub async fn decide(self: &Arc<Self>, id: i64, d: Decision) -> Result<()> {
        let rec = self.db().get(id)?.ok_or_else(|| anyhow!("This download is gone."))?;
        let name = d.file_name.as_deref().map(swoop_engine::sanitize_file_name).unwrap_or_else(|| rec.file_name.clone());
        let dir = PathBuf::from(d.dest_dir.as_deref().map(str::trim).filter(|p| !p.is_empty()).unwrap_or(&rec.dest_dir));
        let moves = name != rec.file_name || dir != Path::new(&rec.dest_dir);
        if moves || !d.start {
            self.stop_and_wait(id).await;
        }
        if moves {
            // It may have been named or finished while it stopped.
            let now = self.db().get(id)?.ok_or_else(|| anyhow!("This download is gone."))?;
            let name = if d.file_name.is_some() { name } else { now.file_name.clone() };
            let (to, at) = (dir.join(&name), now.clone());
            let saved = tokio::task::spawn_blocking(move || move_files(&at, &to)).await??;
            let name = saved.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name);
            self.db().set_place(id, &name, &dir.to_string_lossy(), &now.category)?;
            if d.file_name.is_some() {
                self.unnamed.lock().unwrap().remove(&id);
            }
        }
        {
            let db = self.db();
            db.set_details(id, d.category.as_deref(), d.description.as_deref())?;
            db.set_queue(id, d.queue_id)?;
        }
        self.unhide(id);
        let rec = self.db().get(id)?.ok_or_else(|| anyhow!("This download is gone."))?;
        if rec.status == Status::Completed {
            self.emit_record(id);
            self.announce(id, &Path::new(&rec.dest_dir).join(&rec.file_name));
        } else if d.start {
            self.start_inner(id, false, None)?;
            self.emit_record(id); // already running: tell the list about it
        } else {
            self.db().set_status(id, if d.queue_id.is_some() { Status::Queued } else { Status::Paused }, None)?;
            self.emit_record(id);
            self.pump();
        }
        Ok(())
    }

    /// Cancelled, or the window was closed: as if it had never been.
    pub fn withdraw(self: &Arc<Self>, id: i64) {
        if self.is_undecided(id) {
            let _ = self.delete(id, true);
        }
    }

    /// Stops a running download and waits until it has let go of its files.
    pub async fn stop_and_wait(&self, id: i64) {
        self.pause(id);
        for _ in 0..500 {
            if !self.is_active(id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Removes what the last run left undecided (Swoop or the PC was shut down
    /// while the question was still open).
    pub fn clear_undecided(self: &Arc<Self>) {
        let left = self.db().undecided();
        for id in left {
            let rec = self.db().get(id); // on its own: `if let` would keep the database locked
            if let Ok(Some(rec)) = rec {
                let _ = self.db().delete(id);
                remove_files(&rec, true);
            }
        }
        let _ = self.db().save_undecided(&[]);
    }
}

/// Moves a finished file, or an unfinished one's parts, to `to`. Returns where
/// it ended up: a finished file never replaces another one.
fn move_files(rec: &DownloadRecord, to: &Path) -> Result<PathBuf> {
    let from = Path::new(&rec.dest_dir).join(&rec.file_name);
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if rec.status == Status::Completed {
        let to = swoop_engine::unique_path(to);
        move_file(&from, &to)?;
        return Ok(to);
    }
    for suffix in [".part", ".part.meta"] {
        let part = append(&from, suffix);
        if part.is_file() {
            move_file(&part, &append(to, suffix))?;
        }
    }
    Ok(to.to_path_buf())
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    const NOT_SAME_DEVICE: i32 = 17;
    match std::fs::rename(from, to) {
        // Another drive: Windows can't move there in one step.
        Err(e) if e.raw_os_error() == Some(NOT_SAME_DEVICE) => {
            std::fs::copy(from, to)?;
            std::fs::remove_file(from)
        }
        r => r,
    }
}

/// Deletes what a removed download left on disk: always its unfinished parts,
/// and its finished file if `finished` says so.
pub fn remove_files(rec: &DownloadRecord, finished: bool) {
    let base = Path::new(&rec.dest_dir).join(&rec.file_name);
    let mut doomed = vec![append(&base, ".part"), append(&base, ".part.meta")];
    // Only once it's finished is the file under that name this download's;
    // before, it can be an older one with the same name.
    if finished && rec.status == Status::Completed {
        doomed.push(base.clone());
    }
    if rec.kind == Kind::Video {
        // What yt-dlp leaves (<stem>.<format>.<ext>.part and the like), and the
        // folder Swoop collects a video in (see fetch.rs).
        if let (Some(stem), Ok(dir)) = (base.file_stem(), std::fs::read_dir(&rec.dest_dir)) {
            let stem = stem.to_string_lossy().into_owned();
            let _ = std::fs::remove_dir_all(crate::fetch::work_dir(Path::new(&rec.dest_dir), &stem));
            for e in dir.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&format!("{stem}.")) && (n.ends_with(".part") || n.ends_with(".ytdl") || n.ends_with(".part.meta")) {
                    if e.path().is_dir() {
                        // Before 1.1, a stream's pieces were in one of these.
                        let _ = std::fs::remove_dir_all(e.path());
                    } else {
                        doomed.push(e.path());
                    }
                }
            }
        }
        if let Some(c) = &rec.cookies_file {
            doomed.push(PathBuf::from(c));
        }
    }
    for p in doomed {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn record(dir: &Path, name: &str, status: Status) -> DownloadRecord {
        let db = Db::open(&dir.join("t.db")).unwrap();
        let new = NewDownload {
            url: "https://x.example/f".into(),
            page_url: None,
            file_name: name.into(),
            dest_dir: dir.join("in").to_string_lossy().into_owned(),
            category: "General".into(),
            size: None,
            headers: vec![],
            kind: Kind::Http,
            video_format: None,
            cookies_file: None,
            queue_id: None,
            description: String::new(),
            resumable: true,
        };
        std::fs::create_dir_all(dir.join("in")).unwrap();
        let id = db.insert(&new, status).unwrap();
        db.get(id).unwrap().unwrap()
    }

    #[test]
    fn a_file_moves_to_where_the_user_wants_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (from, to) = (tmp.path().join("in"), tmp.path().join("out").join("new"));

        // Finished: the file itself, next to one of the same name.
        let rec = record(tmp.path(), "a.zip", Status::Completed);
        std::fs::write(from.join("a.zip"), b"mine").unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("b.zip"), b"older").unwrap();
        let saved = move_files(&rec, &to.join("b.zip")).unwrap();
        assert_eq!(saved, to.join("b (1).zip"));
        assert_eq!((std::fs::read(&saved).unwrap(), std::fs::read(to.join("b.zip")).unwrap()), (b"mine".to_vec(), b"older".to_vec()));
        assert!(!from.join("a.zip").exists());

        // Unfinished: its parts, so it carries on from there.
        let rec = record(tmp.path(), "c.zip", Status::Paused);
        std::fs::write(from.join("c.zip.part"), b"half").unwrap();
        std::fs::write(from.join("c.zip.part.meta"), b"{}").unwrap();
        assert_eq!(move_files(&rec, &to.join("d.zip")).unwrap(), to.join("d.zip"));
        assert!(to.join("d.zip.part").is_file() && to.join("d.zip.part.meta").is_file() && !from.join("c.zip.part").exists());
    }

    #[test]
    fn cancelling_never_deletes_an_older_file_of_the_same_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("in");
        let rec = record(tmp.path(), "report.pdf", Status::Paused);
        std::fs::write(dir.join("report.pdf"), b"last month's").unwrap();
        std::fs::write(dir.join("report.pdf.part"), b"half").unwrap();
        remove_files(&rec, true);
        assert!(dir.join("report.pdf").is_file(), "not this download's file");
        assert!(!dir.join("report.pdf.part").exists());

        let rec = record(tmp.path(), "report (1).pdf", Status::Completed);
        std::fs::write(dir.join("report (1).pdf"), b"this one's").unwrap();
        remove_files(&rec, false);
        assert!(dir.join("report (1).pdf").is_file(), "only removed from the list");
        remove_files(&rec, true);
        assert!(!dir.join("report (1).pdf").exists());
    }

    #[test]
    fn a_removed_video_takes_only_its_own_pieces_along() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("in");
        let rec = DownloadRecord { kind: Kind::Video, ..record(tmp.path(), "Clip.mp4", Status::Paused) };
        for f in ["Clip.f137.mp4.part", "Clip.f140.m4a.part", "Clip.f137.mp4.part.meta", "Clip.mp4.ytdl", "Clip two.f137.mp4.part", "Clip.srt"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        for (folder, file) in [("Clip.hls.part", "00000.seg"), ("Clip.swoop", "137.mp4.part")] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join(file), b"x").unwrap();
        }
        remove_files(&rec, true);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["Clip two.f137.mp4.part", "Clip.srt"]);
    }
}
