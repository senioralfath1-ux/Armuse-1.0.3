use std::sync::atomic::Ordering;
use tauri::{
    menu::{MenuBuilder, MenuItemBuilder},
    tray::{MouseButton, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager,
};
use tauri_plugin_opener::OpenerExt;

use crate::state::AppState;

pub fn setup_tray(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let open_item = MenuItemBuilder::with_id("open", "Buka Armuse").build(app)?;
    let island_item = MenuItemBuilder::with_id("island", "Mode Dynamic Island").build(app)?;
    let status_item = MenuItemBuilder::with_id("status", "Status Server HP: Port 4000 (Aktif)")
        .enabled(false)
        .build(app)?;
    let saweria_item = MenuItemBuilder::with_id(
        "saweria",
        "☕ Support via Saweria (saweria.co/alfaathhh)",
    )
    .build(app)?;
    let quit_item = MenuItemBuilder::with_id("quit", "Keluar Sepenuhnya (Quit)").build(app)?;

    let menu = MenuBuilder::new(app)
        .item(&open_item)
        .item(&island_item)
        .item(&status_item)
        .separator()
        .item(&saweria_item)
        .separator()
        .item(&quit_item)
        .build()?;

    let mut builder = TrayIconBuilder::with_id("armuse-tray")
        .menu(&menu)
        .tooltip("Armuse — Server HP Aktif (Port 4000)")
        .show_menu_on_left_click(false);

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder
        .on_menu_event(|app_handle, event| {
            let id = event.id().as_ref();
            let state = app_handle.state::<AppState>();
            match id {
                "open" => {
                    if let Some(win) = app_handle.get_webview_window("main") {
                        if state.win_ctrl.is_mini() || state.win_ctrl.is_island() {
                            state.win_ctrl.exit_mini(app_handle);
                        }
                        let _ = win.unminimize();
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                }
                "island" => {
                    if let Some(win) = app_handle.get_webview_window("main") {
                        let _ = win.unminimize();
                        let _ = win.show();
                        state.win_ctrl.enter_island(app_handle);
                    }
                }
                "saweria" => {
                    let _ = app_handle
                        .opener()
                        .open_url("https://saweria.co/alfaathhh", None::<&str>);
                }
                "quit" => {
                    state.is_quitting.store(true, Ordering::SeqCst);
                    state.library.flush();
                    state.settings.flush();
                    state.playlists.flush();
                    state.stats.flush();
                    app_handle.exit(0);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                let app_handle = tray.app_handle();
                let state = app_handle.state::<AppState>();
                if let Some(win) = app_handle.get_webview_window("main") {
                    if state.win_ctrl.is_mini() || state.win_ctrl.is_island() {
                        state.win_ctrl.exit_mini(app_handle);
                    }
                    let _ = win.unminimize();
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
        })
        .build(app)?;

    Ok(())
}
