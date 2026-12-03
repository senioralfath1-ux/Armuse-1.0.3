pub mod audioformat;
pub mod commands;
pub mod gdrive;
pub mod lyrics;
pub mod media;
pub mod remote_server;
pub mod scanner;
pub mod shortcuts;
pub mod state;
pub mod store;
pub mod tags;
pub mod transcode;
pub mod tray;
pub mod window_ctrl;
pub mod ytdl;

use serde_json::json;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

use crate::gdrive::GdriveManager;
use crate::remote_server::{RemoteContext, RemoteServerManager};
use crate::shortcuts::register_global_shortcuts;
use crate::state::AppState;
use crate::store::{
    default_settings, migrate_from_legacy_if_needed, resolve_data_dir, JsonStore,
};
use crate::transcode::TranscodeManager;
use crate::tray::setup_tray;
use crate::window_ctrl::WindowController;
use crate::ytdl::YtdlManager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let msg = format!("[armuse-rust PANIC at {loc}] {payload}");
        eprintln!("{msg}");
        let log_dir = resolve_data_dir();
        let _ = fs::create_dir_all(&log_dir);
        let log_file = log_dir.join("panic.log");
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file)
        {
            use std::io::Write;
            let _ = writeln!(f, "{msg}");
        }
        prev_hook(info);
    }));

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let st = app.state::<AppState>();
                if st.win_ctrl.is_mini() || st.win_ctrl.is_island() {
                    st.win_ctrl.exit_mini(app);
                }
                let _ = win.unminimize();
                let _ = win.show();
                let _ = win.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            let dir = resolve_data_dir();
            migrate_from_legacy_if_needed(&dir);

            let covers_dir = dir.join("covers");
            let lyrics_cache_dir = dir.join("lyrics-cache");
            let ab_cache_dir = dir.join("ab-cache");
            let _ = fs::create_dir_all(&covers_dir);

            let library = JsonStore::new(dir.join("library.json"), json!({ "tracks": {} }));
            let settings = JsonStore::new(dir.join("settings.json"), default_settings());
            let playlists = JsonStore::new(dir.join("playlists.json"), json!({ "playlists": {} }));
            let stats = JsonStore::new(dir.join("stats.json"), json!({ "totalMs": 0, "tracks": {} }));

            library.load();
            settings.load();
            settings.update(|s| {
                let theme = s.get("theme").and_then(|v| v.as_str()).unwrap_or("dark");
                if theme == "glass-light" || theme == "glass-dark" {
                    if let Some(obj) = s.as_object_mut() {
                        obj.insert("theme".to_string(), json!("dark"));
                    }
                }
            });
            settings.flush();
            playlists.load();
            stats.load();

            let gdrive = GdriveManager::new(
                dir.clone(),
                settings.clone(),
                stats.clone(),
                library.clone(),
            );
            let (media_port, media_token) =
                tauri::async_runtime::block_on(media::start_media_server(gdrive.clone()))
                    .map_err(|e| Box::new(std::io::Error::new(std::io::ErrorKind::Other, e)))?;

            let remote = RemoteServerManager::new();
            let transcode = TranscodeManager::new();
            let ytdl = YtdlManager::new();
            let win_ctrl = WindowController::new();

            let state = AppState {
                user_data_dir: dir,
                covers_dir: covers_dir.clone(),
                lyrics_cache_dir: lyrics_cache_dir.clone(),
                ab_cache_dir,
                library: library.clone(),
                settings: settings.clone(),
                playlists: playlists.clone(),
                stats: stats.clone(),
                scanning: Arc::new(AtomicBool::new(false)),
                is_quitting: Arc::new(AtomicBool::new(false)),
                gdrive: gdrive.clone(),
                transcode,
                ytdl: ytdl.clone(),
                remote: remote.clone(),
                win_ctrl,
                media_port,
                media_token: media_token.clone(),
            };
            app.manage(state.clone());

            let remote_port: u16 = std::env::var("ARMUSE_REMOTE_PORT")
                .ok()
                .and_then(|v| v.trim().parse::<u16>().ok())
                .filter(|&p| p > 0)
                .unwrap_or(4000);

            let remote_ctx = RemoteContext {
                app: app.handle().clone(),
                library,
                settings: settings.clone(),
                playlists,
                stats,
                covers_dir,
                lyrics_cache_dir,
                gdrive,
                ytdl,
                port: remote_port,
            };
            tauri::async_runtime::spawn(async move {
                if let Err(e) = remote.start(remote_ctx, remote_port).await {
                    eprintln!("[RemoteServer] Start error: {e}");
                }
            });

            let s_val = settings.read();
            let theme = s_val
                .get("theme")
                .and_then(|v| v.as_str())
                .unwrap_or("dark")
                .to_string();
            let lang = s_val
                .get("lang")
                .and_then(|v| v.as_str())
                .unwrap_or("id")
                .to_string();

            let init_payload = json!({
                "theme": theme,
                "lang": lang,
                "mediaPort": media_port,
                "mediaToken": media_token
            });
            let init_script = format!("window.__ARMUSE_INIT__ = {};", init_payload);

            let win = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("Armuse")
                .inner_size(1280.0, 800.0)
                .min_inner_size(980.0, 620.0)
                .decorations(false)
                .transparent(true)
                .shadow(false)
                .additional_browser_args("--autoplay-policy=no-user-gesture-required")
                .initialization_script(&init_script)
                .build()?;

            let handle_for_close = app.handle().clone();
            win.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    let st = handle_for_close.state::<AppState>();
                    if !st.is_quitting.load(Ordering::SeqCst) {
                        api.prevent_close();
                        if let Some(w) = handle_for_close.get_webview_window("main") {
                            let _ = w.hide();
                        }
                    }
                }
            });

            if let Err(e) = setup_tray(app.handle()) {
                eprintln!("[Tray] Setup error: {e}");
            }
            register_global_shortcuts(app.handle(), &state);

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::library_load,
            commands::library_scan,
            commands::library_add_folder,
            commands::library_remove_folder,
            commands::tracks_update,
            commands::cover_pick,
            commands::settings_set,
            commands::shortcuts_get,
            commands::shortcuts_reset,
            commands::shell_reveal,
            commands::shell_open_external,
            commands::win_minimize,
            commands::win_close,
            commands::ab_status,
            commands::ab_presets,
            commands::ab_prepare,
            commands::ab_cancel,
            commands::ab_clear,
            commands::ytdl_status,
            commands::ytdl_info,
            commands::ytdl_download,
            commands::ytdl_cancel,
            commands::ytdl_default_folder,
            commands::gdrive_status,
            commands::gdrive_save_url,
            commands::gdrive_add_url,
            commands::gdrive_remove_url,
            commands::gdrive_set_max_cache,
            commands::gdrive_sync,
            commands::gdrive_clear_cache,
            commands::gdrive_open_folder,
            commands::gdrive_prefetch,
            commands::gdrive_track_status,
            commands::lyrics_get,
            commands::lyrics_save_manual,
            commands::playlist_list,
            commands::playlist_create,
            commands::playlist_rename,
            commands::playlist_delete,
            commands::playlist_add_tracks,
            commands::playlist_remove_track,
            commands::playlist_set_cover,
            commands::playlist_clear_cover,
            commands::stats_record_play,
            commands::stats_add_ms,
            commands::stats_get,
            commands::stats_reset,
            commands::win_enter_mini,
            commands::win_exit_mini,
            commands::win_mini_menu,
            commands::win_enter_island,
            commands::win_island_expand,
            commands::win_exit_island,
            commands::win_drag_start,
            commands::win_drag_stop,
            commands::remote_status,
            commands::remote_toggle,
            commands::image_save,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let RunEvent::ExitRequested { .. } | RunEvent::Exit = event {
                let st = app_handle.state::<AppState>();
                st.is_quitting.store(true, Ordering::SeqCst);
                let _ = app_handle.global_shortcut().unregister_all();
                st.library.flush();
                st.settings.flush();
                st.playlists.flush();
                st.stats.flush();
            }
        });
}
