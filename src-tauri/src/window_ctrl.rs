use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

const MINI_W: f64 = 480.0;
const MINI_H: f64 = 112.0;
const MINI_MENU_EXTRA: f64 = 214.0;
const ISLAND_COLLAPSED_W: f64 = 486.0;
const ISLAND_COLLAPSED_H: f64 = 68.0;
const ISLAND_EXPANDED_W: f64 = 584.0;
const ISLAND_EXPANDED_H: f64 = 266.0;

#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug)]
struct WorkArea {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: f64,
}

#[derive(Debug, Deserialize)]
pub struct Origin {
    pub x: f64,
    pub y: f64,
}

struct CtrlInner {
    saved_bounds: Option<Bounds>,
    mini_mode: bool,
    island_mode: bool,
    island_expanded: bool,
    island_docked: bool,
    mini_extra: i32,
    anim_task: Option<JoinHandle<()>>,
    drag_task: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct WindowController {
    inner: Arc<Mutex<CtrlInner>>,
}

impl WindowController {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(CtrlInner {
                saved_bounds: None,
                mini_mode: false,
                island_mode: false,
                island_expanded: false,
                island_docked: true,
                mini_extra: 0,
                anim_task: None,
                drag_task: None,
            })),
        }
    }

    pub fn is_mini(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).mini_mode
    }

    pub fn is_island(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).island_mode
    }

    fn cancel_anim(&self) {
        if let Some(h) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .anim_task
            .take()
        {
            h.abort();
        }
    }

    fn cancel_drag(&self) {
        if let Some(h) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drag_task
            .take()
        {
            h.abort();
        }
    }

    fn set_compact_min_size(win: &WebviewWindow, compact: bool) {
        let min_sz = if compact {
            tauri::LogicalSize::new(180.0, 44.0)
        } else {
            tauri::LogicalSize::new(980.0, 620.0)
        };
        let _ = win.set_min_size(Some(min_sz));
    }

    fn animate_bounds(
        &self,
        app: &AppHandle,
        win: WebviewWindow,
        target: Bounds,
        duration_ms: u64,
        spring_overshoot: f64,
        on_done: Option<Box<dyn FnOnce(&WebviewWindow) + Send + 'static>>,
    ) {
        self.cancel_anim();
        let Some(start) = get_bounds(&win) else {
            if let Some(cb) = on_done {
                let app_cb = app.clone();
                let win_cb = win.clone();
                let _ = app_cb.run_on_main_thread(move || cb(&win_cb));
            }
            return;
        };
        let inner_arc = self.inner.clone();
        let app_c = app.clone();
        let mut on_done_opt = on_done;
        let handle = tauri::async_runtime::spawn(async move {
            let t0 = Instant::now();
            let dur = Duration::from_millis(duration_ms.max(1));
            loop {
                let elapsed = t0.elapsed();
                let t = (elapsed.as_secs_f64() / dur.as_secs_f64()).min(1.0);
                let e = if spring_overshoot > 0.0 && t < 1.0 {
                    let c1 = spring_overshoot;
                    let c3 = c1 + 1.0;
                    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
                } else {
                    1.0 - (1.0 - t).powf(4.2)
                };

                if t >= 1.0 {
                    let win_end = win.clone();
                    let cb_opt = on_done_opt.take();
                    let _ = app_c.run_on_main_thread(move || {
                        set_bounds(&win_end, target);
                        if let Some(cb) = cb_opt {
                            cb(&win_end);
                        }
                    });
                    break;
                }

                let bx = (start.x as f64 + (target.x - start.x) as f64 * e).round() as i32;
                let by = (start.y as f64 + (target.y - start.y) as f64 * e).round() as i32;
                let bw = (start.width as f64 + (target.width - start.width) as f64 * e)
                    .round()
                    .max(120.0) as i32;
                let bh = (start.height as f64 + (target.height - start.height) as f64 * e)
                    .round()
                    .max(36.0) as i32;

                let win_step = win.clone();
                let _ = app_c.run_on_main_thread(move || {
                    set_bounds(
                        &win_step,
                        Bounds {
                            x: bx,
                            y: by,
                            width: bw,
                            height: bh,
                        },
                    );
                });

                tokio::time::sleep(Duration::from_millis(16)).await;
            }
            if let Ok(mut g) = inner_arc.lock() {
                g.anim_task = None;
            }
        });
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .anim_task = Some(handle);
    }

    pub fn enter_mini(&self, app: &AppHandle, origin: Option<Origin>) {
        let Some(win) = app.get_webview_window("main") else {
            return;
        };
        let (was_mini, was_island, saved) = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.mini_mode, g.island_mode, g.saved_bounds)
        };
        if was_mini && !was_island {
            return;
        }
        let mut new_saved = saved;
        if !was_mini && !was_island {
            if win.is_maximized().unwrap_or(false) {
                let _ = win.unmaximize();
            }
            new_saved = get_bounds(&win);
        }

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.saved_bounds = new_saved;
            g.mini_mode = true;
            g.island_mode = false;
            g.island_expanded = false;
            g.mini_extra = 0;
        }

        Self::set_compact_min_size(&win, true);
        let _ = win.set_resizable(false);
        let _ = win.set_always_on_top(true);
        let _ = app.emit("win:mode-changing", "mini");

        let ref_b = new_saved.or_else(|| get_bounds(&win)).unwrap_or(Bounds {
            x: 100,
            y: 80,
            width: 1280,
            height: 800,
        });
        let wa = work_area_for_point(&win, ref_b.x, ref_b.y);
        let mw = (MINI_W * wa.scale).round() as i32;
        let mh = (MINI_H * wa.scale).round() as i32;
        let pad = (16.0 * wa.scale).round() as i32;

        let (mut x, mut y) = if let Some(orig) = origin.filter(|o| o.x.is_finite() && o.y.is_finite()) {
            let ox = (orig.x * wa.scale).round() as i32;
            let oy = (orig.y * wa.scale).round() as i32;
            (ox - mw / 2, oy - mh / 2)
        } else {
            (wa.x + wa.width - mw - pad, wa.y + wa.height - mh - pad)
        };

        x = x.max(wa.x).min(wa.x + wa.width - mw);
        y = y.max(wa.y).min(wa.y + wa.height - mh);

        self.animate_bounds(
            app,
            win,
            Bounds {
                x,
                y,
                width: mw,
                height: mh,
            },
            290,
            0.32,
            Some(Box::new(|w| {
                Self::set_compact_min_size(w, true);
                let _ = w.set_always_on_top(true);
            })),
        );
    }

    pub fn set_mini_menu_height(&self, app: &AppHandle, open: bool) {
        let Some(win) = app.get_webview_window("main") else {
            return;
        };
        let extra_logical = if open { MINI_MENU_EXTRA as i32 } else { 0 };
        let (is_mini, is_island, cur_extra) = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.mini_mode, g.island_mode, g.mini_extra)
        };
        if !is_mini || is_island || extra_logical == cur_extra {
            return;
        }
        let Some(b) = get_bounds(&win) else {
            return;
        };
        let wa = work_area_for_point(&win, b.x, b.y);
        let mini_h = (MINI_H * wa.scale).round() as i32;
        let extra_px = ((extra_logical as f64) * wa.scale).round() as i32;
        let wanted = mini_h + extra_px;
        let max_height = mini_h.max((b.y + b.height) - wa.y);
        let height = wanted.min(max_height);
        let y = (b.y + b.height) - height;

        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mini_extra = extra_logical;
        self.animate_bounds(
            app,
            win,
            Bounds {
                x: b.x,
                y,
                width: b.width,
                height,
            },
            190,
            0.35,
            None,
        );
    }

    fn compute_island_bounds(win: &WebviewWindow, saved: Option<Bounds>, expanded: bool) -> Bounds {
        let ref_b = get_bounds(win).or(saved).unwrap_or(Bounds {
            x: 100,
            y: 80,
            width: 1280,
            height: 800,
        });
        let wa = work_area_for_point(win, ref_b.x + ref_b.width / 2, ref_b.y);
        let logical_wa_w = (wa.width as f64) / wa.scale;
        let dyn_scale = (logical_wa_w / 1536.0).clamp(0.95, 1.18);
        let base_w = if expanded {
            ISLAND_EXPANDED_W
        } else {
            ISLAND_COLLAPSED_W
        };
        let base_h = if expanded {
            ISLAND_EXPANDED_H
        } else {
            ISLAND_COLLAPSED_H
        };
        let w = (base_w * dyn_scale * wa.scale).round() as i32;
        let h = (base_h * wa.scale).round() as i32;
        let x = wa.x + (wa.width - w) / 2;
        let y = wa.y;
        Bounds {
            x,
            y,
            width: w,
            height: h,
        }
    }

    pub fn enter_island(&self, app: &AppHandle) {
        let Some(win) = app.get_webview_window("main") else {
            return;
        };
        let (was_mini, was_island, saved) = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.mini_mode, g.island_mode, g.saved_bounds)
        };
        if was_island {
            return;
        }
        let mut new_saved = saved;
        if !was_mini && !was_island {
            if win.is_maximized().unwrap_or(false) {
                let _ = win.unmaximize();
            }
            new_saved = get_bounds(&win);
        }

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.saved_bounds = new_saved;
            g.mini_mode = false;
            g.island_mode = true;
            g.island_expanded = false;
            g.island_docked = true;
            g.mini_extra = 0;
        }

        Self::set_compact_min_size(&win, true);
        let _ = win.set_resizable(false);
        let _ = win.set_always_on_top(true);
        let _ = app.emit("win:mode-changing", "island");
        let _ = app.emit("win:island-dock", true);

        let target = Self::compute_island_bounds(&win, new_saved, false);
        self.animate_bounds(
            app,
            win,
            target,
            310,
            0.42,
            Some(Box::new(|w| {
                Self::set_compact_min_size(w, true);
                let _ = w.set_always_on_top(true);
            })),
        );
    }

    pub fn set_island_expanded(&self, app: &AppHandle, expanded: bool) {
        let Some(win) = app.get_webview_window("main") else {
            return;
        };
        let (is_island, cur_exp, docked) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.island_mode || g.island_expanded == expanded {
                return;
            }
            g.island_expanded = expanded;
            (g.island_mode, expanded, g.island_docked)
        };
        if !is_island {
            return;
        }

        let Some(cur) = get_bounds(&win) else {
            return;
        };
        let wa = work_area_for_point(&win, cur.x + cur.width / 2, cur.y);
        let logical_wa_w = (wa.width as f64) / wa.scale;
        let dyn_scale = (logical_wa_w / 1536.0).clamp(0.95, 1.18);
        let base_w = if cur_exp {
            ISLAND_EXPANDED_W
        } else {
            ISLAND_COLLAPSED_W
        };
        let base_h = if cur_exp {
            ISLAND_EXPANDED_H
        } else {
            ISLAND_COLLAPSED_H
        };
        let w = (base_w * dyn_scale * wa.scale).round() as i32;
        let h = (base_h * wa.scale).round() as i32;
        let pad4 = (4.0 * wa.scale).round() as i32;
        let pad8 = (8.0 * wa.scale).round() as i32;

        let center_x = cur.x + cur.width / 2;
        let mut x = center_x - w / 2;
        x = x.max(wa.x + pad4).min(wa.x + wa.width - w - pad4);
        let y = if docked {
            wa.y
        } else {
            cur.y.max(wa.y).min(wa.y + wa.height - h - pad8)
        };

        self.animate_bounds(
            app,
            win,
            Bounds {
                x,
                y,
                width: w,
                height: h,
            },
            if cur_exp { 280 } else { 240 },
            if cur_exp { 0.44 } else { 0.24 },
            None,
        );
    }

    pub fn exit_mini(&self, app: &AppHandle) {
        let Some(win) = app.get_webview_window("main") else {
            return;
        };
        let saved = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.mini_mode && !g.island_mode {
                return;
            }
            g.mini_mode = false;
            g.island_mode = false;
            g.island_expanded = false;
            g.mini_extra = 0;
            g.saved_bounds
        };

        let _ = win.set_always_on_top(false);
        let _ = app.emit("win:mode-changing", "full");

        let scale = win.scale_factor().unwrap_or(1.0);
        let target = saved.unwrap_or(Bounds {
            x: (100.0 * scale).round() as i32,
            y: (80.0 * scale).round() as i32,
            width: (1280.0 * scale).round() as i32,
            height: (800.0 * scale).round() as i32,
        });

        self.animate_bounds(
            app,
            win,
            target,
            300,
            0.22,
            Some(Box::new(|w| {
                Self::set_compact_min_size(w, false);
                let _ = w.set_resizable(true);
            })),
        );
    }

    pub fn exit_island(&self, app: &AppHandle) {
        self.exit_mini(app);
    }

    pub fn start_custom_drag(&self, app: &AppHandle) {
        let Some(win) = app.get_webview_window("main") else {
            return;
        };
        self.cancel_anim();
        self.cancel_drag();

        let Some(start_cur) = get_cursor_pos() else {
            return;
        };
        let Some(start_b) = get_bounds(&win) else {
            return;
        };
        let inner_arc = self.inner.clone();
        let app_c = app.clone();

        let handle = tauri::async_runtime::spawn(async move {
            let start_t = Instant::now();
            loop {
                if start_t.elapsed() > Duration::from_secs(10) || !is_left_button_down() {
                    break;
                }
                let Some(cur) = get_cursor_pos() else {
                    break;
                };
                let mut nx = start_b.x + (cur.0 - start_cur.0);
                let mut ny = start_b.y + (cur.1 - start_cur.1);
                let wa = work_area_for_point(&win, nx + start_b.width / 2, ny);
                nx = nx.max(wa.x).min(wa.x + wa.width - start_b.width);
                ny = ny.max(wa.y).min(wa.y + wa.height - start_b.height);

                let win_step = win.clone();
                let _ = app_c.run_on_main_thread(move || {
                    set_bounds(
                        &win_step,
                        Bounds {
                            x: nx,
                            y: ny,
                            width: start_b.width,
                            height: start_b.height,
                        },
                    );
                });

                let dock_change = {
                    let mut g = inner_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if g.island_mode {
                        let threshold = (10.0 * wa.scale).round() as i32;
                        let docked_now = ny <= wa.y + threshold;
                        if docked_now != g.island_docked {
                            g.island_docked = docked_now;
                            Some(docked_now)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(d) = dock_change {
                    let _ = app_c.emit("win:island-dock", d);
                }

                tokio::time::sleep(Duration::from_millis(8)).await;
            }
            if let Ok(mut g) = inner_arc.lock() {
                g.drag_task = None;
            }
        });

        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drag_task = Some(handle);
    }

    pub fn stop_custom_drag(&self, app: &AppHandle) {
        self.cancel_drag();
        let Some(win) = app.get_webview_window("main") else {
            return;
        };

        let (is_island, is_mini) = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.island_mode, g.mini_mode)
        };

        if is_island {
            let Some(cur) = get_bounds(&win) else {
                return;
            };
            let wa = work_area_for_point(&win, cur.x + cur.width / 2, cur.y);
            let snap = (14.0 * wa.scale).round() as i32;
            if cur.y <= wa.y + snap {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .island_docked = true;
                let _ = app.emit("win:island-dock", true);
                if cur.y != wa.y {
                    self.animate_bounds(
                        app,
                        win,
                        Bounds {
                            x: cur.x,
                            y: wa.y,
                            width: cur.width,
                            height: cur.height,
                        },
                        160,
                        0.0,
                        None,
                    );
                }
            } else {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .island_docked = false;
                let _ = app.emit("win:island-dock", false);
            }
        } else if !is_mini {
            let b = get_bounds(&win);
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .saved_bounds = b;
        }
    }
}

#[cfg(windows)]
fn get_bounds(win: &WebviewWindow) -> Option<Bounds> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let hwnd = win.hwnd().ok()?;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok = unsafe { GetWindowRect(hwnd.0 as _, &mut rect) };
    if ok == 0 || (rect.left <= -30000 && rect.top <= -30000) {
        return None;
    }
    Some(Bounds {
        x: rect.left,
        y: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    })
}

#[cfg(not(windows))]
fn get_bounds(win: &WebviewWindow) -> Option<Bounds> {
    let pos = win.outer_position().ok()?;
    let sz = win.outer_size().ok()?;
    Some(Bounds {
        x: pos.x,
        y: pos.y,
        width: sz.width as i32,
        height: sz.height as i32,
    })
}

#[cfg(windows)]
fn set_bounds(win: &WebviewWindow, b: Bounds) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
    if let Ok(hwnd) = win.hwnd() {
        unsafe {
            SetWindowPos(
                hwnd.0 as _,
                std::ptr::null_mut(),
                b.x,
                b.y,
                b.width,
                b.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

#[cfg(not(windows))]
fn set_bounds(win: &WebviewWindow, b: Bounds) {
    let _ = win.set_position(PhysicalPosition::new(b.x, b.y));
    let _ = win.set_size(PhysicalSize::new(b.width.max(120) as u32, b.height.max(36) as u32));
}

#[cfg(windows)]
fn get_cursor_pos() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut pt) } != 0 {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

#[cfg(not(windows))]
fn get_cursor_pos() -> Option<(i32, i32)> {
    None
}

#[cfg(windows)]
fn is_left_button_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    unsafe { (GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000) != 0 }
}

#[cfg(not(windows))]
fn is_left_button_down() -> bool {
    false
}

#[cfg(windows)]
fn work_area_for_point(win: &WebviewWindow, x: i32, y: i32) -> WorkArea {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let scale = win.scale_factor().unwrap_or(1.0);
    let hmon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(hmon, &mut mi) } != 0 {
        let rc = mi.rcWork;
        return WorkArea {
            x: rc.left,
            y: rc.top,
            width: rc.right - rc.left,
            height: rc.bottom - rc.top,
            scale,
        };
    }

    if let Ok(Some(mon)) = win.current_monitor() {
        let wa = mon.work_area();
        return WorkArea {
            x: wa.position.x,
            y: wa.position.y,
            width: wa.size.width as i32,
            height: wa.size.height as i32,
            scale: mon.scale_factor(),
        };
    }

    WorkArea {
        x: 0,
        y: 0,
        width: (1920.0 * scale) as i32,
        height: (1040.0 * scale) as i32,
        scale,
    }
}

#[cfg(not(windows))]
fn work_area_for_point(win: &WebviewWindow, _x: i32, _y: i32) -> WorkArea {
    let scale = win.scale_factor().unwrap_or(1.0);
    if let Ok(Some(mon)) = win.current_monitor() {
        let wa = mon.work_area();
        return WorkArea {
            x: wa.position.x,
            y: wa.position.y,
            width: wa.size.width as i32,
            height: wa.size.height as i32,
            scale: mon.scale_factor(),
        };
    }
    WorkArea {
        x: 0,
        y: 0,
        width: 1920,
        height: 1040,
        scale,
    }
}
