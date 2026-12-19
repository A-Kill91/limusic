//! Album downloads: keep an album's tracks on disk so it plays with no connection.
//!
//! A downloaded album stays an ordinary YouTube album: same page, same ids, same place in the
//! Albums tab. The only difference is underneath. Each track's audio sits in the app's own data
//! folder as `downloads/<videoId>.<ext>`, saved exactly as YouTube streams it (usually Opus in
//! WebM), and `AppState::resolve` plays that file instead of going to the network. The album page
//! itself is kept next to it (`downloads/albums/<browseId>.json`), so it still opens offline.
//!
//! Fetching uses the same resolver as playback and the same bounded range requests as the audio
//! proxy (an open-ended GET is throttled to roughly realtime, see audioproxy.rs).

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use innertube::SongItem;
use serde::Serialize;
use tauri::{Emitter, Manager};

use crate::state::AppState;

/// Same piece size as the audio proxy: big enough to amortise a request, small enough to dodge
/// the throttle on open-ended reads.
const CHUNK: u64 = 4 * 1024 * 1024;

/// What a downloaded track's file may end in, in the order they are looked for.
const EXTS: [&str; 3] = ["webm", "m4a", "audio"];

/// What the album page shows, and what `album-download` events carry.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    /// The album's browseId.
    pub id: String,
    pub done: usize,
    pub failed: usize,
    pub total: usize,
    /// Title of the track being fetched now, `None` when nothing is running.
    pub current: Option<String>,
    pub finished: bool,
    /// Bytes on disk for this album, once finished.
    pub bytes: u64,
}

fn running() -> &'static Mutex<HashMap<String, Progress>> {
    static RUNNING: OnceLock<Mutex<HashMap<String, Progress>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

fn root(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|d| d.join("downloads"))
}

/// Only ids made of YouTube's id alphabet ever become file names.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The downloaded file for `video_id`, if there is one.
pub fn offline_path(app: &tauri::AppHandle, video_id: &str) -> Option<PathBuf> {
    if !safe_id(video_id) {
        return None;
    }
    let dir = root(app)?;
    EXTS.iter().map(|ext| dir.join(format!("{video_id}.{ext}"))).find(|p| p.is_file())
}

fn album_file(app: &tauri::AppHandle, id: &str) -> Option<PathBuf> {
    safe_id(id).then(|| root(app).map(|d| d.join("albums").join(format!("{id}.json"))))?
}

/// The album page saved when it was downloaded, for opening it offline.
pub fn saved_album(app: &tauri::AppHandle, id: &str) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(album_file(app, id)?).ok()?;
    serde_json::from_str(&raw).ok()
}

fn saved_video_ids(page: &serde_json::Value) -> Vec<String> {
    page.get("items")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i.get("video_id").and_then(|v| v.as_str()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Where album `id` stands: running, downloaded (`finished`), or `None` for never downloaded.
pub fn status(app: &tauri::AppHandle, id: &str) -> Option<Progress> {
    if let Some(p) = running().lock().ok().and_then(|m| m.get(id).cloned()) {
        return Some(p);
    }
    let page = saved_album(app, id)?;
    let ids = saved_video_ids(&page);
    let files: Vec<PathBuf> = ids.iter().filter_map(|v| offline_path(app, v)).collect();
    Some(Progress {
        id: id.to_owned(),
        done: files.len(),
        failed: ids.len() - files.len(),
        total: ids.len(),
        current: None,
        finished: true,
        bytes: files.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum(),
    })
}

/// Delete album `id`'s files and its saved page. A track another downloaded album also holds is
/// kept for that album.
pub fn remove(app: &tauri::AppHandle, id: &str) -> Result<(), String> {
    if running().lock().map_err(|e| e.to_string())?.contains_key(id) {
        return Err("Wait for the download to finish first".into());
    }
    let Some(file) = album_file(app, id) else { return Ok(()) };
    let Some(page) = saved_album(app, id) else { return Ok(()) };
    let mut keep = album_held_ids(app, Some(&file));
    keep.extend(saved_songs(app).into_iter().map(|s| s.video_id));
    for vid in saved_video_ids(&page) {
        if keep.contains(&vid) {
            continue;
        }
        if let Some(p) = offline_path(app, &vid) {
            let _ = std::fs::remove_file(p);
        }
    }
    if let Some(cover) = cover_file(app, id) {
        let _ = std::fs::remove_file(cover);
    }
    std::fs::remove_file(&file).map_err(|e| e.to_string())
}

/// Every track a downloaded album holds, leaving out the album saved at `except`.
fn album_held_ids(app: &tauri::AppHandle, except: Option<&Path>) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Some(dir) = root(app).map(|d| d.join("albums")) else { return ids };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if Some(entry.path().as_path()) == except {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(entry.path()) {
            if let Ok(page) = serde_json::from_str::<serde_json::Value>(&raw) {
                ids.extend(saved_video_ids(&page));
            }
        }
    }
    ids
}

// --- single songs ---------------------------------------------------------------------------
//
// A song downloaded on its own sits in the same folder as album tracks, keyed the same way, so
// playback treats it the same: `resolve` finds the file wherever the song is played from. The
// list of them (`songs.json`) is what Library ▸ Songs shows when YouTube can't be reached, and
// what keeps an album's removal from deleting a song that was also downloaded by itself.

/// Serializes writes to `songs.json`.
fn songs_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(Default::default)
}

/// Songs being fetched right now, so a second click doesn't start a second fetch.
fn songs_running() -> &'static Mutex<HashSet<String>> {
    static RUNNING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

fn songs_file(app: &tauri::AppHandle) -> Option<PathBuf> {
    root(app).map(|d| d.join("songs.json"))
}

/// The songs downloaded on their own, newest first.
pub fn saved_songs(app: &tauri::AppHandle) -> Vec<SongItem> {
    songs_file(app)
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_songs(app: &tauri::AppHandle, songs: &[SongItem]) -> Result<(), String> {
    let file = songs_file(app).ok_or("no data folder")?;
    let json = serde_json::to_string(songs).map_err(|e| e.to_string())?;
    std::fs::write(file, json).map_err(|e| e.to_string())
}

/// What `song-download` events carry.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SongProgress {
    pub video_id: String,
    pub title: String,
    pub finished: bool,
    pub ok: bool,
    pub error: Option<String>,
}

/// Start downloading one song in the background. Progress arrives as `song-download` events.
pub fn start_song(state: Arc<AppState>, item: SongItem) -> Result<(), String> {
    if !safe_id(&item.video_id) {
        return Err("This song can't be downloaded".into());
    }
    if !songs_running().lock().map_err(|e| e.to_string())?.insert(item.video_id.clone()) {
        return Err("This song is already downloading".into());
    }
    tauri::async_runtime::spawn(async move {
        let result = song_run(&state, &item).await;
        if let Ok(mut set) = songs_running().lock() {
            set.remove(&item.video_id);
        }
        if let Err(e) = &result {
            tracing::warn!(video_id = %item.video_id, error = %e, "song download failed");
        }
        let _ = state.app.emit(
            "song-download",
            SongProgress {
                video_id: item.video_id.clone(),
                title: item.title.clone(),
                finished: true,
                ok: result.is_ok(),
                error: result.err(),
            },
        );
    });
    Ok(())
}

async fn song_run(state: &Arc<AppState>, item: &SongItem) -> Result<(), String> {
    let dir = root(&state.app).ok_or("no data folder")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    download_track(state, item, &dir).await?;
    // Its artwork, kept under the song's own id. Best effort: the song plays without it.
    if let (Some(url), Some(file)) =
        (item.thumbnail.as_deref(), cover_file(&state.app, &item.video_id))
    {
        if !file.is_file() {
            if let Ok(bytes) = fetch_all(&crate::media::cover_url(url)).await {
                if std::fs::create_dir_all(dir.join("covers")).is_ok() {
                    let _ = std::fs::write(&file, bytes);
                    let _ =
                        state.app.asset_protocol_scope().allow_directory(dir.join("covers"), false);
                }
            }
        }
    }
    let _guard = songs_lock().lock().map_err(|e| e.to_string())?;
    let mut songs = saved_songs(&state.app);
    songs.retain(|s| s.video_id != item.video_id);
    songs.insert(0, item.clone());
    write_songs(&state.app, &songs)
}

/// Forget a song downloaded on its own, and delete its file unless a downloaded album holds it.
pub fn remove_song(app: &tauri::AppHandle, video_id: &str) -> Result<(), String> {
    let _guard = songs_lock().lock().map_err(|e| e.to_string())?;
    let mut songs = saved_songs(app);
    songs.retain(|s| s.video_id != video_id);
    write_songs(app, &songs)?;
    if let Some(cover) = cover_file(app, video_id) {
        let _ = std::fs::remove_file(cover);
    }
    if !album_held_ids(app, None).contains(video_id) {
        if let Some(p) = offline_path(app, video_id) {
            std::fs::remove_file(p).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Every song on disk, whether downloaded alone or with an album: what the UI marks as downloaded.
pub fn downloaded_ids(app: &tauri::AppHandle) -> Vec<String> {
    let Some(dir) = root(app) else { return Vec::new() };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let ext = path.extension()?.to_str()?;
            if !EXTS.contains(&ext) {
                return None;
            }
            path.file_stem()?.to_str().filter(|s| safe_id(s)).map(str::to_owned)
        })
        .collect()
}

/// Everything playable offline as one list: songs downloaded alone first, then album tracks.
pub fn offline_songs(app: &tauri::AppHandle) -> Vec<SongItem> {
    let mut seen = HashSet::new();
    let mut out: Vec<SongItem> = Vec::new();
    let singles = saved_songs(app);
    let albums = root(app)
        .map(|d| d.join("albums"))
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .flat_map(|page| {
            page.get("items")
                .cloned()
                .and_then(|v| serde_json::from_value::<Vec<SongItem>>(v).ok())
                .unwrap_or_default()
        });
    for song in singles.into_iter().chain(albums) {
        if offline_path(app, &song.video_id).is_some() && seen.insert(song.video_id.clone()) {
            out.push(song);
        }
    }
    out
}

fn cover_file(app: &tauri::AppHandle, id: &str) -> Option<PathBuf> {
    safe_id(id).then(|| root(app).map(|d| d.join("covers").join(format!("{id}.jpg"))))?
}

/// An image URL with its size suffix dropped (`…=w120-h120-l90-rj` → `…`), so every size the UI
/// asks for maps to one saved file. `thumb.ts` cuts URLs the same way.
fn cover_key(url: &str) -> &str {
    url.split('=').next().unwrap_or(url)
}

/// One saved cover: which online image it stands in for, and the file on disk.
#[derive(Debug, Clone, Serialize)]
pub struct OfflineCover {
    pub key: String,
    pub path: String,
}

/// Every downloaded album's cover, keyed by the online image it replaces: the album's own artwork,
/// and its tracks' (usually the same picture). The UI shows these instead of the online images,
/// which is what keeps the artwork up with no connection. Also lets the webview read the folder.
pub fn offline_covers(app: &tauri::AppHandle) -> Vec<OfflineCover> {
    let Some(dir) = root(app) else { return Vec::new() };
    let _ = app.asset_protocol_scope().allow_directory(dir.join("covers"), false);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir.join("albums")).into_iter().flatten().flatten() {
        let path = entry.path();
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let Some(cover) = cover_file(app, id).filter(|c| c.is_file()) else { continue };
        let Some(page) = saved_album(app, id) else { continue };
        let cover = cover.to_string_lossy().to_string();
        let mut keys: std::collections::HashSet<String> = Default::default();
        let thumbs = std::iter::once(page.get("thumbnail")).chain(
            page.get("items")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .map(|i| i.get("thumbnail")),
        );
        for t in thumbs.flatten().filter_map(|v| v.as_str()) {
            if keys.insert(cover_key(t).to_owned()) {
                out.push(OfflineCover { key: cover_key(t).to_owned(), path: cover.clone() });
            }
        }
    }
    // Songs downloaded on their own, each under its own id.
    for song in saved_songs(app) {
        let (Some(url), Some(cover)) =
            (song.thumbnail.as_deref(), cover_file(app, &song.video_id).filter(|c| c.is_file()))
        else {
            continue;
        };
        out.push(OfflineCover {
            key: cover_key(url).to_owned(),
            path: cover.to_string_lossy().to_string(),
        });
    }
    out
}

async fn fetch_all(url: &str) -> Result<Vec<u8>, String> {
    let resp = crate::http::client().get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("cover answered {}", resp.status()));
    }
    Ok(resp.bytes().await.map_err(|e| e.to_string())?.to_vec())
}

/// Start downloading album `id` in the background. `page` is its album page as the UI gets it,
/// saved for offline use. `Err` only when this album is already downloading.
pub fn start(
    state: Arc<AppState>,
    id: String,
    items: Vec<SongItem>,
    page: serde_json::Value,
) -> Result<(), String> {
    if !safe_id(&id) {
        return Err("This album can't be downloaded".into());
    }
    {
        let mut map = running().lock().map_err(|e| e.to_string())?;
        if map.contains_key(&id) {
            return Err("This album is already downloading".into());
        }
        map.insert(
            id.clone(),
            Progress {
                id: id.clone(),
                done: 0,
                failed: 0,
                total: items.len(),
                current: None,
                finished: false,
                bytes: 0,
            },
        );
    }
    tauri::async_runtime::spawn(async move {
        let last = run(&state, &id, &items, &page).await;
        if let Ok(mut map) = running().lock() {
            map.remove(&id);
        }
        let _ = state.app.emit("album-download", &last);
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

async fn run(
    state: &Arc<AppState>,
    id: &str,
    items: &[SongItem],
    page: &serde_json::Value,
) -> Progress {
    let mut p = Progress {
        id: id.to_owned(),
        done: 0,
        failed: 0,
        total: items.len(),
        current: None,
        finished: false,
        bytes: 0,
    };
    let (Some(dir), Some(page_file)) = (root(&state.app), album_file(&state.app, id)) else {
        p.failed = p.total;
        p.finished = true;
        return p;
    };
    if let Err(e) = std::fs::create_dir_all(dir.join("albums")) {
        tracing::warn!(error = %e, "album download: no folder");
        p.failed = p.total;
        p.finished = true;
        return p;
    }
    // Saved first, so the page opens offline even if the download is interrupted part-way.
    if let Ok(json) = serde_json::to_string(page) {
        let _ = std::fs::write(&page_file, json);
    }
    // The cover, at a size big enough for the album page and the player.
    let thumb = page.get("thumbnail").and_then(|v| v.as_str());
    if let (Some(url), Some(file)) = (thumb, cover_file(&state.app, id)) {
        let saved = match fetch_all(&crate::media::cover_url(url)).await {
            Ok(bytes) => std::fs::create_dir_all(dir.join("covers"))
                .and_then(|_| std::fs::write(&file, bytes))
                .is_ok(),
            Err(e) => {
                tracing::warn!(error = %e, "album download: no cover");
                false
            }
        };
        if saved {
            let _ = state.app.asset_protocol_scope().allow_directory(dir.join("covers"), false);
        }
    }

    for item in items {
        p.current = Some(item.title.clone());
        emit(state, &p);
        match download_track(state, item, &dir).await {
            Ok(()) => p.done += 1,
            Err(e) => {
                tracing::warn!(video_id = %item.video_id, error = %e, "album download: track failed");
                p.failed += 1;
            }
        }
    }
    p.current = None;
    p.finished = true;
    p.bytes = status(&state.app, id).map(|s| s.bytes).unwrap_or(0);
    p
}

async fn download_track(state: &AppState, item: &SongItem, dir: &Path) -> Result<(), String> {
    if !safe_id(&item.video_id) {
        return Err("not a YouTube track".into());
    }
    if offline_path(&state.app, &item.video_id).is_some() {
        return Ok(()); // already here, from this album or another
    }
    let duration_secs = crate::state::parse_duration_ms(item.duration.as_deref()) / 1000;
    let data = state
        .resolve(&item.video_id, item.is_upload, duration_secs)
        .await
        .map_err(|e| e.to_string())?;
    if data.live {
        return Err("live stream, nothing to download".into());
    }
    let part = dir.join(format!("{}.part", item.video_id));
    let content_type = match fetch_ranged(&data.stream_url, &data.headers, &part).await {
        Ok(ct) => ct,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    let ct = content_type.as_deref().unwrap_or("");
    if ct.contains("mpegurl") {
        let _ = std::fs::remove_file(&part);
        return Err("only a segmented stream was available".into());
    }
    let ext = if ct.contains("webm") {
        "webm"
    } else if ct.contains("mp4") {
        "m4a"
    } else {
        "audio"
    };
    std::fs::rename(&part, dir.join(format!("{}.{ext}", item.video_id))).map_err(|e| e.to_string())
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

#[cfg(test)]
mod tests {
    use super::safe_id;

    #[test]
    fn only_youtube_ids_become_file_names() {
        assert!(safe_id("dQw4w9WgXcQ"));
        assert!(safe_id("MPREb_abc-123"));
        assert!(!safe_id("../../etc"));
        assert!(!safe_id("LOCAL:C:\\x.mp3"));
        assert!(!safe_id(""));
    }
}
