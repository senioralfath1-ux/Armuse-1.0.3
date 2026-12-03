use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::lyrics;
use crate::remote_server::RemoteContext;
use crate::scanner;
use crate::shortcuts::{merged_shortcuts, register_global_shortcuts};
use crate::state::AppState;
use crate::store::default_shortcuts;
use crate::tags::{apply_patch, import_cover, write_to_file};
use crate::window_ctrl::Origin;

fn all_tracks_vec(lib_val: &Value) -> Vec<Value> {
    lib_val
        .get("tracks")
        .and_then(|v| v.as_object())
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default()
}

fn sorted_playlists_vec(pls_val: &Value) -> Vec<Value> {
    let mut list: Vec<Value> = pls_val
        .get("playlists")
        .and_then(|v| v.as_object())
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    list.sort_by_key(|p| p.get("created").and_then(|v| v.as_u64()).unwrap_or(0));
    list
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[tauri::command]
pub fn library_load(state: State<'_, AppState>) -> Value {
    let lib = state.library.read();
    let settings = state.settings.read();
    json!({
        "tracks": all_tracks_vec(&lib),
        "settings": settings
    })
}

#[tauri::command]
pub async fn library_scan(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    if state
        .scanning
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Ok(json!({ "busy": true }));
    }

    struct ScanGuard<'a>(&'a std::sync::atomic::AtomicBool);
    impl<'a> Drop for ScanGuard<'a> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _guard = ScanGuard(&state.scanning);

    let folders: Vec<String> = state
        .settings
        .read()
        .get("folders")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let existing_val = state.library.read();
    let existing: HashMap<String, Value> = existing_val
        .get("tracks")
        .and_then(|v| v.as_object())
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let cloud_tracks: Vec<Value> = existing
        .values()
        .filter(|t| {
            let p = t.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let cloud = t.get("cloud").and_then(|v| v.as_bool()).unwrap_or(false);
            p.starts_with("gdrive://") || cloud
        })
        .cloned()
        .collect();

    let covers_dir = state.covers_dir.clone();
    let app_c = app.clone();
    let res = tokio::task::spawn_blocking(move || {
        scanner::scan(&folders, &existing, &covers_dir, |done, total, current| {
            let _ = app_c.emit(
                "scan:progress",
                json!({ "done": done, "total": total, "current": current }),
            );
        })
    })
    .await
    .map_err(|e| e.to_string())?;

    let mut merged = cloud_tracks;
    merged.extend(res.tracks);

    state.library.update(|lib| {
        let mut map = Map::new();
        for t in &merged {
            if let Some(id) = t.get("id").and_then(|v| v.as_str()) {
                map.insert(id.to_string(), t.clone());
            }
        }
        if let Some(obj) = lib.as_object_mut() {
            obj.insert("tracks".to_string(), Value::Object(map));
        }
    });
    state.library.flush();

    Ok(json!({
        "tracks": merged,
        "failed": res.failed,
        "offline": res.offline
    }))
}

#[tauri::command]
pub async fn library_add_folder(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Pilih folder musik")
            .blocking_pick_folders()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(paths) = picked else {
        return Ok(json!({ "added": 0, "settings": state.settings.read() }));
    };

    let mut added = 0usize;
    state.settings.update(|s| {
        let Some(obj) = s.as_object_mut() else { return };
        if !obj.get("folders").map(|v| v.is_array()).unwrap_or(false) {
            obj.insert("folders".to_string(), json!([]));
        }
        if let Some(arr) = obj.get_mut("folders").and_then(|v| v.as_array_mut()) {
            let mut set: HashSet<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(|x| x.to_string()))
                .collect();
            for fp in paths {
                let p_str = fp
                    .into_path()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !p_str.is_empty() && set.insert(p_str.clone()) {
                    arr.push(json!(p_str));
                    added += 1;
                }
            }
        }
    });
    state.settings.flush();

    Ok(json!({ "added": added, "settings": state.settings.read() }))
}

#[tauri::command]
pub fn library_remove_folder(state: State<'_, AppState>, folder: String) -> Value {
    state.settings.update(|s| {
        if let Some(arr) = s.get_mut("folders").and_then(|v| v.as_array_mut()) {
            arr.retain(|v| v.as_str() != Some(&folder));
        }
    });
    state.library.update(|lib| {
        if let Some(map) = lib.get_mut("tracks").and_then(|v| v.as_object_mut()) {
            map.retain(|_, t| {
                let p = t.get("path").and_then(|v| v.as_str()).unwrap_or("");
                !p.starts_with(&folder)
            });
        }
    });
    state.settings.flush();
    state.library.flush();

    let lib_val = state.library.read();
    json!({
        "tracks": all_tracks_vec(&lib_val),
        "settings": state.settings.read()
    })
}

#[tauri::command]
pub async fn tracks_update(state: State<'_, AppState>, payload: Value) -> Result<Value, String> {
    let ids: Vec<String> = payload
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let patch = payload.get("patch").cloned().unwrap_or_else(|| json!({}));
    let write_file = payload
        .get("writeFile")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let lib = state.library.clone();
    let res = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut written = 0usize;
        let mut skipped = Vec::new();

        lib.update(|data| {
            let Some(map) = data.get_mut("tracks").and_then(|v| v.as_object_mut()) else {
                return;
            };
            for id in ids {
                let Some(t) = map.get_mut(&id) else {
                    continue;
                };
                apply_patch(t, &patch);
                if write_file {
                    let r = write_to_file(t, &patch);
                    if r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                        let w_len = r
                            .get("written")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len())
                            .unwrap_or(0);
                        let has_cov = patch
                            .get("cover")
                            .and_then(|v| v.as_str())
                            .map(|s| !s.is_empty())
                            .unwrap_or(false);
                        if w_len > 0 || has_cov {
                            written += 1;
                        }
                    } else {
                        let tp = t.get("path").and_then(|v| v.as_str()).unwrap_or("");
                        let name = Path::new(tp)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        skipped.push(name);
                    }
                }
                out.push(t.clone());
            }
        });
        lib.save_debounced(400);
        json!({ "tracks": out, "written": written, "skipped": skipped })
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(res)
}

#[tauri::command]
pub async fn cover_pick(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Pilih gambar sampul")
            .add_filter("Gambar", &["jpg", "jpeg", "png", "webp"])
            .blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(fp) = picked else {
        return Ok(Value::Null);
    };
    let Ok(path) = fp.into_path() else {
        return Ok(Value::Null);
    };
    let covers_dir = state.covers_dir.clone();
    match import_cover(&path, &covers_dir) {
        Ok(dest) => Ok(json!(dest)),
        Err(_) => Ok(Value::Null),
    }
}

#[tauri::command]
pub fn settings_set(app: AppHandle, state: State<'_, AppState>, partial: Value) -> bool {
    let mut has_shortcuts = false;
    state.settings.update(|s| {
        let Some(obj) = s.as_object_mut() else {
            return;
        };
        if let Some(p_obj) = partial.as_object() {
            for (k, v) in p_obj {
                if k == "shortcuts" {
                    has_shortcuts = true;
                    let mut merged = match default_shortcuts() {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    };
                    if let Some(cur_sc) = obj.get("shortcuts").and_then(|x| x.as_object()) {
                        for (ck, cv) in cur_sc {
                            merged.insert(ck.clone(), cv.clone());
                        }
                    }
                    if let Some(new_sc) = v.as_object() {
                        for (nk, nv) in new_sc {
                            merged.insert(nk.clone(), nv.clone());
                        }
                    }
                    obj.insert("shortcuts".to_string(), Value::Object(merged));
                } else {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
    });
    state.settings.save_debounced(400);
    if has_shortcuts {
        register_global_shortcuts(&app, &state);
    }
    true
}

#[tauri::command]
pub fn shortcuts_get(state: State<'_, AppState>) -> Value {
    let s = state.settings.read();
    merged_shortcuts(&s)
}

#[tauri::command]
pub fn shortcuts_reset(app: AppHandle, state: State<'_, AppState>) -> Value {
    let def = default_shortcuts();
    state.settings.update(|s| {
        if let Some(obj) = s.as_object_mut() {
            obj.insert("shortcuts".to_string(), def.clone());
        }
    });
    state.settings.save_debounced(400);
    register_global_shortcuts(&app, &state);
    def
}

#[tauri::command]
pub fn shell_reveal(app: AppHandle, file: String) {
    let _ = app.opener().reveal_item_in_dir(file);
}

#[tauri::command]
pub fn shell_open_external(app: AppHandle, url: String) -> bool {
    let t = url.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        let _ = app.opener().open_url(t, None::<&str>);
        return true;
    }
    false
}

#[tauri::command]
pub fn win_minimize(app: AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.minimize();
    }
}

#[tauri::command]
pub fn win_close(app: AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
}

#[tauri::command]
pub async fn ab_status(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let transcode = state.transcode.clone();
    let ab_dir = state.ab_cache_dir.clone();
    tokio::task::spawn_blocking(move || transcode.status(&app, &ab_dir))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn ab_presets(state: State<'_, AppState>) -> Value {
    state.transcode.preset_list()
}

#[tauri::command]
pub async fn ab_prepare(
    app: AppHandle,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<Value, String> {
    let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let preset = payload.get("preset").and_then(|v| v.as_str()).unwrap_or("");
    let lib = state.library.read();
    let Some(track) = lib.get("tracks").and_then(|m| m.get(id)).cloned() else {
        return Ok(json!({ "ok": false, "error": "Lagu tidak ditemukan di pustaka." }));
    };
    Ok(state
        .transcode
        .prepare(&app, &track, preset, &state.ab_cache_dir)
        .await)
}

#[tauri::command]
pub fn ab_cancel(state: State<'_, AppState>) -> bool {
    state.transcode.cancel()
}

#[tauri::command]
pub async fn ab_clear(state: State<'_, AppState>) -> Result<Value, String> {
    Ok(state.transcode.clear_cache(&state.ab_cache_dir).await)
}

#[tauri::command]
pub async fn ytdl_status(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let ytdl = state.ytdl.clone();
    tokio::task::spawn_blocking(move || ytdl.status(&app))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn ytdl_info(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
) -> Result<Value, String> {
    Ok(state.ytdl.get_info(&app, &url).await)
}

#[tauri::command]
pub async fn ytdl_download(
    app: AppHandle,
    state: State<'_, AppState>,
    payload: Value,
) -> Result<Value, String> {
    let url = payload
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let format = payload
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("mp3")
        .to_string();
    let dest_opt = payload
        .get("destDir")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let target_dir = dest_opt.unwrap_or_else(|| {
        let s = state.settings.read();
        s.get("folders")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .filter(|x| !x.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::audio_dir)
            .unwrap_or_else(|| app.path().audio_dir().unwrap_or_else(|_| PathBuf::from(".")))
    });

    let app_c = app.clone();
    let res = state
        .ytdl
        .download(&app, &url, &format, &target_dir, move |p| {
            let _ = app_c.emit("ytdl:progress", p);
        })
        .await;

    if res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let target_str = target_dir.to_string_lossy().to_string();
        state.settings.update(|s| {
            if let Some(obj) = s.as_object_mut() {
                if !obj.get("folders").map(|v| v.is_array()).unwrap_or(false) {
                    obj.insert("folders".to_string(), json!([]));
                }
                if let Some(arr) = obj.get_mut("folders").and_then(|v| v.as_array_mut()) {
                    if !arr.iter().any(|x| x.as_str() == Some(&target_str)) {
                        arr.push(json!(target_str));
                    }
                }
            }
        });
        state.settings.flush();
    }

    Ok(res)
}

#[tauri::command]
pub fn ytdl_cancel(state: State<'_, AppState>) -> bool {
    state.ytdl.cancel()
}

#[tauri::command]
pub fn ytdl_default_folder(app: AppHandle, state: State<'_, AppState>) -> String {
    let s = state.settings.read();
    s.get("folders")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
        .or_else(|| dirs::audio_dir().map(|p| p.to_string_lossy().to_string()))
        .or_else(|| {
            app.path()
                .audio_dir()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        })
        .unwrap_or_default()
}

#[tauri::command]
pub fn gdrive_status(state: State<'_, AppState>) -> Value {
    state.gdrive.get_stats()
}

#[tauri::command]
pub fn gdrive_save_url(state: State<'_, AppState>, url: String) -> Value {
    state.settings.update(|s| {
        let Some(obj) = s.as_object_mut() else { return };
        obj.insert("gdriveFolderUrl".to_string(), json!(url));
        if !obj
            .get("gdriveFolderUrls")
            .map(|v| v.is_array())
            .unwrap_or(false)
        {
            obj.insert("gdriveFolderUrls".to_string(), json!([]));
        }
        if !url.is_empty() {
            if let Some(arr) = obj
                .get_mut("gdriveFolderUrls")
                .and_then(|v| v.as_array_mut())
            {
                if !arr.iter().any(|x| x.as_str() == Some(&url)) {
                    arr.push(json!(url));
                }
            }
        }
    });
    state.settings.save_debounced(400);
    state.gdrive.get_stats()
}

#[tauri::command]
pub fn gdrive_add_url(state: State<'_, AppState>, url: String) -> Value {
    let clean = url.trim().to_string();
    if clean.is_empty() {
        return state.gdrive.get_stats();
    }
    state.settings.update(|s| {
        let Some(obj) = s.as_object_mut() else { return };
        if !obj
            .get("gdriveFolderUrls")
            .map(|v| v.is_array())
            .unwrap_or(false)
        {
            let prev = obj
                .get("gdriveFolderUrl")
                .and_then(|v| v.as_str())
                .filter(|x| !x.is_empty())
                .map(|x| vec![json!(x)])
                .unwrap_or_default();
            obj.insert("gdriveFolderUrls".to_string(), Value::Array(prev));
        }
        if let Some(arr) = obj
            .get_mut("gdriveFolderUrls")
            .and_then(|v| v.as_array_mut())
        {
            if !arr.iter().any(|x| x.as_str() == Some(&clean)) {
                arr.push(json!(clean));
            }
        }
        let has_primary = obj
            .get("gdriveFolderUrl")
            .and_then(|v| v.as_str())
            .map(|x| !x.is_empty())
            .unwrap_or(false);
        if !has_primary {
            obj.insert("gdriveFolderUrl".to_string(), json!(clean));
        }
    });
    state.settings.save_debounced(400);
    state.gdrive.get_stats()
}

#[tauri::command]
pub fn gdrive_remove_url(state: State<'_, AppState>, url: String) -> Value {
    state.settings.update(|s| {
        let Some(obj) = s.as_object_mut() else { return };
        if !obj
            .get("gdriveFolderUrls")
            .map(|v| v.is_array())
            .unwrap_or(false)
        {
            let prev = obj
                .get("gdriveFolderUrl")
                .and_then(|v| v.as_str())
                .filter(|x| !x.is_empty())
                .map(|x| vec![json!(x)])
                .unwrap_or_default();
            obj.insert("gdriveFolderUrls".to_string(), Value::Array(prev));
        }
        let first = if let Some(arr) = obj
            .get_mut("gdriveFolderUrls")
            .and_then(|v| v.as_array_mut())
        {
            arr.retain(|x| x.as_str() != Some(&url));
            arr.first()
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };
        if obj.get("gdriveFolderUrl").and_then(|v| v.as_str()) == Some(&url) {
            obj.insert("gdriveFolderUrl".to_string(), json!(first));
        }
    });
    state.settings.save_debounced(400);
    state.gdrive.get_stats()
}

#[tauri::command]
pub fn gdrive_set_max_cache(state: State<'_, AppState>, max: Value) -> Value {
    let parsed = max
        .as_i64()
        .or_else(|| max.as_str().and_then(|s| s.parse::<i64>().ok()));
    if let Some(num) = parsed {
        if (10..=5000).contains(&num) {
            state.settings.update(|s| {
                if let Some(obj) = s.as_object_mut() {
                    obj.insert("gdriveMaxCache".to_string(), json!(num));
                }
            });
            state.settings.save_debounced(400);
            state.gdrive.evict_if_needed(Some(num as usize));
        }
    }
    state.gdrive.get_stats()
}

#[tauri::command]
pub async fn gdrive_sync(
    app: AppHandle,
    state: State<'_, AppState>,
    url: Option<String>,
) -> Result<Value, String> {
    let urls = if let Some(u) = url.filter(|s| !s.trim().is_empty()) {
        state.settings.update(|s| {
            let Some(obj) = s.as_object_mut() else { return };
            if !obj
                .get("gdriveFolderUrls")
                .map(|v| v.is_array())
                .unwrap_or(false)
            {
                obj.insert("gdriveFolderUrls".to_string(), json!([]));
            }
            if let Some(arr) = obj
                .get_mut("gdriveFolderUrls")
                .and_then(|v| v.as_array_mut())
            {
                if !arr.iter().any(|x| x.as_str() == Some(&u)) {
                    arr.push(json!(u));
                }
            }
            obj.insert("gdriveFolderUrl".to_string(), json!(u));
        });
        state.settings.save_debounced(400);
        Some(vec![u])
    } else {
        None
    };

    Ok(state.gdrive.sync_all(&app, urls).await)
}

#[tauri::command]
pub fn gdrive_clear_cache(state: State<'_, AppState>) -> Value {
    state.gdrive.clear_cache()
}

#[tauri::command]
pub fn gdrive_open_folder(app: AppHandle, state: State<'_, AppState>, folder_type: String) {
    state.gdrive.open_folder(&app, &folder_type);
}

#[tauri::command]
pub async fn gdrive_prefetch(
    state: State<'_, AppState>,
    file_id: String,
    path: String,
) -> Result<(), String> {
    state.gdrive.prefetch(&file_id, &path);
    Ok(())
}

#[tauri::command]
pub fn gdrive_track_status(state: State<'_, AppState>, file_id: String) -> Value {
    state.gdrive.get_track_status(&file_id)
}

#[tauri::command]
pub async fn lyrics_get(state: State<'_, AppState>, payload: Value) -> Result<Value, String> {
    let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let online = payload
        .get("online")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let query = payload.get("query").and_then(|v| v.as_str());

    let lib = state.library.read();
    let Some(track) = lib.get("tracks").and_then(|m| m.get(id)).cloned() else {
        return Ok(json!({ "found": false }));
    };
    if !online && query.is_none() {
        if let Some(by_lang) = track
            .get("custom")
            .and_then(|c| c.get("lyrics"))
            .and_then(|l| l.as_object())
            .filter(|m| !m.is_empty())
        {
            return Ok(json!({ "manual": true, "byLang": by_lang }));
        }
    }
    Ok(lyrics::get(&track, &state.lyrics_cache_dir, online, query).await)
}

#[tauri::command]
pub fn lyrics_save_manual(state: State<'_, AppState>, payload: Value) -> Value {
    let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let lang = payload.get("lang").and_then(|v| v.as_str()).unwrap_or("id");
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");

    let mut found = false;
    state.library.update(|lib| {
        if let Some(t) = lib
            .get_mut("tracks")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(id))
            .and_then(|v| v.as_object_mut())
        {
            found = true;
            if !t.get("custom").map(|v| v.is_object()).unwrap_or(false) {
                t.insert("custom".to_string(), json!({}));
            }
            if let Some(c) = t.get_mut("custom").and_then(|v| v.as_object_mut()) {
                if !c.get("lyrics").map(|v| v.is_object()).unwrap_or(false) {
                    c.insert("lyrics".to_string(), json!({}));
                }
                if let Some(lyr) = c.get_mut("lyrics").and_then(|v| v.as_object_mut()) {
                    if !text.trim().is_empty() {
                        lyr.insert(lang.to_string(), json!(text));
                    } else {
                        lyr.remove(lang);
                    }
                }
            }
        }
    });
    if !found {
        return json!({ "ok": false });
    }
    state.library.save_debounced(400);
    json!({ "ok": true })
}

#[tauri::command]
pub fn playlist_list(state: State<'_, AppState>) -> Vec<Value> {
    sorted_playlists_vec(&state.playlists.read())
}

#[tauri::command]
pub fn playlist_create(state: State<'_, AppState>, name: Option<String>) -> Value {
    let now = now_ms();
    let r: u32 = rand::random();
    let id = format!("pl{:x}{:05x}", now, r & 0xfffff);
    let clean_name = name
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("Playlist baru")
        .to_string();
    let p = json!({
        "id": id,
        "name": clean_name,
        "trackIds": [],
        "created": now
    });
    state.playlists.update(|data| {
        if let Some(pls) = data.get_mut("playlists").and_then(|v| v.as_object_mut()) {
            pls.insert(id.clone(), p.clone());
        }
    });
    state.playlists.flush();
    p
}

#[tauri::command]
pub fn playlist_rename(state: State<'_, AppState>, id: String, name: String) -> Vec<Value> {
    let clean = name.trim().to_string();
    if !clean.is_empty() {
        state.playlists.update(|data| {
            if let Some(p) = data
                .get_mut("playlists")
                .and_then(|v| v.as_object_mut())
                .and_then(|m| m.get_mut(&id))
                .and_then(|v| v.as_object_mut())
            {
                p.insert("name".to_string(), json!(clean));
            }
        });
        state.playlists.flush();
    }
    sorted_playlists_vec(&state.playlists.read())
}

#[tauri::command]
pub fn playlist_delete(state: State<'_, AppState>, id: String) -> Vec<Value> {
    state.playlists.update(|data| {
        if let Some(pls) = data.get_mut("playlists").and_then(|v| v.as_object_mut()) {
            pls.remove(&id);
        }
    });
    state.playlists.flush();
    sorted_playlists_vec(&state.playlists.read())
}

#[tauri::command]
pub fn playlist_add_tracks(state: State<'_, AppState>, id: String, ids: Vec<String>) -> Value {
    let mut out = Value::Null;
    state.playlists.update(|data| {
        if let Some(p) = data
            .get_mut("playlists")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(&id))
            .and_then(|v| v.as_object_mut())
        {
            if !p.get("trackIds").map(|v| v.is_array()).unwrap_or(false) {
                p.insert("trackIds".to_string(), json!([]));
            }
            if let Some(arr) = p.get_mut("trackIds").and_then(|v| v.as_array_mut()) {
                let mut set: HashSet<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                for tid in ids {
                    if set.insert(tid.clone()) {
                        arr.push(json!(tid));
                    }
                }
            }
            out = Value::Object(p.clone());
        }
    });
    if !out.is_null() {
        state.playlists.flush();
    }
    out
}

#[tauri::command]
pub fn playlist_remove_track(state: State<'_, AppState>, id: String, track_id: String) -> Value {
    let mut out = Value::Null;
    state.playlists.update(|data| {
        if let Some(p) = data
            .get_mut("playlists")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(&id))
            .and_then(|v| v.as_object_mut())
        {
            if let Some(arr) = p.get_mut("trackIds").and_then(|v| v.as_array_mut()) {
                arr.retain(|v| v.as_str() != Some(&track_id));
            }
            out = Value::Object(p.clone());
        }
    });
    if !out.is_null() {
        state.playlists.flush();
    }
    out
}

#[tauri::command]
pub async fn playlist_set_cover(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<Value, String> {
    let current = state
        .playlists
        .read()
        .get("playlists")
        .and_then(|m| m.get(&id))
        .cloned();
    let Some(cur_pl) = current else {
        return Ok(Value::Null);
    };

    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Pilih gambar sampul playlist")
            .add_filter("Gambar", &["jpg", "jpeg", "png", "webp"])
            .blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(fp) = picked else {
        return Ok(cur_pl);
    };
    let Ok(path) = fp.into_path() else {
        return Ok(cur_pl);
    };
    let Ok(cover_dest) = import_cover(&path, &state.covers_dir) else {
        return Ok(cur_pl);
    };

    let mut updated = Value::Null;
    state.playlists.update(|data| {
        if let Some(p) = data
            .get_mut("playlists")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(&id))
            .and_then(|v| v.as_object_mut())
        {
            p.insert("cover".to_string(), json!(cover_dest));
            updated = Value::Object(p.clone());
        }
    });
    state.playlists.flush();
    Ok(updated)
}

#[tauri::command]
pub fn playlist_clear_cover(state: State<'_, AppState>, id: String) -> Value {
    let mut out = Value::Null;
    state.playlists.update(|data| {
        if let Some(p) = data
            .get_mut("playlists")
            .and_then(|v| v.as_object_mut())
            .and_then(|m| m.get_mut(&id))
            .and_then(|v| v.as_object_mut())
        {
            p.remove("cover");
            out = Value::Object(p.clone());
        }
    });
    if !out.is_null() {
        state.playlists.flush();
    }
    out
}

#[tauri::command]
pub fn stats_record_play(state: State<'_, AppState>, id: String) -> bool {
    let now = now_ms();
    state.stats.update(|st| {
        if let Some(tracks) = st.get_mut("tracks").and_then(|v| v.as_object_mut()) {
            let entry = tracks
                .entry(id)
                .or_insert_with(|| json!({ "count": 0, "ms": 0, "last": 0 }));
            if let Some(eo) = entry.as_object_mut() {
                let c = eo.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                eo.insert("count".to_string(), json!(c + 1));
                eo.insert("last".to_string(), json!(now));
            }
        }
    });
    state.stats.save_debounced(400);
    true
}

#[tauri::command]
pub fn stats_add_ms(state: State<'_, AppState>, id: String, ms: f64) -> bool {
    if ms <= 0.0 || !ms.is_finite() {
        return true;
    }
    state.stats.update(|st| {
        let cur_total = st.get("totalMs").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("totalMs".to_string(), json!(cur_total + ms));
        }
        if let Some(tracks) = st.get_mut("tracks").and_then(|v| v.as_object_mut()) {
            let entry = tracks
                .entry(id)
                .or_insert_with(|| json!({ "count": 0, "ms": 0, "last": 0 }));
            if let Some(eo) = entry.as_object_mut() {
                let cur_m = eo.get("ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
                eo.insert("ms".to_string(), json!(cur_m + ms));
            }
        }
    });
    state.stats.save_debounced(400);
    true
}

#[tauri::command]
pub fn stats_get(state: State<'_, AppState>) -> Value {
    let st = state.stats.read();
    json!({
        "totalMs": st.get("totalMs").cloned().unwrap_or(json!(0)),
        "tracks": st.get("tracks").cloned().unwrap_or_else(|| json!({}))
    })
}

#[tauri::command]
pub fn stats_reset(state: State<'_, AppState>) -> bool {
    state.stats.update(|st| {
        *st = json!({ "totalMs": 0, "tracks": {} });
    });
    state.stats.flush();
    true
}

#[tauri::command]
pub fn win_enter_mini(app: AppHandle, state: State<'_, AppState>, origin: Option<Origin>) {
    state.win_ctrl.enter_mini(&app, origin);
}

#[tauri::command]
pub fn win_exit_mini(app: AppHandle, state: State<'_, AppState>) {
    state.win_ctrl.exit_mini(&app);
}

#[tauri::command]
pub fn win_mini_menu(app: AppHandle, state: State<'_, AppState>, open: bool) {
    state.win_ctrl.set_mini_menu_height(&app, open);
}

#[tauri::command]
pub fn win_enter_island(app: AppHandle, state: State<'_, AppState>, origin: Option<Origin>) {
    let _ = origin;
    state.win_ctrl.enter_island(&app);
}

#[tauri::command]
pub fn win_island_expand(app: AppHandle, state: State<'_, AppState>, expanded: bool) {
    state.win_ctrl.set_island_expanded(&app, expanded);
}

#[tauri::command]
pub fn win_exit_island(app: AppHandle, state: State<'_, AppState>) {
    state.win_ctrl.exit_island(&app);
}

#[tauri::command]
pub fn win_drag_start(app: AppHandle, state: State<'_, AppState>) {
    state.win_ctrl.start_custom_drag(&app);
}

#[tauri::command]
pub fn win_drag_stop(app: AppHandle, state: State<'_, AppState>) {
    state.win_ctrl.stop_custom_drag(&app);
}

#[tauri::command]
pub fn remote_status(state: State<'_, AppState>) -> Value {
    state.remote.status_with_qr()
}

#[tauri::command]
pub async fn remote_toggle(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    if state.remote.is_running() {
        state.remote.stop().await;
    } else {
        let remote_port: u16 = std::env::var("ARMUSE_REMOTE_PORT")
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(4000);
        let ctx = RemoteContext {
            app,
            library: state.library.clone(),
            settings: state.settings.clone(),
            playlists: state.playlists.clone(),
            stats: state.stats.clone(),
            covers_dir: state.covers_dir.clone(),
            lyrics_cache_dir: state.lyrics_cache_dir.clone(),
            gdrive: state.gdrive.clone(),
            ytdl: state.ytdl.clone(),
            port: remote_port,
        };
        let _ = state.remote.start(ctx, remote_port).await;
    }
    Ok(state.remote.status_with_qr())
}

#[tauri::command]
pub async fn image_save(app: AppHandle, payload: Value) -> Result<Value, String> {
    let raw_name = payload
        .get("suggestedName")
        .and_then(|v| v.as_str())
        .unwrap_or("armuse-share.png");
    let safe_name: String = raw_name
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();

    let data: Vec<u8> = payload
        .get("data")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_u64().map(|n| n as u8))
                .collect()
        })
        .unwrap_or_default();

    let name_c = safe_name.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Simpan gambar")
            .set_file_name(&name_c)
            .add_filter("Gambar PNG", &["png"])
            .blocking_save_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(fp) = picked else {
        return Ok(json!({ "ok": false }));
    };
    let Ok(dest) = fp.into_path() else {
        return Ok(json!({ "ok": false }));
    };
    tokio::fs::write(&dest, data)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({ "ok": true, "path": dest.to_string_lossy().to_string() }))
}
