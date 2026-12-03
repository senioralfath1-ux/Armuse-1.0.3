use serde_json::{Map, Value};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::state::AppState;
use crate::store::default_shortcuts;

fn normalize_accel(raw: &str) -> String {
    let parts: Vec<String> = raw
        .split('+')
        .map(|part| {
            let p = part.trim();
            match p {
                "CommandOrControl" => "CmdOrControl".to_string(),
                "Left" => "ArrowLeft".to_string(),
                "Right" => "ArrowRight".to_string(),
                "Up" => "ArrowUp".to_string(),
                "Down" => "ArrowDown".to_string(),
                "Plus" => "Equal".to_string(),
                other => other.to_string(),
            }
        })
        .collect();
    parts.join("+")
}

pub fn merged_shortcuts(settings_val: &Value) -> Value {
    let mut base = match default_shortcuts() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if let Some(sc) = settings_val.get("shortcuts").and_then(|v| v.as_object()) {
        for (k, v) in sc {
            base.insert(k.clone(), v.clone());
        }
    }
    Value::Object(base)
}

pub fn register_global_shortcuts(app: &AppHandle, state: &AppState) {
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();

    let settings = state.settings.read();
    let sc = merged_shortcuts(&settings);
    if sc.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return;
    }

    let reg = |key: &str, action: &'static str| {
        let Some(accel) = sc.get(key).and_then(|v| v.as_str()) else {
            return;
        };
        let trimmed = accel.trim();
        if trimmed.is_empty() {
            return;
        }
        let norm = normalize_accel(trimmed);
        let Ok(shortcut) = norm.parse::<Shortcut>() else {
            eprintln!("[GlobalShortcut] Format tidak dikenal: {trimmed}");
            return;
        };
        if let Err(e) = gs.on_shortcut(shortcut, move |app_handle, _sc, event| {
            if event.state != ShortcutState::Pressed {
                return;
            }
            let st = app_handle.state::<AppState>();
            match action {
                "toggle-island" => {
                    if let Some(win) = app_handle.get_webview_window("main") {
                        if st.win_ctrl.is_island() {
                            st.win_ctrl.exit_island(app_handle);
                            let _ = win.unminimize();
                            let _ = win.show();
                            let _ = win.set_focus();
                        } else {
                            if st.win_ctrl.is_mini() {
                                st.win_ctrl.exit_mini(app_handle);
                            }
                            let _ = win.unminimize();
                            let _ = win.show();
                            st.win_ctrl.enter_island(app_handle);
                        }
                    }
                }
                "toggle-mini" => {
                    if let Some(win) = app_handle.get_webview_window("main") {
                        if st.win_ctrl.is_mini() {
                            st.win_ctrl.exit_mini(app_handle);
                            let _ = win.unminimize();
                            let _ = win.show();
                            let _ = win.set_focus();
                        } else {
                            if st.win_ctrl.is_island() {
                                st.win_ctrl.exit_island(app_handle);
                            }
                            let _ = win.unminimize();
                            let _ = win.show();
                            st.win_ctrl.enter_mini(app_handle, None);
                        }
                    }
                }
                "play-pause" => {
                    let _ = app_handle.emit("shortcut:action", "play-pause");
                }
                "next" => {
                    let _ = app_handle.emit("shortcut:action", "next");
                }
                "prev" => {
                    let _ = app_handle.emit("shortcut:action", "prev");
                }
                "toggle-window" => {
                    if let Some(win) = app_handle.get_webview_window("main") {
                        let visible = win.is_visible().unwrap_or(false);
                        let focused = win.is_focused().unwrap_or(false);
                        if visible && focused && !st.win_ctrl.is_mini() && !st.win_ctrl.is_island()
                        {
                            let _ = win.hide();
                        } else {
                            if st.win_ctrl.is_mini() || st.win_ctrl.is_island() {
                                st.win_ctrl.exit_mini(app_handle);
                            }
                            let _ = win.unminimize();
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                }
                _ => {}
            }
        }) {
            eprintln!("[GlobalShortcut] Gagal mendaftarkan {trimmed}: {e}");
        }
    };

    reg("toggleIsland", "toggle-island");
    reg("toggleMini", "toggle-mini");
    reg("playPause", "play-pause");
    reg("nextTrack", "next");
    reg("prevTrack", "prev");
    reg("toggleWindow", "toggle-window");
}
