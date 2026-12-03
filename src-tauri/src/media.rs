use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use rand::Rng;
use serde::Deserialize;
use std::path::Path;
use tokio::net::TcpListener;

use crate::gdrive::{mime_for_ext, serve_local_file_range, GdriveManager};

#[derive(Clone)]
struct MediaState {
    token: String,
    gdrive: GdriveManager,
}

#[derive(Deserialize)]
struct MediaQuery {
    t: Option<String>,
    p: Option<String>,
}

pub fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill(&mut bytes);
    hex::encode(bytes)
}

pub async fn start_media_server(gdrive: GdriveManager) -> Result<(u16, String), String> {
    let token = generate_token();
    let state = MediaState {
        token: token.clone(),
        gdrive,
    };

    let app = Router::new()
        .route("/media", get(media_handler).options(options_handler))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    tauri::async_runtime::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!("[MediaServer] error: {e}");
        }
    });

    Ok((port, token))
}

async fn options_handler() -> Response {
    axum::response::Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header("Access-Control-Allow-Origin", "*")
        .header("Access-Control-Allow-Methods", "GET, OPTIONS")
        .header("Access-Control-Allow-Headers", "Range, Content-Type")
        .body(axum::body::Body::empty())
        .unwrap()
}

async fn media_handler(
    State(state): State<MediaState>,
    Query(q): Query<MediaQuery>,
    headers: HeaderMap,
) -> Response {
    if q.t.as_deref() != Some(&state.token) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let Some(file) = q.p.as_deref() else {
        return (StatusCode::BAD_REQUEST, "Missing path").into_response();
    };
    let range_hdr = headers.get("range").and_then(|v| v.to_str().ok());

    if file.starts_with("gdrive://") || file.starts_with("https://drive.google.com/") {
        return state.gdrive.handle_media_request(file, range_hdr).await;
    }

    let path = Path::new(file);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();

    let Some(mime_type) = mime_for_ext(&ext) else {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    };

    match serve_local_file_range(path, mime_type, range_hdr).await {
        Ok(resp) => resp,
        Err(()) => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}
