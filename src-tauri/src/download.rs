//! Album downloads: save an album's tracks to disk so they play offline.
//!
//! Nothing new on the playback side. Each track is resolved by the same client chain playback uses
//! (`AppState::resolve_for_download`), fetched in the same bounded range requests the audio proxy uses (an
//! open-ended GET is throttled to roughly realtime, see audioproxy.rs), and written into a folder
//! the Local tab watches. From then on it is an ordinary local file: `LOCAL:<path>`, no network.
//!
//! Layout: `<Music>/LiMusic/<Album artist>/<Album>/<NN> <Title>.m4a` plus `cover.jpg`.
//! Downloads ask YouTube for its AAC stream (`AudioQuality::Mp4`), saved as-is with no re-encode,
//! and tagged with lofty (title, artist, album, track, year, cover). A track YouTube offers no AAC
//! for falls back to its Opus/WebM stream, which can't hold tags lofty writes, so every file's
//! metadata also goes straight into the library table (`local::register_download`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use innertube::SongItem;
use serde::Serialize;
use std::io::Write;
use tauri::{Emitter, Manager};

use crate::state::AppState;

/// Same piece size as the audio proxy: big enough to amortise a request, small enough to dodge
/// the throttle on open-ended reads.
const CHUNK: u64 = 4 * 1024 * 1024;

/// Folder under the user's Music folder that downloads land in.
const DOWNLOAD_DIR: &str = "LiMusic";

/// What the album page shows while a download runs, and what `album-download` events carry.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    /// The YouTube album browseId the download was started from.
    pub id: String,
    pub done: usize,
    pub failed: usize,
    pub total: usize,
    /// Title of the track being fetched now, `None` once finished.
    pub current: Option<String>,
    pub finished: bool,
    /// The Local tab's id for the downloaded album, set once finished with at least one track.
    pub local_id: Option<String>,
    pub folder: Option<String>,
}

fn running() -> &'static Mutex<HashMap<String, Progress>> {
    static RUNNING: OnceLock<Mutex<HashMap<String, Progress>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

/// The download in progress for album `id`, if any (so a page opened mid-download shows it).
pub fn status(id: &str) -> Option<Progress> {
    running().lock().ok()?.get(id).cloned()
}

pub struct AlbumRequest {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub thumbnail: Option<String>,
    pub year: Option<String>,
    pub items: Vec<SongItem>,
}

/// Start downloading in the background. `Err` only when one for this album is already running.
pub fn start(state: Arc<AppState>, req: AlbumRequest) -> Result<(), String> {
    {
        let mut map = running().lock().map_err(|e| e.to_string())?;
        if map.contains_key(&req.id) {
            return Err("This album is already downloading".into());
        }
        map.insert(
            req.id.clone(),
            Progress {
                id: req.id.clone(),
                done: 0,
                failed: 0,
                total: req.items.len(),
                current: None,
                finished: false,
                local_id: None,
                folder: None,
            },
        );
    }
    tauri::async_runtime::spawn(async move {
        let id = req.id.clone();
        let last = run(&state, req).await;
        emit(&state, &last);
        if let Ok(mut map) = running().lock() {
            map.remove(&id);
        }
    });
    Ok(())
}

fn emit(state: &AppState, p: &Progress) {
    if let Ok(mut map) = running().lock() {
        if let Some(slot) = map.get_mut(&p.id) {
            *slot = p.clone();
        }
    }
    let _ = state.app.emit("album-download", p);
}

async fn run(state: &Arc<AppState>, req: AlbumRequest) -> Progress {
    let total = req.items.len();
    let mut p = Progress {
        id: req.id.clone(),
        done: 0,
        failed: 0,
        total,
        current: None,
        finished: false,
        local_id: None,
        folder: None,
    };

    let album_dir = match album_dir(state, &req.artist, &req.title) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "album download: no folder");
            p.failed = total;
            p.finished = true;
            return p;
        }
    };
    p.folder = Some(album_dir.to_string_lossy().to_string());

    // Watch the root folder (once) so the Local tab lists what we write, and let the webview read
    // its artwork over the asset protocol.
    if let Some(root) = album_dir.parent().and_then(Path::parent) {
        crate::local::add_folder(&state.db, root.to_string_lossy().to_string());
        crate::local::allow_music_paths(&state.app, &state.db);
    }

    let cover_bytes = match req.thumbnail.as_deref() {
        Some(url) => fetch_all(&crate::media::cover_url(url)).await.ok(),
        None => None,
    };
    let cover_path = album_dir.join("cover.jpg");
    let cover = match &cover_bytes {
        Some(b) if std::fs::write(&cover_path, b).is_ok() => {
            Some(cover_path.to_string_lossy().to_string())
        }
        _ => None,
    };

    let width = total.to_string().len().max(2);
    for (i, item) in req.items.iter().enumerate() {
        let track_no = (i + 1) as i64;
        p.current = Some(item.title.clone());
        emit(state, &p);

        let stem = format!("{:0width$} {}", track_no, safe_name(&item.title), width = width);
        match download_track(state, item, &album_dir, &stem).await {
            Ok((path, is_mp4)) => {
                let duration_secs =
                    crate::state::parse_duration_ms(item.duration.as_deref()) / 1000;
                if is_mp4 {
                    let _ = write_tags(&path, item, &req, track_no, cover_bytes.as_deref());
                }
                crate::local::register_download(
                    &state.db,
                    &crate::local::DownloadedTrack {
                        path: &path,
                        title: &item.title,
                        artist: &item.artists,
                        album: &req.title,
                        album_artist: &req.artist,
                        track_no,
                        duration_secs,
                        cover: cover.clone(),
                    },
                );
                p.done += 1;
            }
            Err(e) => {
                tracing::warn!(video_id = %item.video_id, error = %e, "album download: track failed");
                p.failed += 1;
            }
        }
    }

    p.current = None;
    p.finished = true;
    if p.done > 0 {
        p.local_id = Some(crate::local::downloaded_album_id(&req.title, &req.artist));
        // The Local tab refreshes on this.
        let _ = state.app.emit("local-changed", serde_json::json!({ "removed": [] }));
    }
    p
}

/// `<Music>/LiMusic/<artist>/<album>`, created.
fn album_dir(state: &AppState, artist: &str, album: &str) -> Result<PathBuf, String> {
    let music = state
        .app
        .path()
        .audio_dir()
        .or_else(|_| state.app.path().home_dir().map(|h| h.join("Music")))
        .map_err(|e| e.to_string())?;
    let dir = music.join(DOWNLOAD_DIR).join(safe_name(artist)).join(safe_name(album));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Resolve and fetch one track. Returns the final path and whether it is MP4 (taggable).
async fn download_track(
    state: &AppState,
    item: &SongItem,
    dir: &Path,
    stem: &str,
) -> Result<(PathBuf, bool), String> {
    // Already there as .m4a from an earlier run: keep it. An older .webm is fetched again as AAC.
    let existing = dir.join(format!("{stem}.m4a"));
    if existing.exists() {
        return Ok((existing, true));
    }
    let old_webm = dir.join(format!("{stem}.webm"));

    // AAC where YouTube has it, so the file is a real .m4a that takes tags.
    let data = state
        .resolve_for_download(&item.video_id, item.is_upload)
        .await
        .map_err(|e| e.to_string())?;
    if data.live {
        return Err("live stream, nothing to download".into());
    }

    let part = dir.join(format!("{stem}.part"));
    let result = fetch_ranged(&data.stream_url, &data.headers, &part).await;
    let content_type = match result {
        Ok(ct) => ct,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    // The resolver's last resort on some networks is an HLS playlist (#802), which is a list of
    // segments, not a file.
    if content_type.as_deref().is_some_and(|c| c.contains("mpegurl")) {
        let _ = std::fs::remove_file(&part);
        return Err("only a segmented stream was available".into());
    }
    let is_mp4 = content_type.as_deref().is_some_and(|c| c.contains("mp4"))
        || matches!(data.itag, 139 | 140 | 141 | 256 | 258);
    let final_path = dir.join(format!("{stem}.{}", if is_mp4 { "m4a" } else { "webm" }));
    std::fs::rename(&part, &final_path).map_err(|e| e.to_string())?;
    if is_mp4 && old_webm.exists() && std::fs::remove_file(&old_webm).is_ok() {
        state.db.delete_local_tracks(&[old_webm.to_string_lossy().to_string()]);
    }
    Ok((final_path, is_mp4))
}

/// Fetch `url` into `out` in bounded range requests. Returns the upstream content type.
async fn fetch_ranged(
    url: &str,
    headers: &HashMap<String, String>,
    out: &Path,
) -> Result<Option<String>, String> {
    let mut file = std::fs::File::create(out).map_err(|e| e.to_string())?;
    let mut pos: u64 = 0;
    let mut total: Option<u64> = None;
    let mut content_type = None;
    loop {
        let end = match total {
            Some(0) => break,
            Some(t) => (pos + CHUNK - 1).min(t - 1),
            None => pos + CHUNK - 1,
        };
        let mut req = crate::http::client()
            .get(url)
            .header("Range", format!("bytes={pos}-{end}"))
            .header("Accept-Encoding", "identity");
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(format!("upstream answered {status}"));
        }
        if total.is_none() {
            total = resp
                .headers()
                .get("Content-Range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit_once('/'))
                .and_then(|(_, t)| t.trim().parse().ok());
            content_type =
                resp.headers().get("Content-Type").and_then(|v| v.to_str().ok()).map(str::to_owned);
        }
        let body = resp.bytes().await.map_err(|e| e.to_string())?;
        if body.is_empty() {
            break;
        }
        file.write_all(&body).map_err(|e| e.to_string())?;
        pos += body.len() as u64;
        match total {
            Some(t) if pos >= t => break,
            Some(_) => {}
            // No length advertised: a short piece means the end.
            None if (body.len() as u64) < CHUNK => break,
            None => {}
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    if pos == 0 {
        return Err("empty download".into());
    }
    Ok(content_type)
}

async fn fetch_all(url: &str) -> Result<Vec<u8>, String> {
    let resp = crate::http::client().get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("cover answered {}", resp.status()));
    }
    Ok(resp.bytes().await.map_err(|e| e.to_string())?.to_vec())
}

/// Embed title, artist, album, track number, year and cover into an MP4 file.
fn write_tags(
    path: &Path,
    item: &SongItem,
    req: &AlbumRequest,
    track_no: i64,
    cover: Option<&[u8]>,
) -> Result<(), String> {
    use lofty::config::WriteOptions;
    use lofty::file::TaggedFileExt;
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::tag::{Accessor, ItemKey, Tag, TagExt};

    let tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = Tag::new(tagged.primary_tag_type());
    tag.set_title(item.title.clone());
    tag.set_artist(item.artists.clone());
    tag.set_album(req.title.clone());
    tag.insert_text(ItemKey::AlbumArtist, req.artist.clone());
    tag.set_track(track_no as u32);
    tag.set_track_total(req.items.len() as u32);
    if let Some(y) = req.year.as_deref().or(item.year.as_deref()) {
        tag.insert_text(ItemKey::Year, y.to_owned());
    }
    if let Some(bytes) = cover {
        tag.push_picture(Picture::new_unchecked(
            PictureType::CoverFront,
            Some(MimeType::Jpeg),
            None,
            bytes.to_vec(),
        ));
    }
    tag.save_to_path(path, WriteOptions::default()).map_err(|e| e.to_string())
}

/// A file or folder name that's legal on Windows, macOS and Linux.
fn safe_name(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows drops trailing dots and spaces, which would make the path we keep wrong.
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    let s = s.trim().to_string();
    let mut s: String = s.chars().take(120).collect();
    if s.is_empty() {
        s = "Unknown".into();
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(&s)) {
        s.push('_');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn names_are_safe_everywhere() {
        assert_eq!(safe_name("AC/DC: Live?"), "AC_DC_ Live_");
        assert_eq!(safe_name("Hello. "), "Hello");
        assert_eq!(safe_name("con"), "con_");
        assert_eq!(safe_name("   "), "Unknown");
    }
}
