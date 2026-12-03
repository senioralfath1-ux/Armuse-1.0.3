use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::stream;
use futures_util::StreamExt;
use md5::{Digest, Md5};
use regex::Regex;
use reqwest::header::RANGE;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tauri_plugin_opener::OpenerExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Notify;
use tokio_util::io::ReaderStream;

use crate::store::JsonStore;

const DEFAULT_GDRIVE_URL: &str =
    "https://drive.google.com/drive/folders/1sVsVhxeQns63ltyyBpzm4LYSj1M6s-b3?usp=sharing";
const DEFAULT_GDRIVE_ID: &str = "1sVsVhxeQns63ltyyBpzm4LYSj1M6s-b3";
const BURST_RAM_LIMIT: usize = 8 * 1024 * 1024;
const TAIL_BYTES: u64 = 512 * 1024;
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";

pub fn mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext.to_lowercase().as_str() {
        ".mp3" => Some("audio/mpeg"),
        ".flac" => Some("audio/flac"),
        ".m4a" => Some("audio/mp4"),
        ".aac" => Some("audio/aac"),
        ".ogg" | ".oga" => Some("audio/ogg"),
        ".opus" => Some("audio/ogg"),
        ".wav" => Some("audio/wav"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".png" => Some("image/png"),
        ".webp" => Some("image/webp"),
        _ => None,
    }
}

pub fn parse_range(range_hdr: Option<&str>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(raw) = range_hdr else {
        return Ok(None);
    };
    static RANGE_RE: OnceLock<Regex> = OnceLock::new();
    let re = RANGE_RE.get_or_init(|| Regex::new(r"bytes=(\d*)-(\d*)").expect("valid range regex"));
    let Some(caps) = re.captures(raw) else {
        return Ok(None);
    };
    if size == 0 {
        return Err(());
    }
    let s1 = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let s2 = caps.get(2).map(|m| m.as_str()).unwrap_or("");
    let mut start: u64 = 0;
    let mut end: u64 = size - 1;
    if s1.is_empty() && !s2.is_empty() {
        let suffix = s2.parse::<u64>().map_err(|_| ())?;
        start = size.saturating_sub(suffix);
    } else {
        if !s1.is_empty() {
            start = s1.parse::<u64>().map_err(|_| ())?;
        }
        if !s2.is_empty() {
            end = s2.parse::<u64>().map_err(|_| ())?.min(size - 1);
        }
    }
    if start > end || start >= size {
        return Err(());
    }
    Ok(Some((start, end)))
}

fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    let sizes = ["B", "KB", "MB", "GB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < sizes.len() {
        val /= 1024.0;
        idx += 1;
    }
    format!("{:.1} {}", (val * 10.0).round() / 10.0, sizes[idx])
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn parse_file_id(uri: &str) -> Option<String> {
    if uri.is_empty() {
        return None;
    }
    if let Some(rest) = uri.strip_prefix("gdrive://") {
        let id = rest.split('/').next().unwrap_or("");
        return if id.is_empty() {
            None
        } else {
            Some(id.to_string())
        };
    }
    Some(uri.to_string())
}

pub fn parse_ext(uri: &str) -> String {
    let clean = uri.split('?').next().unwrap_or("");
    Path::new(clean)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .filter(|s| s.len() > 1)
        .unwrap_or_else(|| ".flac".to_string())
}

pub fn parse_folder_id_from_url(url: &str) -> Option<String> {
    static RE1: OnceLock<Regex> = OnceLock::new();
    let re1 = RE1.get_or_init(|| Regex::new(r"folders/([a-zA-Z0-9_-]+)").expect("valid folder regex"));
    if let Some(c) = re1.captures(url) {
        return Some(c[1].to_string());
    }
    static RE2: OnceLock<Regex> = OnceLock::new();
    let re2 = RE2.get_or_init(|| Regex::new(r"id=([a-zA-Z0-9_-]+)").expect("valid id regex"));
    if let Some(c) = re2.captures(url) {
        return Some(c[1].to_string());
    }
    let trimmed = url.trim();
    static RE3: OnceLock<Regex> = OnceLock::new();
    let re3 = RE3.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_-]{20,}$").expect("valid bare id regex"));
    if re3.is_match(trimmed) {
        return Some(trimmed.to_string());
    }
    None
}

struct ChunkItem {
    start: u64,
    end: u64,
    data: Bytes,
}

struct DownloadInner {
    bytes_downloaded: u64,
    total_size: u64,
    is_ready: bool,
    is_done: bool,
    error: Option<String>,
    initial_chunks: Vec<ChunkItem>,
    tail_buffer: Option<Bytes>,
    tail_start: u64,
}

pub struct ActiveDownload {
    pub file_id: String,
    pub tmp_path: PathBuf,
    pub final_path: PathBuf,
    inner: Mutex<DownloadInner>,
    ready_notify: Notify,
    data_notify: Notify,
    tail_notify: Notify,
}

impl ActiveDownload {
    fn new(file_id: &str, ext: &str, cache_dir: &Path, known_size: u64) -> Self {
        let tail_start = if known_size > TAIL_BYTES {
            known_size - TAIL_BYTES
        } else {
            0
        };
        Self {
            file_id: file_id.to_string(),
            tmp_path: cache_dir.join(format!(".tmp_{file_id}{ext}")),
            final_path: cache_dir.join(format!("{file_id}{ext}")),
            inner: Mutex::new(DownloadInner {
                bytes_downloaded: 0,
                total_size: known_size,
                is_ready: known_size > 0,
                is_done: false,
                error: None,
                initial_chunks: Vec::new(),
                tail_buffer: None,
                tail_start,
            }),
            ready_notify: Notify::new(),
            data_notify: Notify::new(),
            tail_notify: Notify::new(),
        }
    }

    async fn wait_until_ready(&self) -> Result<(u64, u64), String> {
        loop {
            let notified = self.ready_notify.notified();
            {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(err) = &g.error {
                    return Err(err.clone());
                }
                if g.is_ready {
                    return Ok((g.total_size, g.tail_start));
                }
            }
            notified.await;
        }
    }

    async fn get_tail(&self, start: u64, end: u64) -> Option<Bytes> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            let notified = self.tail_notify.notified();
            {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(buf) = &g.tail_buffer {
                    let offset = start.saturating_sub(g.tail_start) as usize;
                    let end_off = ((end.saturating_sub(g.tail_start)) + 1) as usize;
                    let s = offset.min(buf.len());
                    let e = end_off.min(buf.len()).max(s);
                    return Some(buf.slice(s..e));
                }
                if g.error.is_some() || g.is_done || g.tail_start == 0 {
                    return None;
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    fn stream_from(self: &Arc<Self>, start: u64, max_end: u64) -> Body {
        let ad = self.clone();
        let st = stream::unfold((ad, start, max_end), |(ad, mut pos, max_end)| async move {
            loop {
                if pos > max_end {
                    return None;
                }
                let notified = ad.data_notify.notified();
                {
                    let g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(err) = &g.error {
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::Other,
                                err.clone(),
                            )),
                            (ad.clone(), max_end.saturating_add(1), max_end),
                        ));
                    }
                    // Serve from RAM chunks if available
                    let mut collected: Option<Bytes> = None;
                    for item in &g.initial_chunks {
                        if pos >= item.start && pos < item.end {
                            let s = (pos - item.start) as usize;
                            let avail = item.data.len() - s;
                            let want = ((max_end - pos) + 1).min(avail as u64) as usize;
                            collected = Some(item.data.slice(s..s + want));
                            break;
                        }
                    }
                    if let Some(chunk) = collected {
                        pos += chunk.len() as u64;
                        return Some((Ok(chunk), (ad.clone(), pos, max_end)));
                    }
                    // If pos exceeded 8MB RAM buffer while download proceeded to disk, read from disk
                    if pos < g.bytes_downloaded {
                        let p = if g.is_done && ad.final_path.exists() {
                            ad.final_path.clone()
                        } else {
                            ad.tmp_path.clone()
                        };
                        let avail = g.bytes_downloaded - pos;
                        let to_read = avail.min(64 * 1024).min(max_end - pos + 1) as usize;
                        if let Ok(mut f) = fs::File::open(&p) {
                            if f.seek(SeekFrom::Start(pos)).is_ok() {
                                let mut buf = vec![0u8; to_read];
                                if let Ok(n) = f.read(&mut buf) {
                                    if n > 0 {
                                        buf.truncate(n);
                                        pos += n as u64;
                                        return Some((
                                            Ok(Bytes::from(buf)),
                                            (ad.clone(), pos, max_end),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    if g.is_done {
                        return None;
                    }
                }
                notified.await;
            }
        });
        Body::from_stream(st)
    }
}

#[derive(Clone)]
pub struct GdriveManager {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub covers_dir: PathBuf,
    pub catalog_file: PathBuf,
    pub index_file: PathBuf,
    settings: JsonStore,
    stats: JsonStore,
    library: JsonStore,
    known_sizes: Arc<RwLock<HashMap<String, u64>>>,
    active_downloads: Arc<RwLock<HashMap<String, Arc<ActiveDownload>>>>,
    client: reqwest::Client,
}

impl GdriveManager {
    pub fn new(
        data_dir: PathBuf,
        settings: JsonStore,
        stats: JsonStore,
        library: JsonStore,
    ) -> Self {
        let cache_dir = data_dir.join("gdrive-cache");
        let covers_dir = data_dir.join("gdrive-covers");
        let catalog_file = data_dir.join("gdrive-catalog.json");
        let index_file = data_dir.join("gdrive-cache-index.json");

        let _ = fs::create_dir_all(&cache_dir);
        let _ = fs::create_dir_all(&covers_dir);
        if !index_file.exists() {
            let _ = fs::write(&index_file, r#"{"accessed":{}}"#);
        }

        let mut sizes = HashMap::new();
        let lib_val = library.read();
        if let Some(tracks) = lib_val.get("tracks").and_then(|v| v.as_object()) {
            for t in tracks.values() {
                let fid = t
                    .get("gdriveId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        t.get("path")
                            .and_then(|v| v.as_str())
                            .and_then(parse_file_id)
                    });
                let sz = t.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                if let Some(id) = fid {
                    if sz > 0 {
                        sizes.insert(id, sz);
                    }
                }
            }
        }

        let client = reqwest::Client::builder()
            .user_agent(UA)
            .pool_max_idle_per_host(16)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            data_dir,
            cache_dir,
            covers_dir,
            catalog_file,
            index_file,
            settings,
            stats,
            library,
            known_sizes: Arc::new(RwLock::new(sizes)),
            active_downloads: Arc::new(RwLock::new(HashMap::new())),
            client,
        }
    }

    fn get_cache_index(&self) -> Value {
        fs::read_to_string(&self.index_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({ "accessed": {} }))
    }

    fn save_cache_index(&self, idx: &Value) {
        if let Ok(s) = serde_json::to_string_pretty(idx) {
            let _ = fs::write(&self.index_file, s);
        }
    }

    fn touch_cache(&self, file_id: &str) {
        let mut idx = self.get_cache_index();
        if let Some(acc) = idx.get_mut("accessed").and_then(|v| v.as_object_mut()) {
            acc.insert(file_id.to_string(), json!(now_ms()));
        }
        self.save_cache_index(&idx);
    }

    pub fn get_cached_path(&self, file_id: &str) -> Option<PathBuf> {
        if file_id.is_empty() {
            return None;
        }
        let entries = fs::read_dir(&self.cache_dir).ok()?;
        let prefix = format!("{file_id}.");
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with(".tmp_") {
                continue;
            }
            if s == file_id || s.starts_with(&prefix) {
                let p = entry.path();
                if fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false) {
                    return Some(p);
                }
            }
        }
        None
    }

    pub fn get_folder_urls(&self) -> Vec<String> {
        let s = self.settings.read();
        if let Some(arr) = s.get("gdriveFolderUrls").and_then(|v| v.as_array()) {
            let list: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(|x| x.to_string()))
                .filter(|x| !x.is_empty())
                .collect();
            if !list.is_empty() {
                return list;
            }
        }
        if let Some(u) = s.get("gdriveFolderUrl").and_then(|v| v.as_str()) {
            if !u.is_empty() {
                return vec![u.to_string()];
            }
        }
        vec![DEFAULT_GDRIVE_URL.to_string()]
    }

    pub fn get_max_cache_limit(&self) -> usize {
        self.settings
            .read()
            .get("gdriveMaxCache")
            .and_then(|v| v.as_u64())
            .filter(|&n| n > 0)
            .map(|n| n as usize)
            .unwrap_or(50)
    }

    pub fn get_stats(&self) -> Value {
        let mut cached_count = 0usize;
        let mut cache_bytes = 0u64;
        if let Ok(entries) = fs::read_dir(&self.cache_dir) {
            for e in entries.flatten() {
                let name = e.file_name();
                if name.to_string_lossy().starts_with(".tmp_") {
                    continue;
                }
                if let Ok(m) = e.metadata() {
                    if m.is_file() {
                        cached_count += 1;
                        cache_bytes += m.len();
                    }
                }
            }
        }

        let mut total_catalog_tracks = 0usize;
        let mut total_covers = 0usize;
        if let Ok(raw) = fs::read_to_string(&self.catalog_file) {
            if let Ok(cat) = serde_json::from_str::<Value>(&raw) {
                total_catalog_tracks = cat
                    .get("tracks")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                total_covers = cat
                    .get("covers")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
            }
        }
        if let Ok(entries) = fs::read_dir(&self.covers_dir) {
            let count = entries.count();
            if count > total_covers {
                total_covers = count;
            }
        }

        let folder_urls = self.get_folder_urls();
        let max_cache = self.get_max_cache_limit();

        json!({
            "enabled": true,
            "folderUrl": folder_urls.first().cloned().unwrap_or_default(),
            "folderUrls": folder_urls,
            "cachedCount": cached_count,
            "maxCache": max_cache,
            "cacheBytes": cache_bytes,
            "cacheSizeFormatted": format_bytes(cache_bytes),
            "totalCatalogTracks": total_catalog_tracks,
            "totalCovers": total_covers,
            "cacheDir": self.cache_dir.to_string_lossy().to_string(),
            "coversDir": self.covers_dir.to_string_lossy().to_string()
        })
    }

    pub fn evict_if_needed(&self, max: Option<usize>) {
        let max_limit = max.unwrap_or_else(|| self.get_max_cache_limit());
        let Ok(entries) = fs::read_dir(&self.cache_dir) else {
            return;
        };
        let files: Vec<(String, PathBuf, u64)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with(".tmp_") {
                    return None;
                }
                let mtime = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                Some((name, e.path(), mtime))
            })
            .collect();

        if files.len() <= max_limit {
            return;
        }

        let mut idx = self.get_cache_index();
        let stats_val = self.stats.read();
        let st_tracks = stats_val
            .get("tracks")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();

        let mut max_play_count: u64 = 0;
        let mut max_last_play: u64 = 0;
        for ts in st_tracks.values() {
            let c = ts.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
            let l = ts.get("last").and_then(|v| v.as_u64()).unwrap_or(0);
            if c > 0 {
                max_play_count = max_play_count.max(c);
                max_last_play = max_last_play.max(l);
            }
        }

        let mut scored: Vec<(String, PathBuf, u64)> = files
            .into_iter()
            .map(|(f, p, mtime)| {
                let file_id = f.split('.').next().unwrap_or("");
                let access_time = idx
                    .get("accessed")
                    .and_then(|a| a.get(file_id))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(mtime);
                let last_play = access_time.max(max_last_play);
                let score = max_play_count.saturating_mul(86_400_000).saturating_add(last_play);
                (f, p, score)
            })
            .collect();
        scored.sort_by_key(|x| x.2);

        let remove_n = scored.len() - max_limit;
        for (f, p, _) in scored.into_iter().take(remove_n) {
            let _ = fs::remove_file(p);
            let fid = f.split('.').next().unwrap_or("");
            if let Some(acc) = idx.get_mut("accessed").and_then(|v| v.as_object_mut()) {
                acc.remove(fid);
            }
        }
        self.save_cache_index(&idx);
    }

    pub fn clear_cache(&self) -> Value {
        if let Ok(entries) = fs::read_dir(&self.cache_dir) {
            for e in entries.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
        self.save_cache_index(&json!({ "accessed": {} }));
        json!({ "ok": true })
    }

    pub fn open_folder(&self, app: &AppHandle, folder_type: &str) {
        let target = if folder_type == "covers" {
            &self.covers_dir
        } else {
            &self.cache_dir
        };
        let _ = app
            .opener()
            .open_path(target.to_string_lossy().to_string(), None::<&str>);
    }

    fn get_or_create_active_download(&self, file_id: &str, ext: &str) -> Arc<ActiveDownload> {
        {
            let guard = self.active_downloads.read().unwrap_or_else(|e| e.into_inner());
            if let Some(ad) = guard.get(file_id) {
                return ad.clone();
            }
        }
        let known_size = self
            .known_sizes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(file_id)
            .copied()
            .unwrap_or(0);
        let ad = Arc::new(ActiveDownload::new(
            file_id,
            ext,
            &self.cache_dir,
            known_size,
        ));
        let start_new = {
            let mut guard = self.active_downloads.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(file_id) {
                return existing.clone();
            }
            guard.insert(file_id.to_string(), ad.clone());
            true
        };
        if start_new {
            let mgr = self.clone();
            let ad_c = ad.clone();
            let ext_s = ext.to_string();
            tauri::async_runtime::spawn(async move {
                mgr.run_download_task(ad_c, &ext_s).await;
            });
        }
        ad
    }

    async fn run_download_task(&self, ad: Arc<ActiveDownload>, ext: &str) {
        let stream_url = format!(
            "https://drive.usercontent.google.com/download?id={}&export=download",
            ad.file_id
        );
        let needs_tail = matches!(ext, ".wav" | ".m4a" | ".aac");

        let initial_tail_start = ad.inner.lock().unwrap_or_else(|e| e.into_inner()).tail_start;
        let initial_total = ad.inner.lock().unwrap_or_else(|e| e.into_inner()).total_size;
        if needs_tail && initial_total > TAIL_BYTES && initial_tail_start > 0 {
            let client = self.client.clone();
            let url_c = stream_url.clone();
            let ad_c = ad.clone();
            tauri::async_runtime::spawn(async move {
                let bytes = fetch_tail_bytes(&client, &url_c, initial_tail_start, initial_total - 1).await;
                {
                    let mut g = ad_c.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.tail_buffer = Some(bytes);
                }
                ad_c.tail_notify.notify_waiters();
            });
        }

        let res = match self
            .client
            .get(&stream_url)
            .header(RANGE, "bytes=0-")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                self.fail_download(&ad, e.to_string());
                return;
            }
        };

        let status = res.status().as_u16();
        if status != 200 && status != 206 {
            self.fail_download(&ad, format!("Google Drive returned HTTP {status}"));
            return;
        }

        let mut total: u64 = res
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if let Some(cr) = res
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(idx) = cr.rfind('/') {
                if let Ok(t) = cr[idx + 1..].parse::<u64>() {
                    total = t;
                }
            }
        }

        let spawn_late_tail = {
            let mut g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
            if total > 0 {
                g.total_size = total;
            }
            g.is_ready = true;
            let need_late = needs_tail && g.tail_buffer.is_none() && total > TAIL_BYTES && g.tail_start == 0;
            if need_late {
                g.tail_start = total - TAIL_BYTES;
            }
            (need_late, g.tail_start)
        };
        ad.ready_notify.notify_waiters();

        if spawn_late_tail.0 {
            let client = self.client.clone();
            let url_c = stream_url.clone();
            let ad_c = ad.clone();
            let ts = spawn_late_tail.1;
            tauri::async_runtime::spawn(async move {
                let bytes = fetch_tail_bytes(&client, &url_c, ts, total - 1).await;
                {
                    let mut g = ad_c.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.tail_buffer = Some(bytes);
                }
                ad_c.tail_notify.notify_waiters();
            });
        }

        let Ok(mut writer) = tokio::fs::File::create(&ad.tmp_path).await else {
            self.fail_download(&ad, "Tidak dapat membuat file cache temporer".to_string());
            return;
        };

        let mut byte_stream = res.bytes_stream();
        while let Some(item) = byte_stream.next().await {
            match item {
                Ok(chunk) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    use tokio::io::AsyncWriteExt;
                    if writer.write_all(&chunk).await.is_err() {
                        self.fail_download(&ad, "Gagal menulis cache".to_string());
                        return;
                    }
                    {
                        let mut g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let prev = g.bytes_downloaded;
                        let new_total = prev + chunk.len() as u64;
                        g.bytes_downloaded = new_total;
                        if new_total <= BURST_RAM_LIMIT as u64 {
                            g.initial_chunks.push(ChunkItem {
                                start: prev,
                                end: new_total,
                                data: chunk,
                            });
                        }
                    }
                    ad.data_notify.notify_waiters();
                }
                Err(e) => {
                    self.fail_download(&ad, e.to_string());
                    return;
                }
            }
        }

        {
            use tokio::io::AsyncWriteExt;
            let _ = writer.flush().await;
        }
        drop(writer);

        if fs::metadata(&ad.tmp_path).map(|m| m.len() > 0).unwrap_or(false) {
            if fs::rename(&ad.tmp_path, &ad.final_path).is_err() {
                let _ = fs::remove_file(&ad.final_path);
                let _ = fs::rename(&ad.tmp_path, &ad.final_path);
            }
            {
                let mut g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
                g.is_done = true;
                g.initial_chunks.clear();
                g.tail_buffer = None;
            }
            self.touch_cache(&ad.file_id);
            self.evict_if_needed(None);
        } else {
            let mut g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.is_done = true;
        }
        ad.data_notify.notify_waiters();
        self.active_downloads.write().unwrap_or_else(|e| e.into_inner()).remove(&ad.file_id);
    }

    fn fail_download(&self, ad: &Arc<ActiveDownload>, err: String) {
        {
            let mut g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.error = Some(err);
        }
        ad.ready_notify.notify_waiters();
        ad.data_notify.notify_waiters();
        self.active_downloads.write().unwrap_or_else(|e| e.into_inner()).remove(&ad.file_id);
        let _ = fs::remove_file(&ad.tmp_path);
    }

    pub fn prefetch(&self, file_id: &str, file_path: &str) {
        if file_id.is_empty() || self.get_cached_path(file_id).is_some() {
            return;
        }
        let ext = parse_ext(file_path);
        self.get_or_create_active_download(file_id, &ext);
    }

    pub fn get_track_status(&self, file_id: &str) -> Value {
        if file_id.is_empty() {
            return json!({ "cached": false, "progress": 0, "isDone": false });
        }
        if self.get_cached_path(file_id).is_some() {
            return json!({ "cached": true, "progress": 1.0, "isDone": true });
        }
        let guard = self.active_downloads.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ad) = guard.get(file_id) {
            let g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_done {
                return json!({ "cached": true, "progress": 1.0, "isDone": true });
            }
            let pct = if g.total_size > 0 {
                (g.bytes_downloaded as f64 / g.total_size as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            return json!({
                "cached": false,
                "progress": pct,
                "bytes": g.bytes_downloaded,
                "total": g.total_size,
                "isDone": false
            });
        }
        json!({ "cached": false, "progress": 0, "isDone": false })
    }

    pub async fn handle_media_request(&self, file_url: &str, range_hdr: Option<&str>) -> Response {
        let Some(file_id) = parse_file_id(file_url) else {
            return (StatusCode::NOT_FOUND, "Not found").into_response();
        };
        let ext = parse_ext(file_url);
        let needs_tail = matches!(ext.as_str(), ".wav" | ".m4a" | ".aac");
        let mime_type = mime_for_ext(&ext).unwrap_or("audio/flac");

        if let Some(cached_path) = self.get_cached_path(&file_id) {
            self.touch_cache(&file_id);
            if let Ok(resp) = serve_local_file_range(&cached_path, mime_type, range_hdr).await {
                return resp;
            }
        }

        let ad = self.get_or_create_active_download(&file_id, &ext);
        let Ok((raw_total, tail_start)) = ad.wait_until_ready().await else {
            return (StatusCode::BAD_GATEWAY, "Google Drive error").into_response();
        };

        let total_size = if raw_total > 0 { raw_total } else { 40_000_000 };
        let (start, end) = match parse_range(range_hdr, total_size) {
            Ok(Some((s, e))) => (s, e),
            Ok(None) => (0, total_size - 1),
            Err(()) => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total_size}"))
                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
            }
        };

        let len = end - start + 1;
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime_type));
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total_size}")) {
            headers.insert(header::CONTENT_RANGE, v);
        }
        if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, v);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));

        // 1. RAM burst (<= 8MB)
        if start <= BURST_RAM_LIMIT as u64 {
            let body = ad.stream_from(start, end);
            return (StatusCode::PARTIAL_CONTENT, headers, body).into_response();
        }

        // 2. Tail metadata buffer (only for formats where metadata lives at EOF)
        if needs_tail && tail_start > 0 && start >= tail_start {
            if let Some(tail_data) = ad.get_tail(start, end).await {
                if !tail_data.is_empty() && tail_data.len() as u64 == len {
                    return (StatusCode::PARTIAL_CONTENT, headers, Body::from(tail_data)).into_response();
                }
            }
        }

        // 3. Fully downloaded or already on disk
        let (is_done, bytes_dl) = {
            let g = ad.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.is_done, g.bytes_downloaded)
        };
        if is_done || ad.final_path.exists() {
            let p = if ad.final_path.exists() {
                &ad.final_path
            } else {
                &ad.tmp_path
            };
            if let Ok(resp) = serve_local_file_range(p, mime_type, Some(&format!("bytes={start}-{end}"))).await {
                return resp;
            }
        }

        if end < bytes_dl && ad.tmp_path.exists() {
            if let Ok(resp) = serve_local_file_range(
                &ad.tmp_path,
                mime_type,
                Some(&format!("bytes={start}-{end}")),
            )
            .await
            {
                return resp;
            }
        }

        // 4. Exact range proxy from Google Drive
        let stream_url = format!(
            "https://drive.usercontent.google.com/download?id={file_id}&export=download"
        );
        match self
            .client
            .get(&stream_url)
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await
        {
            Ok(gres) => {
                let status = if gres.status().as_u16() == 206 {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                };
                if let Some(cr) = gres.headers().get(reqwest::header::CONTENT_RANGE) {
                    if let Ok(hv) = HeaderValue::from_bytes(cr.as_bytes()) {
                        headers.insert(header::CONTENT_RANGE, hv);
                    }
                }
                if let Some(cl) = gres.headers().get(reqwest::header::CONTENT_LENGTH) {
                    if let Ok(hv) = HeaderValue::from_bytes(cl.as_bytes()) {
                        headers.insert(header::CONTENT_LENGTH, hv);
                    }
                }
                let s = gres
                    .bytes_stream()
                    .map(|r| r.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e)));
                (status, headers, Body::from_stream(s)).into_response()
            }
            Err(_) => (StatusCode::BAD_GATEWAY, "Range seek error").into_response(),
        }
    }

    async fn inspect_folder(&self, folder_id: &str) -> Vec<(String, String, String)> {
        let url = format!("https://drive.google.com/drive/folders/{folder_id}");
        let Ok(resp) = self.client.get(&url).send().await else {
            return Vec::new();
        };
        let Ok(html) = resp.text().await else {
            return Vec::new();
        };
        let Some(data) = extract_gdrive_ds3_data(&html) else {
            return Vec::new();
        };
        let mut files = Vec::new();
        collect_gdrive_nodes(&data, &mut files);
        files
    }

    async fn download_cover(&self, cover_id: &str, filename: &str) -> Option<String> {
        let target = self.covers_dir.join(filename);
        if fs::metadata(&target).map(|m| m.len() > 0).unwrap_or(false) {
            return Some(target.to_string_lossy().to_string());
        }
        let url = format!("https://drive.usercontent.google.com/download?id={cover_id}&export=download");
        let resp = self.client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        tokio::fs::write(&target, bytes).await.ok()?;
        Some(target.to_string_lossy().to_string())
    }

    pub async fn sync(&self, app: &AppHandle, folder_url: &str) -> Value {
        let folder_id =
            parse_folder_id_from_url(folder_url).unwrap_or_else(|| DEFAULT_GDRIVE_ID.to_string());
        let _ = app.emit(
            "gdrive:progress",
            json!({ "current": 0, "total": 100, "text": "Memulai pemindaian folder Google Drive..." }),
        );

        let mut catalog: Value = fs::read_to_string(&self.catalog_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({ "folders": {}, "tracks": [], "covers": [] }));

        let audio_exts = [".flac", ".wav", ".mp3", ".m4a", ".ogg", ".aac", ".opus"];
        let image_exts = [".jpg", ".jpeg", ".png", ".webp"];

        let root_files = self.inspect_folder(&folder_id).await;
        let mut queue: Vec<(String, String, String)> = Vec::new();

        for (id, mime, name) in root_files {
            if mime == "application/vnd.google-apps.folder" {
                queue.push((id, name, String::new()));
            } else {
                let ext = Path::new(&name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| format!(".{}", s.to_lowercase()))
                    .unwrap_or_default();
                if audio_exts.contains(&ext.as_str()) {
                    push_unique_catalog(&mut catalog, "tracks", json!({
                        "id": id,
                        "name": name,
                        "ext": ext,
                        "folderName": "",
                        "folderId": folder_id
                    }));
                } else if image_exts.contains(&ext.as_str()) || name.to_lowercase().contains("cover") {
                    push_unique_catalog(&mut catalog, "covers", json!({
                        "id": id,
                        "name": name,
                        "folderName": "",
                        "folderId": folder_id
                    }));
                }
            }
        }

        let mut scanned = 0usize;
        let total_to_scan = queue.len();
        let mut idx = 0usize;
        while idx < queue.len() {
            let (fid, fname, parent_name) = queue[idx].clone();
            idx += 1;
            let files = self.inspect_folder(&fid).await;
            if let Some(folders_map) = catalog.get_mut("folders").and_then(|v| v.as_object_mut()) {
                folders_map.insert(
                    fid.clone(),
                    json!({ "name": fname, "parent": parent_name, "filesCount": files.len() }),
                );
            }
            for (id, mime, name) in files {
                if mime == "application/vnd.google-apps.folder" {
                    queue.push((id, name, fname.clone()));
                } else {
                    let ext = Path::new(&name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|s| format!(".{}", s.to_lowercase()))
                        .unwrap_or_default();
                    let folder_disp = if parent_name.is_empty() {
                        fname.clone()
                    } else {
                        format!("{parent_name}/{fname}")
                    };
                    if audio_exts.contains(&ext.as_str()) {
                        push_unique_catalog(&mut catalog, "tracks", json!({
                            "id": id,
                            "name": name,
                            "ext": ext,
                            "folderName": folder_disp,
                            "folderId": fid
                        }));
                    } else if image_exts.contains(&ext.as_str()) || name.to_lowercase().contains("cover") {
                        push_unique_catalog(&mut catalog, "covers", json!({
                            "id": id,
                            "name": name,
                            "folderName": folder_disp,
                            "folderId": fid
                        }));
                    }
                }
            }
            scanned += 1;
            if scanned % 5 == 0 {
                let count = catalog
                    .get("tracks")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let _ = app.emit(
                    "gdrive:progress",
                    json!({
                        "current": scanned,
                        "total": total_to_scan,
                        "text": format!("Memindai {scanned}/{total_to_scan} folder ({count} lagu)...")
                    }),
                );
            }
        }

        if let Ok(s) = serde_json::to_string_pretty(&catalog) {
            let _ = fs::write(&self.catalog_file, s);
        }

        let _ = app.emit(
            "gdrive:progress",
            json!({ "current": scanned, "total": total_to_scan, "text": "Memeriksa sampul album..." }),
        );

        let covers_arr = catalog
            .get("covers")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for c in covers_arr {
            let cid = c.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let cname = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let cfid = c.get("folderId").and_then(|v| v.as_str()).unwrap_or("");
            if cid.is_empty() {
                continue;
            }
            let cext = Path::new(cname)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{s}"))
                .unwrap_or_else(|| ".jpg".to_string());
            let prefix = if !cfid.is_empty() { cfid } else { cid };
            let _ = self.download_cover(cid, &format!("{prefix}{cext}")).await;
        }

        let tracks_arr = catalog
            .get("tracks")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let tracks_count = tracks_arr.len();

        static RE_PREFIX_NUM: OnceLock<Regex> = OnceLock::new();
        let re_prefix_num = RE_PREFIX_NUM
            .get_or_init(|| Regex::new(r"^\d+[\s_-]*").expect("valid prefix regex"));
        self.library.update(|lib| {
            let Some(map) = lib.get_mut("tracks").and_then(|v| v.as_object_mut()) else {
                return;
            };
            for gt in &tracks_arr {
                let gid = gt.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let gname = gt.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if gid.is_empty() || gname.is_empty() {
                    continue;
                }
                let leaf = gname.to_lowercase();
                let mut existing_key: Option<String> = None;
                for (k, t) in map.iter() {
                    let tp = t.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let t_leaf = Path::new(tp)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_lowercase();
                    let t_gid = t.get("gdriveId").and_then(|v| v.as_str()).unwrap_or("");
                    if t_leaf == leaf || (!t_gid.is_empty() && t_gid == gid) {
                        existing_key = Some(k.clone());
                        break;
                    }
                }
                if let Some(k) = existing_key {
                    if let Some(obj) = map.get_mut(&k).and_then(|v| v.as_object_mut()) {
                        obj.insert("gdriveId".to_string(), json!(gid));
                        obj.insert("cloud".to_string(), json!(true));
                        obj.insert("path".to_string(), json!(format!("gdrive://{gid}/{gname}")));
                    }
                } else {
                    let mut md5_h = Md5::new();
                    md5_h.update(gid.as_bytes());
                    let tid = hex::encode(md5_h.finalize())[..16].to_string();
                    let ext = gt
                        .get("ext")
                        .and_then(|v| v.as_str())
                        .unwrap_or(".flac")
                        .to_lowercase();
                    let is_flac = ext == ".flac";
                    let is_wav = ext == ".wav";
                    let folder_name = gt
                        .get("folderName")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let folder_id_cov = gt
                        .get("folderId")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(gid);
                    let stem = Path::new(gname)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(gname);
                    let title = re_prefix_num.replace(stem, "").to_string();
                    let artist = if !folder_name.is_empty() {
                        folder_name.split('-').next().unwrap_or("").trim().to_string()
                    } else {
                        "Unknown Artist".to_string()
                    };
                    let album = if !folder_name.is_empty() {
                        folder_name.to_string()
                    } else {
                        "Google Drive".to_string()
                    };
                    let codec = ext.trim_start_matches('.').to_uppercase();
                    let br = if is_flac { 1412 } else { 320 };
                    let now = now_ms();
                    let cover_path = self
                        .covers_dir
                        .join(format!("{folder_id_cov}.jpg"))
                        .to_string_lossy()
                        .to_string();

                    map.insert(
                        tid.clone(),
                        json!({
                            "id": tid,
                            "path": format!("gdrive://{gid}/{gname}"),
                            "cloud": true,
                            "gdriveId": gid,
                            "size": 0,
                            "mtimeMs": now,
                            "added": now,
                            "meta": {
                                "title": title,
                                "artist": artist,
                                "album": album,
                                "year": 2024,
                                "track": 1,
                                "disc": 1,
                                "cover": cover_path
                            },
                            "duration": 0,
                            "bitrate": br,
                            "codec": codec,
                            "fmt": {
                                "codec": codec,
                                "lossless": is_flac || is_wav,
                                "sampleRate": 44100,
                                "bitDepth": 16,
                                "channels": 2,
                                "bitrate": br,
                                "vbr": false,
                                "atmos": false
                            },
                            "custom": {}
                        }),
                    );
                }
            }
        });
        self.library.flush();

        let _ = app.emit(
            "gdrive:progress",
            json!({ "current": total_to_scan, "total": total_to_scan, "text": "Sinkronisasi selesai!" }),
        );
        json!({ "ok": true, "tracksCount": tracks_count })
    }

    pub async fn sync_all(&self, app: &AppHandle, urls_opt: Option<Vec<String>>) -> Value {
        let urls = match urls_opt {
            Some(u) if !u.is_empty() => u,
            _ => self.get_folder_urls(),
        };
        let total_urls = urls.len();
        let mut max_tracks = 0usize;
        for (i, f_url) in urls.iter().enumerate() {
            let _ = app.emit(
                "gdrive:progress",
                json!({
                    "current": i + 1,
                    "total": total_urls,
                    "text": format!("Memindai folder cloud ({}/{total_urls})...", i + 1)
                }),
            );
            let res = self.sync(app, f_url).await;
            if let Some(c) = res.get("tracksCount").and_then(|v| v.as_u64()) {
                max_tracks = max_tracks.max(c as usize);
            }
        }
        json!({ "ok": true, "tracksCount": max_tracks })
    }
}

fn push_unique_catalog(catalog: &mut Value, key: &str, item: Value) {
    let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if id.is_empty() {
        return;
    }
    if let Some(arr) = catalog.get_mut(key).and_then(|v| v.as_array_mut()) {
        if !arr
            .iter()
            .any(|x| x.get("id").and_then(|v| v.as_str()) == Some(&id))
        {
            arr.push(item);
        }
    }
}

async fn fetch_tail_bytes(client: &reqwest::Client, url: &str, start: u64, end: u64) -> Bytes {
    let Ok(res) = client
        .get(url)
        .header(RANGE, format!("bytes={start}-{end}"))
        .send()
        .await
    else {
        return Bytes::new();
    };
    res.bytes().await.unwrap_or_default()
}

pub async fn serve_local_file_range(
    path: &Path,
    mime_type: &str,
    range_hdr: Option<&str>,
) -> Result<Response, ()> {
    let mut file = tokio::fs::File::open(path).await.map_err(|_| ())?;
    let meta = file.metadata().await.map_err(|_| ())?;
    let size = meta.len();

    let (start, end, is_partial) = match parse_range(range_hdr, size) {
        Ok(Some((s, e))) => (s, e, true),
        Ok(None) => (0, size.saturating_sub(1), false),
        Err(()) => {
            return Ok(Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response()));
        }
    };

    let len = if size == 0 { 0 } else { end - start + 1 };
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await.map_err(|_| ())?;
    }
    let limited = file.take(len);
    let stream = ReaderStream::new(limited);

    let mut headers = HeaderMap::new();
    let ct = HeaderValue::from_str(mime_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_TYPE, ct);
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if is_partial {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
            headers.insert(header::CONTENT_RANGE, v);
        }
    }

    let status = if is_partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    Ok((status, headers, Body::from_stream(stream)).into_response())
}

pub fn extract_gdrive_ds3_data(html: &str) -> Option<Value> {
    let re = Regex::new(r#"AF_initDataCallback\(\s*\{[^}]*key:\s*['"]ds:3['"]"#).ok()?;
    let m = re.find(html)?;
    let rest = &html[m.start()..];
    let script_end = rest.find("</script>").unwrap_or(rest.len());
    let slice = &rest[..script_end];

    let data_pos = slice.find("data:")?;
    let after_data = &slice[data_pos + 5..];
    let arr_start = after_data.find('[')?;
    let s = &after_data[arr_start..];

    let mut depth = 0usize;
    let mut in_str = false;
    let mut quote_ch = '\0';
    let mut escaped = false;
    let mut end_idx = None;

    for (i, ch) in s.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote_ch {
                in_str = false;
            }
        } else {
            match ch {
                '"' | '\'' => {
                    in_str = true;
                    quote_ch = ch;
                }
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end_idx = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    let raw_arr = &s[..end_idx?];
    serde_json::from_str::<Value>(raw_arr).ok()
}

fn extract_node_name(node: &[Value]) -> Option<String> {
    if let Some(s) = node
        .get(35)
        .and_then(|v| v.get(0))
        .and_then(|v| v.get(0))
        .and_then(|v| v.get(0))
        .and_then(|v| v.as_str())
    {
        return Some(s.to_string());
    }
    if let Some(s) = node
        .get(37)
        .and_then(|v| v.get(0))
        .and_then(|v| v.get(0))
        .and_then(|v| v.get(0))
        .and_then(|v| v.as_str())
    {
        return Some(s.to_string());
    }
    if let Some(v24) = node.get(24) {
        let s = v24.to_string();
        let re = Regex::new(r#"(?i)"([^"]+\.(flac|mp3|m4a|wav|ogg|aac|alac|opus|jpg|jpeg|png))""#)
            .ok()?;
        if let Some(c) = re.captures(&s) {
            return Some(c[1].to_string());
        }
    }
    None
}

fn collect_gdrive_nodes(node: &Value, out: &mut Vec<(String, String, String)>) {
    let Some(arr) = node.as_array() else {
        return;
    };
    if arr.len() > 5 {
        if let (Some(a0), Some(mime)) = (
            arr.first().and_then(|v| v.as_array()),
            arr.get(4).and_then(|v| v.as_str()),
        ) {
            if a0.len() >= 2 {
                if let Some(id) = a0.get(1).and_then(|v| v.as_str()) {
                    if let Some(name) = extract_node_name(arr) {
                        out.push((id.to_string(), mime.to_string(), name));
                    }
                }
            }
        }
    }
    for child in arr {
        collect_gdrive_nodes(child, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_gdrive_ds3_data() {
        let html = r#"<script>AF_initDataCallback({key: 'ds:3', hash: '1', data:[[["id123","file123"],null,null,null,"audio/flac"]]});</script>"#;
        let parsed = extract_gdrive_ds3_data(html).unwrap();
        assert!(parsed.is_array());
        assert_eq!(parsed[0][0][1], "file123");
    }

    #[test]
    fn test_parse_range() {
        assert_eq!(parse_range(Some("bytes=0-99"), 1000).unwrap(), Some((0, 99)));
        assert_eq!(parse_range(Some("bytes=500-"), 1000).unwrap(), Some((500, 999)));
        assert_eq!(parse_range(Some("bytes=-100"), 1000).unwrap(), Some((900, 999)));
        assert!(parse_range(Some("bytes=1000-1005"), 1000).is_err());
    }
}
