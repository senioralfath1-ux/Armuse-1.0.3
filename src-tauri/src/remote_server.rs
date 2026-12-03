use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State as AxumState},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::Datelike;
use qrcode::render::svg;
use qrcode::QrCode;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::gdrive::{mime_for_ext, serve_local_file_range, GdriveManager};
use crate::lyrics;
use crate::scanner;
use crate::store::JsonStore;
use crate::ytdl::YtdlManager;

const MOBILE_HTML: &str = include_str!("../../src/mobile.html");
const JP_SEARCH_JS: &str = include_str!("../../src/jpSearch.js");
const ICON_PNG: &[u8] = include_bytes!("../../src/icon.png");

const SW_JS: &str = r#"const CACHE_NAME = 'armuse-pwa-v3';
const STATIC_ASSETS = ['/', '/manifest.json', '/icon.png'];

self.addEventListener('install', (e) => {
  e.waitUntil(
    caches.open(CACHE_NAME).then((cache) => cache.addAll(STATIC_ASSETS))
  );
  self.skipWaiting();
});

self.addEventListener('activate', (e) => {
  e.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(keys.map((k) => k !== CACHE_NAME && caches.delete(k)))
    )
  );
  self.clients.claim();
});

self.addEventListener('fetch', (e) => {
  const url = new URL(e.request.url);
  if (url.pathname === '/' || url.pathname === '/manifest.json' || url.pathname === '/icon.png') {
    e.respondWith(
      fetch(e.request)
        .then((res) => {
          const clone = res.clone();
          caches.open(CACHE_NAME).then((c) => c.put(e.request, clone));
          return res;
        })
        .catch(() => caches.match(e.request))
    );
  }
});"#;

#[derive(Clone)]
pub struct RemoteContext {
    pub app: AppHandle,
    pub library: JsonStore,
    pub settings: JsonStore,
    pub playlists: JsonStore,
    pub stats: JsonStore,
    pub covers_dir: PathBuf,
    pub lyrics_cache_dir: PathBuf,
    pub gdrive: GdriveManager,
    pub ytdl: YtdlManager,
    pub port: u16,
}

struct RunningHandle {
    shutdown: oneshot::Sender<()>,
    port: u16,
}

#[derive(Clone)]
pub struct RemoteServerManager {
    inner: Arc<Mutex<Option<RunningHandle>>>,
    port: Arc<Mutex<u16>>,
}

impl RemoteServerManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            port: Arc::new(Mutex::new(4000)),
        }
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    pub fn get_lan_ips(&self) -> Vec<Value> {
        let port = *self.port.lock().unwrap_or_else(|e| e.into_inner());
        let mut list = Vec::new();

        if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
            for (name, ip) in ifaces {
                if let std::net::IpAddr::V4(v4) = ip {
                    if !v4.is_loopback() && !v4.is_link_local() {
                        let ip_s = v4.to_string();
                        list.push(json!({
                            "name": name,
                            "ip": ip_s,
                            "url": format!("http://{ip_s}:{port}")
                        }));
                    }
                }
            }
        }

        if let Ok(host_os) = hostname::get() {
            let host = host_os.to_string_lossy().to_lowercase();
            if !host.is_empty() {
                list.push(json!({
                    "name": "mDNS Hostname (Permanen)",
                    "ip": format!("{host}.local"),
                    "url": format!("http://{host}.local:{port}")
                }));
            }
        }

        if list.is_empty() {
            list.push(json!({
                "name": "localhost",
                "ip": "127.0.0.1",
                "url": format!("http://127.0.0.1:{port}")
            }));
        }

        list
    }

    pub fn get_primary_url(&self) -> String {
        let port = *self.port.lock().unwrap_or_else(|e| e.into_inner());
        self.get_lan_ips()
            .first()
            .and_then(|v| v.get("url"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("http://localhost:{port}"))
    }

    pub fn get_qr_svg(&self, target_url: Option<&str>) -> String {
        let u = target_url
            .map(|s| s.to_string())
            .unwrap_or_else(|| self.get_primary_url());
        match QrCode::new(u.as_bytes()) {
            Ok(code) => code
                .render::<svg::Color>()
                .quiet_zone(true)
                .dark_color(svg::Color("#000000"))
                .light_color(svg::Color("#ffffff"))
                .build(),
            Err(_) => String::new(),
        }
    }

    pub fn status(&self) -> Value {
        let port = *self.port.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "running": self.is_running(),
            "port": port,
            "ips": self.get_lan_ips(),
            "primaryUrl": self.get_primary_url(),
        })
    }

    pub fn status_with_qr(&self) -> Value {
        let port = *self.port.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "running": self.is_running(),
            "port": port,
            "ips": self.get_lan_ips(),
            "primaryUrl": self.get_primary_url(),
            "qrSvg": self.get_qr_svg(None),
        })
    }

    pub async fn start(&self, mut ctx: RemoteContext, port: u16) -> Result<Value, String> {
        if self.is_running() {
            return Ok(self.status());
        }

        let mut bound_listener: Option<TcpListener> = None;
        let mut bound_port: u16 = port;
        let mut last_err = String::new();
        for candidate in port..=port.saturating_add(10) {
            let addr = format!("0.0.0.0:{candidate}");
            match TcpListener::bind(&addr).await {
                Ok(l) => {
                    bound_listener = Some(l);
                    bound_port = candidate;
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
        }
        let listener = bound_listener.ok_or(last_err)?;

        ctx.port = bound_port;
        *self.port.lock().unwrap_or_else(|e| e.into_inner()) = bound_port;
        let (tx, rx) = oneshot::channel::<()>();

        let app_router = build_router(ctx);
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            *g = Some(RunningHandle {
                shutdown: tx,
                port: bound_port,
            });
        }

        let inner_arc = self.inner.clone();
        tauri::async_runtime::spawn(async move {
            let server = axum::serve(listener, app_router).with_graceful_shutdown(async {
                let _ = rx.await;
            });
            let _ = server.await;
            let mut g = inner_arc.lock().unwrap_or_else(|e| e.into_inner());
            *g = None;
        });

        Ok(self.status())
    }

    pub async fn stop(&self) -> Value {
        let handle = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.shutdown.send(());
            let _ = h.port;
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        }
        self.status()
    }
}

fn cors_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Range"),
    );
    resp
}

fn json_cors(status: StatusCode, val: Value) -> Response {
    let mut r = (status, Json(val)).into_response();
    r = cors_headers(r);
    r
}

fn build_router(ctx: RemoteContext) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/index.html", get(serve_index))
        .route("/manifest.json", get(serve_manifest))
        .route("/sw.js", get(serve_sw))
        .route("/jpSearch.js", get(serve_jp_search))
        .route("/icon.png", get(serve_icon))
        .route("/api/status", get(api_status))
        .route("/api/tracks", get(api_tracks))
        .route("/api/stream/{id}", get(api_stream))
        .route("/api/cover/{id}", get(api_cover))
        .route("/api/playlists", get(api_playlists))
        .route("/api/playlist/add", post(api_playlist_add))
        .route("/api/playlist/remove", post(api_playlist_remove))
        .route("/api/playlist/create", post(api_playlist_create))
        .route("/api/playlist-cover/{id}", get(api_playlist_cover))
        .route("/api/lyrics/{id}", get(api_lyrics))
        .route("/api/stats/play", post(api_stats_play))
        .route("/api/fav", post(api_fav))
        .route("/api/ytdl/download", post(api_ytdl_download))
        .route("/api/wrapped", get(api_wrapped))
        .route(
            "/api/playback/play",
            get(api_playback_play_get).post(api_playback_play_post),
        )
        .route(
            "/api/playback/control/{action}",
            get(api_playback_control).post(api_playback_control),
        )
        .fallback(fallback_handler)
        .with_state(ctx)
}

async fn fallback_handler(method: Method) -> Response {
    if method == Method::OPTIONS {
        return cors_headers(StatusCode::NO_CONTENT.into_response());
    }
    cors_headers((StatusCode::NOT_FOUND, "Not Found").into_response())
}

async fn serve_index() -> Response {
    let r = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(
            header::CACHE_CONTROL,
            "no-cache, no-store, must-revalidate",
        )
        .body(Body::from(MOBILE_HTML))
        .unwrap();
    cors_headers(r)
}

async fn serve_manifest() -> Response {
    let manifest = json!({
        "name": "Armuse Music",
        "short_name": "Armuse",
        "description": "Pemutar Musik Lokal & Streamer Personal",
        "start_url": "/",
        "display": "standalone",
        "orientation": "portrait",
        "background_color": "#070c18",
        "theme_color": "#070c18",
        "icons": [
            { "src": "/icon.png", "sizes": "192x192", "type": "image/png" },
            { "src": "/icon.png", "sizes": "512x512", "type": "image/png" }
        ]
    });
    json_cors(StatusCode::OK, manifest)
}

async fn serve_sw() -> Response {
    let r = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/javascript")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(SW_JS))
        .unwrap();
    cors_headers(r)
}

async fn serve_jp_search() -> Response {
    let r = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/javascript")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(JP_SEARCH_JS))
        .unwrap();
    cors_headers(r)
}

async fn serve_icon() -> Response {
    let r = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(ICON_PNG))
        .unwrap();
    cors_headers(r)
}

async fn api_status(AxumState(ctx): AxumState<RemoteContext>) -> Response {
    let lib = ctx.library.read();
    let count = lib
        .get("tracks")
        .and_then(|v| v.as_object())
        .map(|m| m.len())
        .unwrap_or(0);
    let server_name = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "Armuse".to_string());
    let primary_url = RemoteServerManager::new_with_port(ctx.port).get_primary_url();
    json_cors(
        StatusCode::OK,
        json!({
            "ok": true,
            "serverName": server_name,
            "port": ctx.port,
            "primaryUrl": primary_url,
            "trackCount": count,
            "version": "1.1.0-rust"
        }),
    )
}

impl RemoteServerManager {
    fn new_with_port(port: u16) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            port: Arc::new(Mutex::new(port)),
        }
    }
}

async fn api_tracks(AxumState(ctx): AxumState<RemoteContext>) -> Response {
    let lib = ctx.library.read();
    let stats_val = ctx.stats.read();
    let stats_tracks = stats_val.get("tracks").and_then(|v| v.as_object());

    let raw_tracks: Vec<&Value> = lib
        .get("tracks")
        .and_then(|v| v.as_object())
        .map(|m| m.values().collect())
        .unwrap_or_default();

    let tracks: Vec<Value> = raw_tracks
        .into_iter()
        .map(|t| {
            let c = t.get("custom");
            let m = t.get("meta");
            let tpath = t.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let ext = Path::new(tpath)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();

            let pick_str = |k: &str| -> Option<String> {
                c.and_then(|o| o.get(k))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        m.and_then(|o| o.get(k))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                    })
            };

            let fallback_title = Path::new(tpath)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let base_title = pick_str("title").unwrap_or_else(|| fallback_title.to_string());
            let artist = pick_str("artist").unwrap_or_default();
            let album = pick_str("album").unwrap_or_else(|| "Tanpa Album".to_string());
            let album_artist = pick_str("albumArtist").unwrap_or_default();
            let display_artist = if !artist.is_empty() {
                artist
            } else if !album_artist.is_empty() {
                album_artist
            } else {
                "Artis Tidak Diketahui".to_string()
            };

            let cover_path = c
                .and_then(|o| o.get("cover"))
                .and_then(|v| v.as_str())
                .or_else(|| m.and_then(|o| o.get("cover")).and_then(|v| v.as_str()))
                .or_else(|| t.get("cover").and_then(|v| v.as_str()));

            let fav = c
                .and_then(|o| o.get("favorite"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || t.get("fav").and_then(|v| v.as_bool()).unwrap_or(false);

            let f = t.get("fmt");
            let is_lossless = f
                .and_then(|o| o.get("lossless"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || matches!(ext.as_str(), ".flac" | ".wav" | ".alac");
            let sr = f
                .and_then(|o| o.get("sampleRate"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let bd = f
                .and_then(|o| o.get("bitDepth"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let is_hires = is_lossless && (sr > 48000 || bd > 16);
            let f_codec = f
                .and_then(|o| o.get("codec"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let f_bitrate = f
                .and_then(|o| o.get("bitrate"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let ext_upper = ext.trim_start_matches('.').to_uppercase();

            let (tier, badge, detail) = if is_hires {
                let bits = if bd > 0 {
                    format!("{bd}-bit")
                } else {
                    "24-bit".to_string()
                };
                let rate = if sr > 0 {
                    format!("{:.1}kHz", sr as f64 / 1000.0)
                } else {
                    "96kHz".to_string()
                };
                ("hires", "Hi-Res".to_string(), format!("{bits} / {rate}"))
            } else if is_lossless {
                let bits = if bd > 0 {
                    format!("{bd}-bit")
                } else {
                    "16-bit".to_string()
                };
                let rate = if sr > 0 {
                    format!("{:.1}kHz", sr as f64 / 1000.0)
                } else {
                    "44.1kHz".to_string()
                };
                (
                    "lossless",
                    "Lossless".to_string(),
                    format!("{bits} / {rate}"),
                )
            } else {
                let b_str = if !f_codec.is_empty() {
                    f_codec.to_string()
                } else if !ext_upper.is_empty() {
                    ext_upper.clone()
                } else {
                    "AUDIO".to_string()
                };
                let d_str = if f_bitrate > 0 {
                    format!("{f_bitrate} kbps")
                } else {
                    String::new()
                };
                ("lossy", b_str, d_str)
            };

            let tid = t.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let play_count = stats_tracks
                .and_then(|m| m.get(tid))
                .and_then(|r| r.get("count"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let year = c
                .and_then(|o| o.get("year"))
                .or_else(|| m.and_then(|o| o.get("year")))
                .cloned()
                .unwrap_or(Value::Null);
            let genres: Vec<String> = m
                .and_then(|o| o.get("genre"))
                .and_then(|v| v.as_str())
                .map(|g| {
                    g.split(|ch| ch == ',' || ch == ';')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();

            json!({
                "id": tid,
                "title": base_title,
                "artist": display_artist,
                "album": album,
                "duration": t.get("duration").cloned().unwrap_or(json!(0)),
                "playCount": play_count,
                "year": year,
                "genres": genres,
                "fav": fav,
                "hasCover": cover_path.map(|p| Path::new(p).exists()).unwrap_or(false),
                "quality": {
                    "tier": tier,
                    "badge": badge,
                    "detail": detail,
                    "lossless": is_lossless,
                    "hires": is_hires,
                    "codec": if !f_codec.is_empty() { f_codec.to_string() } else { ext_upper },
                    "sampleRate": sr,
                    "bitDepth": bd
                }
            })
        })
        .collect();

    let count = tracks.len();
    json_cors(
        StatusCode::OK,
        json!({ "ok": true, "count": count, "tracks": tracks }),
    )
}

async fn api_stream(
    AxumState(ctx): AxumState<RemoteContext>,
    AxumPath(track_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let lib = ctx.library.read();
    let Some(track) = lib.get("tracks").and_then(|v| v.get(&track_id)).cloned() else {
        return cors_headers((StatusCode::NOT_FOUND, "Lagu tidak ditemukan").into_response());
    };
    let tpath = track.get("path").and_then(|v| v.as_str()).unwrap_or("");
    if tpath.is_empty() {
        return cors_headers((StatusCode::NOT_FOUND, "Lagu tidak ditemukan").into_response());
    }
    let range_hdr = headers.get("range").and_then(|v| v.to_str().ok());

    if tpath.starts_with("gdrive://") || track.get("cloud").and_then(|v| v.as_bool()).unwrap_or(false)
    {
        return ctx.gdrive.handle_media_request(tpath, range_hdr).await;
    }

    let path = Path::new(tpath);
    if !path.exists() {
        return cors_headers((StatusCode::NOT_FOUND, "Lagu tidak ditemukan").into_response());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();
    let mime_type = mime_for_ext(&ext).unwrap_or("audio/mpeg");

    match serve_local_file_range(path, mime_type, range_hdr).await {
        Ok(resp) => cors_headers(resp),
        Err(()) => cors_headers((StatusCode::NOT_FOUND, "Lagu tidak ditemukan").into_response()),
    }
}

async fn api_cover(
    AxumState(ctx): AxumState<RemoteContext>,
    AxumPath(track_id): AxumPath<String>,
) -> Response {
    let lib = ctx.library.read();
    let track = lib.get("tracks").and_then(|v| v.get(&track_id));
    let mut cover_path = track.and_then(|t| {
        t.get("custom")
            .and_then(|c| c.get("cover"))
            .and_then(|v| v.as_str())
            .or_else(|| t.get("meta").and_then(|m| m.get("cover")).and_then(|v| v.as_str()))
            .or_else(|| t.get("cover").and_then(|v| v.as_str()))
            .map(PathBuf::from)
    });

    if let Some(cp) = &cover_path {
        if !cp.exists() {
            if let Some(fname) = cp.file_name() {
                let fallback = ctx.gdrive.covers_dir.join(fname);
                if fallback.exists() {
                    cover_path = Some(fallback);
                }
            }
        }
    }

    if let Some(cp) = cover_path {
        if cp.exists() {
            let ext = cp
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            let mime = mime_for_ext(&ext).unwrap_or("image/jpeg");
            if let Ok(bytes) = tokio::fs::read(&cp).await {
                let r = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, mime)
                    .header(header::CACHE_CONTROL, "public, max-age=604800")
                    .body(Body::from(bytes))
                    .unwrap();
                return cors_headers(r);
            }
        }
    }

    cors_headers(StatusCode::NOT_FOUND.into_response())
}

async fn api_playlists(AxumState(ctx): AxumState<RemoteContext>) -> Response {
    let pls_val = ctx.playlists.read();
    let raw_pls: Vec<&Value> = pls_val
        .get("playlists")
        .and_then(|v| v.as_object())
        .map(|m| m.values().collect())
        .unwrap_or_default();

    let playlists: Vec<Value> = raw_pls
        .into_iter()
        .map(|pl| {
            let track_ids = pl
                .get("trackIds")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let has_custom = pl
                .get("cover")
                .and_then(|v| v.as_str())
                .map(|p| Path::new(p).exists())
                .unwrap_or(false);
            json!({
                "id": pl.get("id").cloned().unwrap_or(Value::Null),
                "name": pl.get("name").cloned().unwrap_or(json!("")),
                "count": track_ids.len(),
                "created": pl.get("created").cloned().unwrap_or(json!(0)),
                "hasCustomCover": has_custom,
                "coverTrackId": track_ids.first().cloned().unwrap_or(Value::Null),
                "trackIds": track_ids
            })
        })
        .collect();

    json_cors(StatusCode::OK, json!({ "ok": true, "playlists": playlists }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistAddReq {
    playlist_id: String,
    track_id: Option<String>,
    track_ids: Option<Vec<String>>,
}

async fn api_playlist_add(
    AxumState(ctx): AxumState<RemoteContext>,
    Json(body): Json<PlaylistAddReq>,
) -> Response {
    let ids_to_add = body.track_ids.unwrap_or_else(|| {
        body.track_id
            .map(|id| vec![id])
            .unwrap_or_default()
    });
    let mut updated = None;
    ctx.playlists.update(|data| {
        if let Some(pl) = data
            .get_mut("playlists")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(&body.playlist_id))
            .and_then(|v| v.as_object_mut())
        {
            if !pl.get("trackIds").map(|v| v.is_array()).unwrap_or(false) {
                pl.insert("trackIds".to_string(), json!([]));
            }
            if let Some(arr) = pl.get_mut("trackIds").and_then(|v| v.as_array_mut()) {
                let mut set: HashSet<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                for tid in ids_to_add {
                    if set.insert(tid.clone()) {
                        arr.push(json!(tid));
                    }
                }
            }
            updated = Some(Value::Object(pl.clone()));
        }
    });
    match updated {
        Some(p) => {
            ctx.playlists.flush();
            json_cors(StatusCode::OK, json!({ "ok": true, "playlist": p }))
        }
        None => json_cors(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": "Playlist not found" }),
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistRemoveReq {
    playlist_id: String,
    track_id: String,
}

async fn api_playlist_remove(
    AxumState(ctx): AxumState<RemoteContext>,
    Json(body): Json<PlaylistRemoveReq>,
) -> Response {
    let mut updated = None;
    ctx.playlists.update(|data| {
        if let Some(pl) = data
            .get_mut("playlists")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(&body.playlist_id))
            .and_then(|v| v.as_object_mut())
        {
            if let Some(arr) = pl.get_mut("trackIds").and_then(|v| v.as_array_mut()) {
                arr.retain(|x| x.as_str() != Some(&body.track_id));
            }
            updated = Some(Value::Object(pl.clone()));
        }
    });
    match updated {
        Some(p) => {
            ctx.playlists.flush();
            json_cors(StatusCode::OK, json!({ "ok": true, "playlist": p }))
        }
        None => json_cors(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": "Playlist not found" }),
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistCreateReq {
    name: Option<String>,
    track_id: Option<String>,
    track_ids: Option<Vec<String>>,
}

async fn api_playlist_create(
    AxumState(ctx): AxumState<RemoteContext>,
    Json(body): Json<PlaylistCreateReq>,
) -> Response {
    let ids_to_add = body.track_ids.unwrap_or_else(|| {
        body.track_id
            .map(|id| vec![id])
            .unwrap_or_default()
    });
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let rand_part: u32 = rand::random();
    let id = format!("pl{:x}{:04x}", now, rand_part & 0xffff);
    let name = body
        .name
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("Playlist Baru")
        .to_string();

    let p = json!({
        "id": id,
        "name": name,
        "trackIds": ids_to_add,
        "created": now
    });
    ctx.playlists.update(|data| {
        if let Some(pls) = data.get_mut("playlists").and_then(|v| v.as_object_mut()) {
            pls.insert(id.clone(), p.clone());
        }
    });
    ctx.playlists.flush();
    json_cors(StatusCode::OK, json!({ "ok": true, "playlist": p }))
}

async fn api_playlist_cover(
    AxumState(ctx): AxumState<RemoteContext>,
    AxumPath(pl_id): AxumPath<String>,
) -> Response {
    let pls = ctx.playlists.read();
    let cover_opt = pls
        .get("playlists")
        .and_then(|m| m.get(&pl_id))
        .and_then(|p| p.get("cover"))
        .and_then(|v| v.as_str())
        .map(PathBuf::from);
    if let Some(cp) = cover_opt {
        if cp.exists() {
            let ext = cp
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            let mime = mime_for_ext(&ext).unwrap_or("image/jpeg");
            if let Ok(bytes) = tokio::fs::read(&cp).await {
                let r = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, mime)
                    .header(header::CACHE_CONTROL, "public, max-age=604800")
                    .body(Body::from(bytes))
                    .unwrap();
                return cors_headers(r);
            }
        }
    }
    cors_headers(StatusCode::NOT_FOUND.into_response())
}

async fn api_lyrics(
    AxumState(ctx): AxumState<RemoteContext>,
    AxumPath(track_id): AxumPath<String>,
) -> Response {
    let lib = ctx.library.read();
    let Some(track) = lib.get("tracks").and_then(|m| m.get(&track_id)).cloned() else {
        return json_cors(StatusCode::NOT_FOUND, json!({ "found": false }));
    };

    if let Some(by_lang) = track
        .get("custom")
        .and_then(|c| c.get("lyrics"))
        .and_then(|l| l.as_object())
        .filter(|m| !m.is_empty())
    {
        return json_cors(
            StatusCode::OK,
            json!({ "found": true, "manual": true, "byLang": by_lang }),
        );
    }

    let cached = lyrics::get(&track, &ctx.lyrics_cache_dir, false, None).await;
    if cached
        .get("found")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return json_cors(StatusCode::OK, cached);
    }

    let online_res = tokio::time::timeout(
        std::time::Duration::from_millis(3500),
        lyrics::get(&track, &ctx.lyrics_cache_dir, true, None),
    )
    .await
    .unwrap_or_else(|_| json!({ "found": false }));

    json_cors(StatusCode::OK, online_res)
}

#[derive(Deserialize)]
struct StatsPlayReq {
    id: Option<String>,
    ms: Option<f64>,
}

async fn api_stats_play(
    AxumState(ctx): AxumState<RemoteContext>,
    Json(data): Json<StatsPlayReq>,
) -> Response {
    if let Some(id) = data.id {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        ctx.stats.update(|st| {
            let add_ms = data.ms.filter(|&x| x > 0.0).unwrap_or(0.0);
            if add_ms > 0.0 {
                let cur_total = st.get("totalMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if let Some(obj) = st.as_object_mut() {
                    obj.insert("totalMs".to_string(), json!(cur_total + add_ms));
                }
            }
            if let Some(tracks) = st.get_mut("tracks").and_then(|v| v.as_object_mut()) {
                let entry = tracks
                    .entry(id)
                    .or_insert_with(|| json!({ "count": 0, "ms": 0, "last": 0 }));
                if let Some(eo) = entry.as_object_mut() {
                    let c = eo.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                    let m = eo.get("ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    eo.insert("count".to_string(), json!(c + 1));
                    eo.insert("last".to_string(), json!(now));
                    if add_ms > 0.0 {
                        eo.insert("ms".to_string(), json!(m + add_ms));
                    }
                }
            }
        });
        ctx.stats.save_debounced(400);
    }
    json_cors(StatusCode::OK, json!({ "ok": true }))
}

#[derive(Deserialize)]
struct FavReq {
    id: String,
}

async fn api_fav(
    AxumState(ctx): AxumState<RemoteContext>,
    Json(data): Json<FavReq>,
) -> Response {
    let mut new_fav = None;
    ctx.library.update(|lib| {
        if let Some(t) = lib
            .get_mut("tracks")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(&data.id))
            .and_then(|v| v.as_object_mut())
        {
            let cur = t
                .get("custom")
                .and_then(|c| c.get("favorite"))
                .and_then(|v| v.as_bool())
                .or_else(|| t.get("fav").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let next = !cur;
            t.insert("fav".to_string(), json!(next));
            if !t.get("custom").map(|v| v.is_object()).unwrap_or(false) {
                t.insert("custom".to_string(), json!({}));
            }
            if let Some(c) = t.get_mut("custom").and_then(|v| v.as_object_mut()) {
                if next {
                    c.insert("favorite".to_string(), json!(true));
                } else {
                    c.remove("favorite");
                }
            }
            new_fav = Some(next);
        }
    });
    match new_fav {
        Some(f) => {
            ctx.library.save_debounced(400);
            json_cors(StatusCode::OK, json!({ "ok": true, "fav": f }))
        }
        None => cors_headers(StatusCode::NOT_FOUND.into_response()),
    }
}

#[derive(Deserialize)]
struct RemoteYtdlReq {
    url: Option<String>,
    format: Option<String>,
}

async fn api_ytdl_download(
    AxumState(ctx): AxumState<RemoteContext>,
    Json(body): Json<RemoteYtdlReq>,
) -> Response {
    let yt_url = body.url.unwrap_or_default();
    if yt_url.trim().is_empty() {
        return json_cors(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "Tautan YouTube tidak boleh kosong." }),
        );
    }

    let settings = ctx.settings.read();
    let folders: Vec<String> = settings
        .get("folders")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let target_dir = folders
        .first()
        .map(PathBuf::from)
        .or_else(dirs::audio_dir)
        .unwrap_or_else(|| ctx.app.path().audio_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let fmt = body.format.unwrap_or_else(|| "mp3".to_string());
    let dl_res = ctx
        .ytdl
        .download(&ctx.app, &yt_url, &fmt, &target_dir, |_| {})
        .await;

    if dl_res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let existing: HashMap<String, Value> = ctx
            .library
            .read()
            .get("tracks")
            .and_then(|v| v.as_object())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let covers = ctx.covers_dir.clone();
        let scan_res = tokio::task::spawn_blocking(move || {
            scanner::scan(&folders, &existing, &covers, |_, _, _| {})
        })
        .await;
        if let Ok(sr) = scan_res {
            ctx.library.update(|lib| {
                let mut map = serde_json::Map::new();
                for t in sr.tracks {
                    if let Some(id) = t.get("id").and_then(|v| v.as_str()) {
                        map.insert(id.to_string(), t);
                    }
                }
                if let Some(obj) = lib.as_object_mut() {
                    obj.insert("tracks".to_string(), Value::Object(map));
                }
            });
            ctx.library.flush();
        }
    }

    json_cors(StatusCode::OK, dl_res)
}

async fn api_wrapped(AxumState(ctx): AxumState<RemoteContext>) -> Response {
    let raw = ctx.stats.read();
    let lib = ctx.library.read();
    let raw_tracks: Vec<Value> = lib
        .get("tracks")
        .and_then(|v| v.as_object())
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();

    let stats_tracks = raw.get("tracks").and_then(|v| v.as_object());
    let mut with_count: Vec<(Value, u64, f64)> = raw_tracks
        .iter()
        .filter_map(|t| {
            let tid = t.get("id").and_then(|v| v.as_str())?;
            let r = stats_tracks?.get(tid)?;
            let count = r.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
            if count > 0 {
                let ms = r.get("ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
                Some((t.clone(), count, ms))
            } else {
                None
            }
        })
        .collect();

    let mut is_demo = false;
    if with_count.is_empty() && !raw_tracks.is_empty() {
        is_demo = true;
        for (idx, t) in raw_tracks.iter().take(5).enumerate() {
            let cnt = (14usize.saturating_sub(idx * 2)).max(1) as u64;
            let dur = t.get("duration").and_then(|v| v.as_f64()).unwrap_or(210.0);
            with_count.push((t.clone(), cnt, dur * 1000.0 * (cnt as f64)));
        }
    }

    with_count.sort_by(|a, b| b.1.cmp(&a.1));

    let get_title = |t: &Value| {
        t.get("custom")
            .and_then(|c| c.get("title"))
            .and_then(|v| v.as_str())
            .or_else(|| t.get("meta").and_then(|m| m.get("title")).and_then(|v| v.as_str()))
            .or_else(|| t.get("title").and_then(|v| v.as_str()))
            .unwrap_or("Track")
            .to_string()
    };
    let get_artist = |t: &Value| {
        t.get("custom")
            .and_then(|c| c.get("artist"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                t.get("meta")
                    .and_then(|m| m.get("artist"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| t.get("displayArtist").and_then(|v| v.as_str()))
            .unwrap_or("Artis")
            .to_string()
    };

    let top_tracks: Vec<Value> = with_count
        .iter()
        .take(5)
        .enumerate()
        .map(|(i, (t, count, _))| {
            json!({
                "rank": i + 1,
                "id": t.get("id").cloned().unwrap_or(Value::Null),
                "title": get_title(t),
                "artist": get_artist(t),
                "count": count
            })
        })
        .collect();

    let mut artist_agg: HashMap<String, u64> = HashMap::new();
    let mut genre_agg: HashMap<String, u64> = HashMap::new();
    for (t, count, _) in &with_count {
        let a = get_artist(t);
        *artist_agg.entry(a).or_insert(0) += *count;
        let genre_str = t
            .get("custom")
            .and_then(|c| c.get("genre"))
            .and_then(|v| v.as_str())
            .or_else(|| t.get("meta").and_then(|m| m.get("genre")).and_then(|v| v.as_str()))
            .unwrap_or("");
        let genres: Vec<String> = genre_str
            .split(|c| c == ',' || c == ';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if genres.is_empty() {
            for g in ["Pop", "Indie", "Acoustic"] {
                *genre_agg.entry(g.to_string()).or_insert(0) += *count;
            }
        } else {
            for g in genres {
                *genre_agg.entry(g).or_insert(0) += *count;
            }
        }
    }

    let mut a_vec: Vec<(String, u64)> = artist_agg.into_iter().collect();
    a_vec.sort_by(|a, b| b.1.cmp(&a.1));
    let top_artists: Vec<Value> = a_vec
        .into_iter()
        .take(5)
        .enumerate()
        .map(|(i, (name, count))| json!({ "rank": i + 1, "name": name, "count": count }))
        .collect();

    let mut g_vec: Vec<(String, u64)> = genre_agg.into_iter().collect();
    g_vec.sort_by(|a, b| b.1.cmp(&a.1));
    let top_genres: Vec<Value> = g_vec
        .into_iter()
        .take(5)
        .enumerate()
        .map(|(i, (name, count))| json!({ "rank": i + 1, "name": name, "count": count }))
        .collect();

    let sum_ms: f64 = with_count.iter().map(|x| x.2).sum();
    let total_ms = if is_demo {
        sum_ms
    } else {
        raw.get("totalMs")
            .and_then(|v| v.as_f64())
            .filter(|&x| x > 0.0)
            .unwrap_or(sum_ms)
    };
    let fav_count = raw_tracks
        .iter()
        .filter(|t| {
            t.get("custom")
                .and_then(|c| c.get("favorite"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || t.get("fav").and_then(|v| v.as_bool()).unwrap_or(false)
        })
        .count();

    json_cors(
        StatusCode::OK,
        json!({
            "ok": true,
            "year": chrono::Local::now().year(),
            "minutesListened": ((total_ms / 60000.0).round() as u64).max(1),
            "topTracks": top_tracks,
            "topArtists": top_artists,
            "topGenres": top_genres,
            "favCount": fav_count,
            "libraryCount": raw_tracks.len(),
            "isDemo": is_demo
        }),
    )
}

#[derive(Deserialize)]
struct PlayQuery {
    query: Option<String>,
    id: Option<String>,
}

async fn api_playback_play_get(
    AxumState(ctx): AxumState<RemoteContext>,
    Query(q): Query<PlayQuery>,
) -> Response {
    do_play(ctx, q.id, q.query)
}

async fn api_playback_play_post(
    AxumState(ctx): AxumState<RemoteContext>,
    body: axum::body::Bytes,
) -> Response {
    let q: PlayQuery = serde_json::from_slice(&body).unwrap_or(PlayQuery {
        query: None,
        id: None,
    });
    do_play(ctx, q.id, q.query)
}

fn do_play(ctx: RemoteContext, id_opt: Option<String>, query_opt: Option<String>) -> Response {
    let lib = ctx.library.read();
    let tracks_map = lib.get("tracks").and_then(|v| v.as_object());
    let Some(map) = tracks_map else {
        return json_cors(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": "Pustaka musik masih kosong" }),
        );
    };
    if map.is_empty() {
        return json_cors(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": "Pustaka musik masih kosong" }),
        );
    }

    let mut target: Option<&Value> = id_opt
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|id| map.get(id));

    if target.is_none() {
        if let Some(raw_q) = query_opt.as_deref() {
            let q = raw_q.trim().to_lowercase();
            if !q.is_empty() {
                let boundary_re = Regex::new(&format!(r"(?i)\b{}\b", regex::escape(&q))).ok();
                let words: Vec<&str> = q.split_whitespace().filter(|w| w.len() > 1).collect();
                let mut best_score = 0i32;
                let mut best_track: Option<&Value> = None;

                for t in map.values() {
                    let c = t.get("custom");
                    let m = t.get("meta");
                    let get_s = |k: &str| {
                        c.and_then(|o| o.get(k))
                            .and_then(|v| v.as_str())
                            .or_else(|| m.and_then(|o| o.get(k)).and_then(|v| v.as_str()))
                            .unwrap_or("")
                            .to_lowercase()
                            .trim()
                            .to_string()
                    };
                    let title = get_s("title");
                    let artist = get_s("artist");
                    let album = get_s("album");
                    let mut score = 0;

                    if title == q {
                        score = 100;
                    } else if artist == q {
                        score = 90;
                    } else if title.starts_with(&q) {
                        score = 80;
                    } else if artist.starts_with(&q) {
                        score = 70;
                    } else if let Some(re) = &boundary_re {
                        if re.is_match(&title) {
                            score = 65;
                        } else if re.is_match(&artist) {
                            score = 60;
                        }
                    }

                    if score == 0 {
                        if title.contains(&q) {
                            score = 50;
                        } else if artist.contains(&q) {
                            score = 40;
                        } else if album.contains(&q) {
                            score = 30;
                        } else if words.len() > 1 {
                            let combined = format!("{title} {artist}");
                            if words.iter().all(|w| combined.contains(w)) {
                                score = 25;
                            }
                        }
                    }

                    if score > best_score {
                        best_score = score;
                        best_track = Some(t);
                    }
                }
                if best_score > 0 {
                    target = best_track;
                }
            }
        }
    }

    let Some(t) = target else {
        let q_label = query_opt.or(id_opt).unwrap_or_default();
        return json_cors(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": format!("Lagu tidak ditemukan untuk query: '{q_label}'") }),
        );
    };

    let tid = t.get("id").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(win) = ctx.app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let tid_json = serde_json::to_string(tid).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!("if (window.RD && window.RD.startQueue) {{ window.RD.startQueue([{tid_json}], 0); }}");
        let _ = win.eval(&js);
    }

    let c = t.get("custom");
    let m = t.get("meta");
    let base_title = c
        .and_then(|o| o.get("title"))
        .and_then(|v| v.as_str())
        .or_else(|| m.and_then(|o| o.get("title")).and_then(|v| v.as_str()))
        .unwrap_or(tid);
    let display_artist = c
        .and_then(|o| o.get("artist"))
        .and_then(|v| v.as_str())
        .or_else(|| m.and_then(|o| o.get("artist")).and_then(|v| v.as_str()))
        .unwrap_or("Artis Tidak Diketahui");
    let album = c
        .and_then(|o| o.get("album"))
        .and_then(|v| v.as_str())
        .or_else(|| m.and_then(|o| o.get("album")).and_then(|v| v.as_str()))
        .unwrap_or("Tanpa Album");

    json_cors(
        StatusCode::OK,
        json!({
            "ok": true,
            "message": format!("Memutar lagu: {base_title} - {display_artist}"),
            "track": {
                "id": tid,
                "title": base_title,
                "artist": display_artist,
                "album": album,
                "duration": t.get("duration").cloned().unwrap_or(json!(0))
            }
        }),
    )
}

async fn api_playback_control(
    AxumState(ctx): AxumState<RemoteContext>,
    AxumPath(action): AxumPath<String>,
) -> Response {
    let act = action.to_lowercase();
    if let Some(win) = ctx.app.get_webview_window("main") {
        let js = match act.as_str() {
            "pause" => Some("if (window.RD && window.RD.pause) window.RD.pause();"),
            "resume" | "play" => Some("if (window.RD && window.RD.play) window.RD.play();"),
            "toggle" => Some("if (window.RD && window.RD.togglePlay) window.RD.togglePlay();"),
            "next" => Some("if (window.RD && window.RD.next) window.RD.next();"),
            "prev" => Some("if (window.RD && window.RD.prev) window.RD.prev();"),
            _ => None,
        };
        if let Some(code) = js {
            let _ = win.eval(code);
        }
    }
    json_cors(StatusCode::OK, json!({ "ok": true, "action": act }))
}
