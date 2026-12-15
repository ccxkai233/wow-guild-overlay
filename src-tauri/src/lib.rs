mod config;
mod win_native;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use config::{load_config, resolve_config_path, save_config as persist_config, OverlayConfig};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{crop_imm, resize, FilterType};
use image::{DynamicImage, ExtendedColorType, RgbaImage};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::Color;
use tauri::{
    AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, State, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tauri_plugin_opener::OpenerExt;

struct PendingCapture {
    capture_id: u64,
    image: RgbaImage,
    preview_data_url: String,
    vx: i32,
    vy: i32,
    width: u32,
    height: u32,
    revealed: bool,
}

struct ScreenshotStartGuard<'a>(&'a AppHandle);

impl Drop for ScreenshotStartGuard<'_> {
    fn drop(&mut self) {
        self.0
            .state::<AppState>()
            .screenshot_starting
            .store(false, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct RegisteredShortcuts {
    toggle: Option<Shortcut>,
    screenshot: Option<Shortcut>,
    click_through: Option<Shortcut>,
    tab_notes: Option<Shortcut>,
    tab_auction: Option<Shortcut>,
    tab_coords: Option<Shortcut>,
    tab_raids: Option<Shortcut>,
    tab_roster: Option<Shortcut>,
    toggle_wide: Option<Shortcut>,
}

enum ShortcutAction {
    None,
    Toggle,
    Screenshot,
    ClickThrough,
    OpenTab(&'static str),
    ToggleWide,
}

struct AppState {
    config: Mutex<OverlayConfig>,
    config_path: PathBuf,
    last_foreground_hwnd: Mutex<isize>,
    click_through: Mutex<bool>,
    active_tab: Mutex<String>,
    pending_capture: Mutex<Option<PendingCapture>>,
    shortcuts: Mutex<RegisteredShortcuts>,
    screenshot_starting: AtomicBool,
    next_capture_id: AtomicU64,
}

#[derive(Serialize)]
struct PendingScreenshotPayload {
    capture_id: u64,
    preview_data_url: String,
    width: u32,
    height: u32,
}

#[cfg(windows)]
fn window_hwnd_raw(win: &WebviewWindow) -> isize {
    win.hwnd().map(|h| h.0 as isize).unwrap_or(0)
}

#[cfg(not(windows))]
fn window_hwnd_raw(_win: &WebviewWindow) -> isize {
    0
}

fn is_own_hwnd(app: &AppHandle, hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    if win_native::is_hwnd_in_current_process(hwnd) {
        return true;
    }
    app.webview_windows()
        .values()
        .any(|w| window_hwnd_raw(w) == hwnd)
}

fn clear_external_foreground(app: &AppHandle) {
    let state = app.state::<AppState>();
    if let Ok(mut guard) = state.last_foreground_hwnd.lock() {
        *guard = 0;
    };
}

fn remember_external_foreground(app: &AppHandle) {
    let fg = win_native::get_foreground_hwnd();
    if fg != 0 && !is_own_hwnd(app, fg) {
        let state = app.state::<AppState>();
        if let Ok(mut guard) = state.last_foreground_hwnd.lock() {
            *guard = fg;
        };
    }
}

/// 仅当本程序窗口当前确实占据系统前台焦点时，才返回应归还焦点的外部窗口句柄；
/// 避免用户切到浏览器/微信等其他窗口后按快捷键隐藏悬浮窗时，把之前记录的魔兽世界强行拉回前台。
fn restore_target_if_own_foreground(app: &AppHandle) -> isize {
    let fg = win_native::get_foreground_hwnd();
    if !is_own_hwnd(app, fg) {
        return 0;
    }
    let state = app.state::<AppState>();
    let hwnd = state
        .last_foreground_hwnd
        .lock()
        .map(|g| *g)
        .unwrap_or(0);
    if hwnd != 0 && !is_own_hwnd(app, hwnd) {
        hwnd
    } else {
        0
    }
}

fn encode_rgba_as_jpeg_data_url(img: &RgbaImage, max_edge: u32, quality: u8) -> Result<String, String> {
    let (w, h) = img.dimensions();
    let resized: RgbaImage = if max_edge > 0 && (w > max_edge || h > max_edge) {
        let scale = (max_edge as f64) / (w.max(h) as f64);
        let nw = ((w as f64) * scale).round().max(1.0) as u32;
        let nh = ((h as f64) * scale).round().max(1.0) as u32;
        resize(img, nw, nh, FilterType::Triangle)
    } else {
        img.clone()
    };

    let rgb = DynamicImage::ImageRgba8(resized).to_rgb8();
    let mut out = Vec::with_capacity((rgb.width() as usize * rgb.height() as usize) / 4);
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode(rgb.as_raw(), rgb.width(), rgb.height(), ExtendedColorType::Rgb8)
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    Ok(format!("data:image/jpeg;base64,{}", BASE64.encode(&out)))
}

fn save_overlay_bounds(app: &AppHandle) {
    let Some(win) = app.get_webview_window("overlay") else {
        return;
    };
    let scale = win.scale_factor().unwrap_or(1.0).max(0.5);
    let pos = win.outer_position().ok();
    let size = win.inner_size().ok();
    let state = app.state::<AppState>();
    let mut cfg = match state.config.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if let Some(p) = pos {
        cfg.window_x = Some(p.x);
        cfg.window_y = Some(p.y);
    }
    if let Some(s) = size {
        let lw = ((s.width as f64) / scale).round() as u32;
        let lh = ((s.height as f64) / scale).round() as u32;
        if cfg.wide_mode {
            if lw >= 680 && lh >= 480 {
                cfg.wide_width = lw.clamp(680, 1600);
                cfg.wide_height = lh.clamp(480, 1200);
            }
        } else if lw >= 340 && lh >= 420 {
            cfg.window_width = lw.clamp(340, 1200);
            cfg.window_height = lh.clamp(420, 1200);
        }
    }
    let _ = persist_config(&state.config_path, &cfg);
}

fn apply_wide_mode_state(app: &AppHandle, wide: bool) -> bool {
    save_overlay_bounds(app);
    let (target_w, target_h) = {
        let state = app.state::<AppState>();
        let mut cfg = match state.config.lock() {
            Ok(g) => g,
            Err(_) => return wide,
        };
        cfg.wide_mode = wide;
        let dims = if wide {
            (cfg.wide_width.clamp(680, 1600), cfg.wide_height.clamp(480, 1200))
        } else {
            (
                cfg.window_width.clamp(340, 1200),
                cfg.window_height.clamp(420, 1200),
            )
        };
        let _ = persist_config(&state.config_path, &cfg);
        dims
    };

    if let Some(win) = app.get_webview_window("overlay") {
        let _ = win.set_size(LogicalSize::new(target_w as f64, target_h as f64));
        let scale = win.scale_factor().unwrap_or(1.0).max(0.5);
        let phys_w = ((target_w as f64) * scale).round() as i32;
        let phys_h = ((target_h as f64) * scale).round() as i32;
        if let (Some(p), Ok(Some(mon))) = (win.outer_position().ok(), win.current_monitor()) {
            let mp = mon.position();
            let ms = mon.size();
            let max_x = mp.x + (ms.width as i32) - phys_w - 12;
            let max_y = mp.y + (ms.height as i32) - phys_h - 48;
            let cx = p.x.min(max_x.max(mp.x)).max(mp.x);
            let cy = p.y.min(max_y.max(mp.y)).max(mp.y);
            if cx != p.x || cy != p.y {
                let _ = win.set_position(PhysicalPosition::new(cx, cy));
            }
        }
        let js = format!("window.WowOverlay && window.WowOverlay.setWideModeState({wide});");
        let _ = win.eval(&js);
    }
    wide
}

fn apply_click_through_state(app: &AppHandle, enabled: bool) {
    let restore_hwnd = if enabled {
        restore_target_if_own_foreground(app)
    } else {
        0
    };
    let state = app.state::<AppState>();
    if let Ok(mut g) = state.click_through.lock() {
        *g = enabled;
    }
    let opacity = state
        .config
        .lock()
        .map(|c| c.passthrough_opacity)
        .unwrap_or(0.72);
    if let Some(win) = app.get_webview_window("overlay") {
        let _ = win.set_ignore_cursor_events(enabled);
        let op_str = if enabled {
            format!("{:.2}", opacity.clamp(0.35, 0.95))
        } else {
            "1".to_string()
        };
        let js = format!(
            "document.documentElement.style.opacity='{op_str}'; window.WowOverlay && window.WowOverlay.setClickThroughState({enabled});"
        );
        let _ = win.eval(&js);
        if restore_hwnd != 0 {
            win_native::restore_foreground_hwnd(restore_hwnd);
        }
    }
}

fn ensure_overlay_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    if let Some(win) = app.get_webview_window("overlay") {
        return Ok(win);
    }
    let cfg = app
        .state::<AppState>()
        .config
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let url = cfg.build_overlay_url()?;
    let (init_w, init_h) = if cfg.wide_mode {
        (cfg.wide_width as f64, cfg.wide_height as f64)
    } else {
        (cfg.window_width as f64, cfg.window_height as f64)
    };
    let mut builder = WebviewWindowBuilder::new(app, "overlay", WebviewUrl::External(url))
        .title("艾泽拉斯酒馆悬浮窗")
        .inner_size(init_w, init_h)
        .min_inner_size(340.0, 420.0)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(true)
        .visible(false);

    if cfg.window_x.is_none() || cfg.window_y.is_none() {
        builder = builder.center();
    }

    let win = builder
        .build()
        .map_err(|e| format!("创建悬浮窗失败: {e}"))?;

    // 禁用 DWM 淡入淡出过渡动画，保证截屏前隐藏悬浮窗立即生效、不留残影
    let ov_hwnd = window_hwnd_raw(&win);
    win_native::disable_window_transitions(ov_hwnd);

    if let (Some(x), Some(y)) = (cfg.window_x, cfg.window_y) {
        let _ = win.set_position(PhysicalPosition::new(x, y));
    }

    let app_handle = app.clone();
    win.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            hide_overlay_internal(&app_handle);
        }
        WindowEvent::Focused(false) => {
            if win_native::is_window_visible(ov_hwnd) {
                let fg = win_native::get_foreground_hwnd();
                if fg == 0 || !win_native::is_hwnd_in_current_process(fg) {
                    clear_external_foreground(&app_handle);
                }
            }
        }
        _ => {}
    });

    Ok(win)
}

fn show_overlay_internal(app: &AppHandle, disable_click_through: bool) -> Result<WebviewWindow, String> {
    remember_external_foreground(app);
    let win = ensure_overlay_window(app)?;
    if disable_click_through {
        let was_ct = app
            .state::<AppState>()
            .click_through
            .lock()
            .map(|g| *g)
            .unwrap_or(false);
        if was_ct {
            apply_click_through_state(app, false);
        }
    }
    let _ = win.show();
    let _ = win.unminimize();
    let _ = win.set_always_on_top(true);
    let _ = win.set_focus();
    let _ = win.eval("window.WowOverlay && window.WowOverlay.focusInput();");
    Ok(win)
}

fn hide_overlay_internal(app: &AppHandle) {
    save_overlay_bounds(app);
    let restore_hwnd = restore_target_if_own_foreground(app);
    if let Some(win) = app.get_webview_window("overlay") {
        let _ = win.hide();
    }
    if restore_hwnd != 0 {
        win_native::restore_foreground_hwnd(restore_hwnd);
    }
}

fn toggle_overlay_internal(app: &AppHandle) {
    let visible = app
        .get_webview_window("overlay")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    let is_ct = app
        .state::<AppState>()
        .click_through
        .lock()
        .map(|g| *g)
        .unwrap_or(false);

    if visible && !is_ct {
        hide_overlay_internal(app);
    } else {
        let _ = show_overlay_internal(app, true);
    }
}

fn open_tab_internal(app: &AppHandle, tab: &str, smart_toggle: bool) {
    let visible = app
        .get_webview_window("overlay")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    let (is_ct, cur_tab) = {
        let state = app.state::<AppState>();
        let ct = state.click_through.lock().map(|g| *g).unwrap_or(false);
        let tb = state
            .active_tab
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "chat".to_string());
        (ct, tb)
    };

    if smart_toggle && visible && !is_ct && cur_tab == tab {
        hide_overlay_internal(app);
        return;
    }

    if let Ok(ov) = show_overlay_internal(app, true) {
        {
            let state = app.state::<AppState>();
            if let Ok(mut g) = state.active_tab.lock() {
                *g = tab.to_string();
            };
        }
        let tab_json = serde_json::to_string(tab).unwrap_or_else(|_| "\"chat\"".to_string());
        let js = format!(
            r#"(function(t){{
              var tries=0;
              function go(){{
                if(window.WowOverlay && typeof window.WowOverlay.switchTab==='function'){{
                  window.WowOverlay.switchTab(t);
                  return;
                }}
                if(++tries<35) setTimeout(go,120);
              }}
              go();
            }})({tab_json});"#
        );
        let _ = ov.eval(&js);
    }
}

fn reveal_snip_window(app: &AppHandle, capture_id: u64) {
    let geom = {
        let state = app.state::<AppState>();
        let mut guard = match state.pending_capture.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        match guard.as_mut() {
            Some(cap) if cap.capture_id == capture_id && !cap.revealed => {
                cap.revealed = true;
                Some((cap.vx, cap.vy, cap.width, cap.height))
            }
            _ => None,
        }
    };

    let Some((vx, vy, width, height)) = geom else {
        return;
    };

    let app_c = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(snip) = app_c.get_webview_window("snip") {
            let hwnd = window_hwnd_raw(&snip);
            let _ = snip.set_position(PhysicalPosition::new(vx, vy));
            let _ = snip.set_size(PhysicalSize::new(width, height));
            // 先调用 Tauri show() 让 WebView2 正确置位 IsVisible=TRUE 并同步视口尺寸，
            // 再通过 Win32 SetWindowPos 确保多屏物理像素坐标精确覆盖且置顶于无边框全屏游戏之上。
            let _ = snip.show();
            win_native::place_topmost_physical(hwnd, vx, vy, width as i32, height as i32);
            let _ = snip.set_focus();
            win_native::restore_foreground_hwnd(hwnd);
        }
    });
}

fn start_screenshot_internal(app: &AppHandle) -> Result<(), String> {
    if app
        .state::<AppState>()
        .screenshot_starting
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Ok(());
    }
    let _start_guard = ScreenshotStartGuard(app);

    // 若已在框选中，直接聚焦框选窗；若是残留的正在关闭的空框选窗则先销毁
    if let Some(existing) = app.get_webview_window("snip") {
        let active_cap = {
            let state = app.state::<AppState>();
            state
                .pending_capture
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|c| (c.capture_id, c.revealed)))
        };
        if let Some((cap_id, revealed)) = active_cap {
            if !revealed {
                reveal_snip_window(app, cap_id);
            } else {
                let app_c = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if let Some(snip_m) = app_c.get_webview_window("snip") {
                        let hwnd = window_hwnd_raw(&snip_m);
                        let _ = snip_m.show();
                        let _ = snip_m.set_focus();
                        win_native::restore_foreground_hwnd(hwnd);
                    }
                });
            }
            return Ok(());
        } else {
            let _ = existing.hide();
            let _ = existing.destroy();
            for _ in 0..20 {
                if app.get_webview_window("snip").is_none() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }

    remember_external_foreground(app);

    // 截屏前在主线程同步隐藏悬浮窗，并等待 Win32 不可见及 DWM 完成帧合成刷新，
    // 彻底避免把悬浮窗（或其淡出残影）截进游戏画面。
    let mut hid_overlay = false;
    if let Some(ov) = app.get_webview_window("overlay") {
        let ov_hwnd = window_hwnd_raw(&ov);
        let visible = ov.is_visible().unwrap_or(true) || win_native::is_window_visible(ov_hwnd);
        if visible {
            hid_overlay = true;
            let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
            let app_main = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(ov_m) = app_main.get_webview_window("overlay") {
                    let h = window_hwnd_raw(&ov_m);
                    win_native::disable_window_transitions(h);
                    let _ = ov_m.hide();
                    win_native::hide_window_immediately(h);
                }
                let _ = tx.send(());
            });
            let _ = rx.recv_timeout(Duration::from_millis(500));

            for _ in 0..30 {
                if !win_native::is_window_visible(ov_hwnd) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            win_native::flush_dwm();
            std::thread::sleep(Duration::from_millis(120));
            win_native::flush_dwm();
        }
    }

    let captured = match win_native::capture_virtual_screen() {
        Ok(c) => c,
        Err(e) => {
            if hid_overlay {
                let _ = show_overlay_internal(app, false);
            }
            return Err(e);
        }
    };
    let rgba_img = match RgbaImage::from_raw(captured.width, captured.height, captured.rgba) {
        Some(img) => img,
        None => {
            if hid_overlay {
                let _ = show_overlay_internal(app, false);
            }
            return Err("构造截屏图像缓冲失败".to_string());
        }
    };
    let preview_data_url = match encode_rgba_as_jpeg_data_url(&rgba_img, 2560, 78) {
        Ok(url) => url,
        Err(e) => {
            if hid_overlay {
                let _ = show_overlay_internal(app, false);
            }
            return Err(e);
        }
    };

    let capture_id = app
        .state::<AppState>()
        .next_capture_id
        .fetch_add(1, Ordering::SeqCst)
        + 1;

    {
        let state = app.state::<AppState>();
        let mut slot = state
            .pending_capture
            .lock()
            .map_err(|_| "锁定截图缓存失败".to_string())?;
        *slot = Some(PendingCapture {
            capture_id,
            image: rgba_img,
            preview_data_url,
            vx: captured.vx,
            vy: captured.vy,
            width: captured.width,
            height: captured.height,
            revealed: false,
        });
    }

    let snip = WebviewWindowBuilder::new(app, "snip", WebviewUrl::App("snip.html".into()))
        .title("游戏截图框选")
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .visible(false)
        .background_color(Color(5, 8, 17, 255))
        .build()
        .map_err(|e| format!("创建截图遮罩窗口失败: {e}"))?;

    let app_destroy = app.clone();
    snip.on_window_event(move |event| {
        if let WindowEvent::Destroyed = event {
            let state = app_destroy.state::<AppState>();
            if let Ok(mut guard) = state.pending_capture.lock() {
                if guard.as_ref().map(|c| c.capture_id) == Some(capture_id) {
                    *guard = None;
                }
            };
        }
    });

    // 在窗口保持隐藏状态下预先设置多屏物理尺寸与位置，待前端加载并解码完截图后由 snip_ready 显示，
    // 彻底杜绝 WebView2 初始化期间出现全屏白屏或闪烁。
    let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
    let app_main = app.clone();
    let vx = captured.vx;
    let vy = captured.vy;
    let width = captured.width;
    let height = captured.height;
    let _ = app.run_on_main_thread(move || {
        if let Some(snip_m) = app_main.get_webview_window("snip") {
            let hwnd = window_hwnd_raw(&snip_m);
            win_native::disable_window_transitions(hwnd);
            let _ = snip_m.set_position(PhysicalPosition::new(vx, vy));
            let _ = snip_m.set_size(PhysicalSize::new(width, height));
            win_native::position_hidden_physical(hwnd, vx, vy, width as i32, height as i32);
        }
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(Duration::from_millis(500));

    // 兜底定时器：防止极端情况下前端未触发 snip_ready 导致截屏窗一直隐藏
    let app_fallback = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1200));
        reveal_snip_window(&app_fallback, capture_id);
    });

    Ok(())
}

fn open_settings_internal(app: &AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        return Ok(());
    }
    let win = WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("settings.html".into()))
        .title("艾泽拉斯酒馆悬浮窗 · 设置")
        .inner_size(540.0, 740.0)
        .min_inner_size(460.0, 560.0)
        .resizable(true)
        .always_on_top(true)
        .background_color(Color(11, 16, 29, 255))
        .center()
        .build()
        .map_err(|e| format!("创建设置窗口失败: {e}"))?;
    let _ = win.set_focus();
    Ok(())
}

fn try_register_shortcut(
    app: &AppHandle,
    raw: &str,
    label: &str,
    used: &mut Vec<Shortcut>,
    errors: &mut Vec<String>,
) -> Option<Shortcut> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<Shortcut>() {
        Ok(sc) => {
            if used.iter().any(|existing| existing == &sc) {
                errors.push(format!("{label} {trimmed} 与其他热键重复"));
                return None;
            }
            if let Err(e) = app.global_shortcut().register(sc) {
                errors.push(format!("{label} {trimmed} 注册失败: {e}"));
                None
            } else {
                used.push(sc);
                Some(sc)
            }
        }
        Err(e) => {
            errors.push(format!("{label} {trimmed} 格式无效: {e:?}"));
            None
        }
    }
}

fn register_all_shortcuts(app: &AppHandle, cfg: &OverlayConfig) -> Result<(), String> {
    let _ = app.global_shortcut().unregister_all();

    let mut reg = RegisteredShortcuts::default();
    let mut used: Vec<Shortcut> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    reg.toggle = try_register_shortcut(app, &cfg.hotkey_toggle, "呼出热键", &mut used, &mut errors);
    reg.screenshot =
        try_register_shortcut(app, &cfg.hotkey_screenshot, "截图热键", &mut used, &mut errors);
    reg.click_through = try_register_shortcut(
        app,
        &cfg.hotkey_click_through,
        "穿透热键",
        &mut used,
        &mut errors,
    );
    reg.tab_notes =
        try_register_shortcut(app, &cfg.hotkey_tab_notes, "待办热键", &mut used, &mut errors);
    reg.tab_auction = try_register_shortcut(
        app,
        &cfg.hotkey_tab_auction,
        "拍卖热键",
        &mut used,
        &mut errors,
    );
    reg.tab_coords =
        try_register_shortcut(app, &cfg.hotkey_tab_coords, "地图热键", &mut used, &mut errors);
    reg.tab_raids =
        try_register_shortcut(app, &cfg.hotkey_tab_raids, "战报热键", &mut used, &mut errors);
    reg.tab_roster =
        try_register_shortcut(app, &cfg.hotkey_tab_roster, "花名册热键", &mut used, &mut errors);
    reg.toggle_wide = try_register_shortcut(
        app,
        &cfg.hotkey_toggle_wide,
        "宽屏热键",
        &mut used,
        &mut errors,
    );

    {
        let state = app.state::<AppState>();
        if let Ok(mut guard) = state.shortcuts.lock() {
            *guard = reg;
        };
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

fn handle_global_shortcut(app: &AppHandle, shortcut: &Shortcut) {
    let action = {
        let state = app.state::<AppState>();
        let guard = match state.shortcuts.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if guard.toggle.as_ref() == Some(shortcut) {
            ShortcutAction::Toggle
        } else if guard.screenshot.as_ref() == Some(shortcut) {
            ShortcutAction::Screenshot
        } else if guard.click_through.as_ref() == Some(shortcut) {
            ShortcutAction::ClickThrough
        } else if guard.tab_notes.as_ref() == Some(shortcut) {
            ShortcutAction::OpenTab("notes")
        } else if guard.tab_auction.as_ref() == Some(shortcut) {
            ShortcutAction::OpenTab("auction")
        } else if guard.tab_coords.as_ref() == Some(shortcut) {
            ShortcutAction::OpenTab("coords")
        } else if guard.tab_raids.as_ref() == Some(shortcut) {
            ShortcutAction::OpenTab("raids")
        } else if guard.tab_roster.as_ref() == Some(shortcut) {
            ShortcutAction::OpenTab("roster")
        } else if guard.toggle_wide.as_ref() == Some(shortcut) {
            ShortcutAction::ToggleWide
        } else {
            ShortcutAction::None
        }
    };

    match action {
        ShortcutAction::Toggle => toggle_overlay_internal(app),
        ShortcutAction::Screenshot => {
            let app_c = app.clone();
            std::thread::spawn(move || {
                let _ = start_screenshot_internal(&app_c);
            });
        }
        ShortcutAction::ClickThrough => {
            let next = !app
                .state::<AppState>()
                .click_through
                .lock()
                .map(|g| *g)
                .unwrap_or(false);
            if next {
                if let Some(ov) = app.get_webview_window("overlay") {
                    if !ov.is_visible().unwrap_or(false) {
                        let _ = ov.show();
                    }
                } else {
                    let _ = ensure_overlay_window(app).map(|w| w.show());
                }
            }
            apply_click_through_state(app, next);
        }
        ShortcutAction::OpenTab(tab) => open_tab_internal(app, tab, true),
        ShortcutAction::ToggleWide => {
            let next = {
                let state = app.state::<AppState>();
                let cur = state.config.lock().map(|c| c.wide_mode).unwrap_or(false);
                !cur
            };
            let visible = app
                .get_webview_window("overlay")
                .and_then(|w| w.is_visible().ok())
                .unwrap_or(false);
            if !visible {
                let _ = show_overlay_internal(app, false);
            }
            apply_wide_mode_state(app, next);
        }
        ShortcutAction::None => {}
    }
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Result<OverlayConfig, String> {
    state
        .config
        .lock()
        .map(|g| g.clone())
        .map_err(|_| "读取配置失败".to_string())
}

#[tauri::command]
fn save_config(app: AppHandle, state: State<'_, AppState>, next: OverlayConfig) -> Result<String, String> {
    let (prev_url, prev_cfg) = {
        let g = state
            .config
            .lock()
            .map_err(|_| "读取当前配置失败".to_string())?;
        (g.server_url.clone(), g.clone())
    };
    let mut clean = next.sanitized();
    clean.window_x = prev_cfg.window_x;
    clean.window_y = prev_cfg.window_y;
    clean.window_width = prev_cfg.window_width;
    clean.window_height = prev_cfg.window_height;
    clean.wide_mode = prev_cfg.wide_mode;
    clean.wide_width = prev_cfg.wide_width;
    clean.wide_height = prev_cfg.wide_height;

    persist_config(&state.config_path, &clean)?;
    if let Ok(mut guard) = state.config.lock() {
        *guard = clean.clone();
    }

    let shortcut_warn = register_all_shortcuts(&app, &clean).err();

    if let Some(ov) = app.get_webview_window("overlay") {
        if prev_url != clean.server_url {
            if let Ok(url) = clean.build_overlay_url() {
                let _ = ov.navigate(url);
            }
        } else {
            let payload = serde_json::json!({
                "passcode": clean.passcode,
                "identity": clean.identity,
                "scope": clean.scope,
                "wideMode": clean.wide_mode,
            });
            let js = format!("window.WowOverlay && window.WowOverlay.applyConfig({payload});");
            let _ = ov.eval(&js);
        }
        let is_ct = state.click_through.lock().map(|g| *g).unwrap_or(false);
        if is_ct {
            apply_click_through_state(&app, true);
        }
    }

    Ok(match shortcut_warn {
        Some(w) => format!("配置已保存（注意：{w}）"),
        None => "配置已保存并立即生效".to_string(),
    })
}

#[tauri::command]
fn sync_overlay_prefs(
    state: State<'_, AppState>,
    identity: Option<String>,
    scope: Option<String>,
) -> Result<(), String> {
    let mut guard = state
        .config
        .lock()
        .map_err(|_| "锁定配置失败".to_string())?;
    if let Some(id) = identity {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            guard.identity = trimmed.to_string();
        }
    }
    if let Some(sc) = scope {
        guard.scope = if sc == "guild" {
            "guild".to_string()
        } else {
            "personal".to_string()
        };
    }
    persist_config(&state.config_path, &guard)
}

#[tauri::command]
fn start_screenshot(app: AppHandle) -> Result<(), String> {
    std::thread::spawn(move || {
        let _ = start_screenshot_internal(&app);
    });
    Ok(())
}

#[tauri::command]
fn get_pending_screenshot(state: State<'_, AppState>) -> Result<PendingScreenshotPayload, String> {
    let guard = state
        .pending_capture
        .lock()
        .map_err(|_| "读取截图缓存失败".to_string())?;
    let cap = guard
        .as_ref()
        .ok_or_else(|| "当前没有待裁剪的截图".to_string())?;
    Ok(PendingScreenshotPayload {
        capture_id: cap.capture_id,
        preview_data_url: cap.preview_data_url.clone(),
        width: cap.width,
        height: cap.height,
    })
}

#[tauri::command]
fn snip_ready(app: AppHandle, capture_id: u64) {
    reveal_snip_window(&app, capture_id);
}

#[tauri::command]
fn complete_screenshot(
    app: AppHandle,
    state: State<'_, AppState>,
    rx: f64,
    ry: f64,
    rw: f64,
    rh: f64,
) -> Result<(), String> {
    let cap = state
        .pending_capture
        .lock()
        .map_err(|_| "锁定截图缓存失败".to_string())?
        .take()
        .ok_or_else(|| "截图缓存已过期，请重新截屏".to_string())?;

    if let Some(snip) = app.get_webview_window("snip") {
        let _ = snip.hide();
        let _ = snip.close();
    }

    let img_w = cap.image.width();
    let img_h = cap.image.height();
    let x = (rx.clamp(0.0, 1.0) * (img_w as f64)).round() as u32;
    let y = (ry.clamp(0.0, 1.0) * (img_h as f64)).round() as u32;
    let mut w = (rw.clamp(0.0, 1.0) * (img_w as f64)).round() as u32;
    let mut h = (rh.clamp(0.0, 1.0) * (img_h as f64)).round() as u32;

    let x = x.min(img_w.saturating_sub(1));
    let y = y.min(img_h.saturating_sub(1));
    w = w.max(8).min(img_w.saturating_sub(x));
    h = h.max(8).min(img_h.saturating_sub(y));

    let cropped = crop_imm(&cap.image, x, y, w, h).to_image();
    let data_url = encode_rgba_as_jpeg_data_url(&cropped, 1600, 86)?;

    let ov = show_overlay_internal(&app, true)?;
    let url_json = serde_json::to_string(&data_url).map_err(|e| format!("JSON 序列化失败: {e}"))?;
    let label = format!("游戏框选截图 ({w}×{h})");
    let label_json = serde_json::to_string(&label).unwrap_or_else(|_| "\"游戏框选截图\"".to_string());

    // 若悬浮窗页面刚打开尚未挂载完 WowOverlay，短轮询重试最多 5 秒，确保截图不丢失
    let js = format!(
        r#"(function(u,l){{
          var tries=0;
          function go(){{
            if(window.WowOverlay && typeof window.WowOverlay.injectScreenshot==='function'){{
              window.WowOverlay.injectScreenshot(u,l);
              return;
            }}
            if(++tries<35) setTimeout(go,150);
          }}
          go();
        }})({url_json},{label_json});"#
    );
    let _ = ov.eval(&js);
    Ok(())
}

#[tauri::command]
fn cancel_screenshot(app: AppHandle, state: State<'_, AppState>) {
    let restore_hwnd = restore_target_if_own_foreground(&app);
    if let Ok(mut guard) = state.pending_capture.lock() {
        *guard = None;
    }
    if let Some(snip) = app.get_webview_window("snip") {
        let _ = snip.hide();
        let _ = snip.close();
    }
    if restore_hwnd != 0 {
        win_native::restore_foreground_hwnd(restore_hwnd);
    }
}

#[tauri::command]
fn start_drag(window: WebviewWindow) -> Result<(), String> {
    window
        .start_dragging()
        .map_err(|e| format!("拖动窗口失败: {e}"))
}

#[tauri::command]
fn hide_overlay(app: AppHandle) {
    hide_overlay_internal(&app);
}

#[tauri::command]
fn toggle_overlay(app: AppHandle) {
    toggle_overlay_internal(&app);
}

#[tauri::command]
fn toggle_click_through(app: AppHandle, state: State<'_, AppState>) -> bool {
    let next = !state.click_through.lock().map(|g| *g).unwrap_or(false);
    apply_click_through_state(&app, next);
    next
}

#[tauri::command]
fn toggle_wide_mode(app: AppHandle, state: State<'_, AppState>) -> bool {
    let next = !state.config.lock().map(|c| c.wide_mode).unwrap_or(false);
    apply_wide_mode_state(&app, next)
}

#[tauri::command]
fn sync_overlay_tab(state: State<'_, AppState>, tab: String) {
    let clean = tab.trim();
    if matches!(
        clean,
        "chat" | "notes" | "auction" | "coords" | "raids" | "roster" | "library"
    ) {
        if let Ok(mut g) = state.active_tab.lock() {
            *g = clean.to_string();
        }
    }
}

#[tauri::command]
fn open_settings_window(app: AppHandle) -> Result<(), String> {
    open_settings_internal(&app)
}

#[tauri::command]
fn open_external_url(app: AppHandle, url: String) -> Result<(), String> {
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| format!("打开浏览器失败: {e}"))
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let toggle_i = MenuItem::with_id(app, "toggle", "显示 / 隐藏悬浮窗 (Alt+1)", true, None::<&str>)?;
    let snip_i = MenuItem::with_id(app, "snip", "框选游戏截图提问 (Alt+2)", true, None::<&str>)?;
    let ct_i = MenuItem::with_id(app, "click_through", "切换半透明穿透挂机 (Alt+3)", true, None::<&str>)?;
    let wide_i = MenuItem::with_id(app, "toggle_wide", "切换宽屏 / 窄条布局 (Alt+0)", true, None::<&str>)?;
    let scope_i = MenuItem::with_id(app, "switch_scope", "一键切换 个人专属 / 公会大厅", true, None::<&str>)?;
    let sep_panels = PredefinedMenuItem::separator(app)?;
    let tab_chat_i = MenuItem::with_id(app, "tab_chat", "💬 酒馆 AI 问答", true, None::<&str>)?;
    let tab_notes_i = MenuItem::with_id(app, "tab_notes", "✅ 待办与记事本 (Alt+4)", true, None::<&str>)?;
    let tab_auction_i = MenuItem::with_id(app, "tab_auction", "💰 拍卖行跨区比价 (Alt+5)", true, None::<&str>)?;
    let tab_coords_i = MenuItem::with_id(app, "tab_coords", "🗺️ 坐标与 MDT 地图 (Alt+6)", true, None::<&str>)?;
    let tab_raids_i = MenuItem::with_id(app, "tab_raids", "📊 打本战报可视化 (Alt+7)", true, None::<&str>)?;
    let tab_roster_i = MenuItem::with_id(app, "tab_roster", "🛡️ 公会正式服花名册 (Alt+8)", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let reload_i = MenuItem::with_id(app, "reload", "刷新悬浮窗页面", true, None::<&str>)?;
    let settings_i = MenuItem::with_id(app, "settings", "设置（热键 / 口令 / 透明度）…", true, None::<&str>)?;
    let web_i = MenuItem::with_id(app, "open_web", "在浏览器打开完整网页版", true, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit_i = MenuItem::with_id(app, "quit", "退出酒馆悬浮窗", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &toggle_i,
            &snip_i,
            &ct_i,
            &wide_i,
            &scope_i,
            &sep_panels,
            &tab_chat_i,
            &tab_notes_i,
            &tab_auction_i,
            &tab_coords_i,
            &tab_raids_i,
            &tab_roster_i,
            &sep1,
            &reload_i,
            &settings_i,
            &web_i,
            &sep2,
            &quit_i,
        ],
    )?;

    let mut tray_builder = TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .tooltip("艾泽拉斯酒馆悬浮窗（Alt+1 呼出 · Alt+2 截图 · Alt+4~8 功能面板 · Alt+0 宽屏）")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "toggle" => toggle_overlay_internal(app),
            "snip" => {
                let app_c = app.clone();
                std::thread::spawn(move || {
                    let _ = start_screenshot_internal(&app_c);
                });
            }
            "click_through" => {
                let next = !app
                    .state::<AppState>()
                    .click_through
                    .lock()
                    .map(|g| *g)
                    .unwrap_or(false);
                if next {
                    if let Some(ov) = app.get_webview_window("overlay") {
                        let _ = ov.show();
                    }
                }
                apply_click_through_state(app, next);
            }
            "toggle_wide" => {
                let next = {
                    let state = app.state::<AppState>();
                    let cur = state.config.lock().map(|c| c.wide_mode).unwrap_or(false);
                    !cur
                };
                if let Some(ov) = app.get_webview_window("overlay") {
                    if !ov.is_visible().unwrap_or(false) {
                        let _ = show_overlay_internal(app, false);
                    }
                } else {
                    let _ = show_overlay_internal(app, false);
                }
                apply_wide_mode_state(app, next);
            }
            "switch_scope" => {
                if let Some(ov) = app.get_webview_window("overlay") {
                    let _ = ov.eval("window.WowOverlay && window.WowOverlay.toggleScope();");
                }
            }
            "tab_chat" => open_tab_internal(app, "chat", false),
            "tab_notes" => open_tab_internal(app, "notes", false),
            "tab_auction" => open_tab_internal(app, "auction", false),
            "tab_coords" => open_tab_internal(app, "coords", false),
            "tab_raids" => open_tab_internal(app, "raids", false),
            "tab_roster" => open_tab_internal(app, "roster", false),
            "reload" => {
                let cfg = app
                    .state::<AppState>()
                    .config
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if let (Some(ov), Ok(url)) = (app.get_webview_window("overlay"), cfg.build_overlay_url()) {
                    let _ = ov.navigate(url);
                }
            }
            "settings" => {
                let _ = open_settings_internal(app);
            }
            "open_web" => {
                let url = app
                    .state::<AppState>()
                    .config
                    .lock()
                    .map(|g| g.server_url.clone())
                    .unwrap_or_else(|_| "https://wow.gitdo.net:8443".to_string());
                let _ = app.opener().open_url(url, None::<&str>);
            }
            "quit" => {
                save_overlay_bounds(app);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_overlay_internal(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        tray_builder = tray_builder.icon(icon);
    }
    let _ = tray_builder.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if !win_native::acquire_single_instance_lock() {
        return;
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        handle_global_shortcut(app, shortcut);
                    }
                })
                .build(),
        )
        .setup(|app| {
            let fallback_dir = app.path().app_config_dir().ok();
            let config_path = resolve_config_path(fallback_dir);
            let cfg = load_config(&config_path);

            app.manage(AppState {
                config: Mutex::new(cfg.clone()),
                config_path,
                last_foreground_hwnd: Mutex::new(0),
                click_through: Mutex::new(false),
                active_tab: Mutex::new("chat".to_string()),
                pending_capture: Mutex::new(None),
                shortcuts: Mutex::new(RegisteredShortcuts::default()),
                screenshot_starting: AtomicBool::new(false),
                next_capture_id: AtomicU64::new(0),
            });

            setup_tray(app.handle())?;
            let _ = register_all_shortcuts(app.handle(), &cfg);

            // 启动后直接创建并展示悬浮窗，方便首次确认登录/选角
            if let Ok(win) = ensure_overlay_window(app.handle()) {
                let _ = win.show();
                let _ = win.set_focus();
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            sync_overlay_prefs,
            sync_overlay_tab,
            start_screenshot,
            get_pending_screenshot,
            snip_ready,
            complete_screenshot,
            cancel_screenshot,
            start_drag,
            hide_overlay,
            toggle_overlay,
            toggle_click_through,
            toggle_wide_mode,
            open_settings_window,
            open_external_url,
        ])
        .run(tauri::generate_context!())
        .expect("启动艾泽拉斯酒馆悬浮窗失败");
}
