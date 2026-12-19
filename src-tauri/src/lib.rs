pub mod audio;
pub mod clipboard;
pub mod dxgi_cap;
pub mod hotkey;
pub mod monitors;
pub mod native_bar;
pub mod recorder;
pub mod settings;

use monitors::{query_desktop_layout, resolve_capture_target, DesktopLayout, MonitorInfo, Rect};
use recorder::{detect_best_encoder, export_gif, find_ffmpeg, ActiveRecording};
use serde::{Deserialize, Serialize};
use settings::{
    cleanup_old_clips, is_vidsnip_clip_name, list_clips_in_dir, load_settings, open_in_explorer,
    pick_folder_dialog, resolve_save_dir, save_settings, AppSettings, CleanupReport, ClipEntry,
};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, State, WindowEvent,
};

fn log_line(msg: &str) {
    let p = std::env::temp_dir().join("vidsnip.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{}] {}", recorder::timestamp_slug(), msg);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipOptions {
    pub pc_audio: bool,
    pub mic_audio: bool,
    pub format: String, // "mp4" | "gif"
    pub max_sec: u32,   // 0 = manual stop, else 5/10/15/30 auto-stop
}

impl Default for ClipOptions {
    fn default() -> Self {
        Self {
            pc_audio: true,
            mic_audio: false,
            format: "mp4".to_string(),
            max_sec: 0,
        }
    }
}

/// Check whether two desktop rectangles overlap by at least 1 pixel.
fn rects_overlap(ax: i32, ay: i32, aw: i32, ah: i32, bx: i32, by: i32, bw: i32, bh: i32) -> bool {
    ax < bx + bw && ax + aw > bx && ay < by + bh && ay + ah > by
}

/// Compute a toolbar position strictly OUTSIDE `norm` on the SAME monitor (above -> below -> right -> left).
/// If the selection fills the monitor, place the Ready bar right at top-center of the selected monitor
/// with `overlaps = true` so the user ALWAYS sees Record / 5s / 10s / Audio controls right in front of them!
fn place_toolbar_outside(
    norm: &Rect,
    tb_w: i32,
    tb_h: i32,
    target_idx: u32,
    monitors: &[MonitorInfo],
) -> (i32, i32, bool) {
    let target_mon = monitors
        .iter()
        .find(|m| m.index == target_idx)
        .or_else(|| monitors.first());
    let (mx, my, mw, mh) = target_mon
        .map(|m| (m.x, m.y, m.width as i32, m.height as i32))
        .unwrap_or((0, 0, 1920, 1080));

    let nw = norm.width as i32;
    let nh = norm.height as i32;
    let ideal_x = (norm.x + (nw - tb_w) / 2).clamp(mx + 8, (mx + mw - tb_w - 8).max(mx + 8));

    // 1. Strictly above capture box
    if norm.y - tb_h - 10 >= my + 4 {
        let y = norm.y - tb_h - 10;
        if !rects_overlap(ideal_x, y, tb_w, tb_h, norm.x, norm.y, nw, nh) {
            return (ideal_x, y, false);
        }
    }
    // 2. Strictly below capture box
    if norm.y + nh + 10 + tb_h <= my + mh - 4 {
        let y = norm.y + nh + 10;
        if !rects_overlap(ideal_x, y, tb_w, tb_h, norm.x, norm.y, nw, nh) {
            return (ideal_x, y, false);
        }
    }
    // 3. Strictly to the right of capture box (great on ultrawide full-height captures!)
    if norm.x + nw + 12 + tb_w <= mx + mw - 4 {
        let x = norm.x + nw + 12;
        let y = (norm.y + 12).clamp(my + 8, (my + mh - tb_h - 8).max(my + 8));
        if !rects_overlap(x, y, tb_w, tb_h, norm.x, norm.y, nw, nh) {
            return (x, y, false);
        }
    }
    // 4. Strictly to the left of capture box
    if norm.x - tb_w - 12 >= mx + 4 {
        let x = norm.x - tb_w - 12;
        let y = (norm.y + 12).clamp(my + 8, (my + mh - tb_h - 8).max(my + 8));
        if !rects_overlap(x, y, tb_w, tb_h, norm.x, norm.y, nw, nh) {
            return (x, y, false);
        }
    }
    // 5. Full-monitor capture: keep Ready & Recording bar right at top-center of the selected monitor!
    //    Its non-transparent rounded pill has WDA_EXCLUDEFROMCAPTURE so DuplicateOutput1 sees right through it.
    (ideal_x, my + 18, true)
}

pub struct AppState {
    pub active: Mutex<Option<ActiveRecording>>,
    pub selected_rect: Mutex<Option<Rect>>,
    pub last_layout: Mutex<Option<DesktopLayout>>,
    pub options: Mutex<ClipOptions>,
    pub settings: Mutex<AppSettings>,
    pub finalizing: AtomicBool,
    pub toolbar_overlaps_capture: AtomicBool,
    pub toast_path: Mutex<Option<String>>,
    pub toast_hovered: AtomicBool,
    pub toast_seq: AtomicU64,
}

impl AppState {
    fn from_disk() -> Self {
        let cfg = load_settings();
        let opts = ClipOptions {
            pc_audio: cfg.default_pc_audio,
            mic_audio: cfg.default_mic_audio,
            format: cfg.default_format.clone(),
            max_sec: 0,
        };
        Self {
            active: Mutex::new(None),
            selected_rect: Mutex::new(None),
            last_layout: Mutex::new(None),
            options: Mutex::new(opts),
            settings: Mutex::new(cfg),
            finalizing: AtomicBool::new(false),
            toolbar_overlaps_capture: AtomicBool::new(false),
            toast_path: Mutex::new(None),
            toast_hovered: AtomicBool::new(false),
            toast_seq: AtomicU64::new(0),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPayload {
    pub settings: AppSettings,
    pub effective_save_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopiedClipInfo {
    pub path: String,
    pub file_name: String,
    pub format: String,
    pub size_bytes: u64,
    pub duration_sec: f64,
}

/// Prevent duplicate headless daemon processes when launched more than once.
#[cfg(windows)]
fn acquire_single_instance_mutex() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\VidSnip_HeadlessDaemon_v1\0".encode_utf16().collect();
    unsafe {
        let h = CreateMutexW(None, false, PCWSTR(name.as_ptr()));
        if h.is_err() {
            return true;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return false;
        }
        std::mem::forget(h);
        true
    }
}

#[cfg(not(windows))]
fn acquire_single_instance_mutex() -> bool {
    true
}

/// Apply native rounded-pill window region (`SetWindowRgn`) + true see-through capture exclusion
/// (`WDA_EXCLUDEFROMCAPTURE = 0x11`) on the non-transparent toolbar window so DXGI DuplicateOutput1
/// sees straight through the controls with ZERO play bar, ZERO black box, and ZERO yellow border!
#[cfg(windows)]
fn apply_see_through_pill(win: &tauri::WebviewWindow, logical_w: f64, logical_h: f64) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, SetWindowRgn};
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
    };

    if let Ok(raw) = win.hwnd() {
        let hwnd = HWND(raw.0);
        let sf = win.scale_factor().unwrap_or(1.0);
        let pw = (logical_w * sf).round().max(40.0) as i32;
        let ph = (logical_h * sf).round().max(24.0) as i32;
        let rad = (24.0 * sf).round() as i32;
        unsafe {
            let rgn = CreateRoundRectRgn(0, 0, pw + 1, ph + 1, rad, rad);
            let _ = SetWindowRgn(hwnd, Some(rgn), true);
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
    }
}

#[cfg(not(windows))]
fn apply_see_through_pill(_win: &tauri::WebviewWindow, _logical_w: f64, _logical_h: f64) {}

/// Apply WS_EX_TOOLWINDOW | WS_EX_TOPMOST (and optional WS_EX_NOACTIVATE) so clicking the desktop,
/// taskbar, or any app behind the snip NEVER hides, minimizes, or buries the border/toolbar!
#[cfg(windows)]
fn apply_floating_tool_style(win: &tauri::WebviewWindow, no_activate: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };

    if let Ok(raw) = win.hwnd() {
        let hwnd = HWND(raw.0);
        unsafe {
            let mut ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            ex = (ex & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0;
            if no_activate {
                ex |= WS_EX_NOACTIVATE.0;
            }
            let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, ex as i32);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

#[cfg(not(windows))]
fn apply_floating_tool_style(_win: &tauri::WebviewWindow, _no_activate: bool) {}

/// Keep floating border & pill pinned above other windows (including desktop & video players) without stealing focus!
#[cfg(windows)]
fn pin_topmost_no_activate(win: &tauri::WebviewWindow) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };

    if let Ok(raw) = win.hwnd() {
        unsafe {
            let _ = SetWindowPos(
                HWND(raw.0),
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

#[cfg(not(windows))]
fn pin_topmost_no_activate(_win: &tauri::WebviewWindow) {}

fn hide_capture_chrome(app: &AppHandle) {
    native_bar::hide();
    for label in ["overlay", "border"] {
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.hide();
        }
    }
}

fn show_toast(
    app: &AppHandle,
    title: &str,
    subtitle: &str,
    is_error: bool,
    click_path: Option<String>,
) {
    let state = app.state::<AppState>();
    let seq = state.toast_seq.fetch_add(1, Ordering::SeqCst) + 1;
    state.toast_hovered.store(false, Ordering::SeqCst);
    *state.toast_path.lock().unwrap() = click_path.clone();

    let layout = query_desktop_layout();
    let prim = layout
        .monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| layout.monitors.first());

    if let Some(tw) = app.get_webview_window("toast") {
        let sf = tw.scale_factor().unwrap_or(1.0);
        let tw_w = (370.0 * sf).round() as i32;
        let tw_h = (62.0 * sf).round() as i32;
        let (tx, ty) = prim
            .map(|m| {
                (
                    m.x + m.width as i32 - tw_w - 20,
                    m.y + m.height as i32 - tw_h - 60,
                )
            })
            .unwrap_or((1500, 940));
        // Clickable when a clip path is attached; still WS_EX_NOACTIVATE so it never steals focus!
        let _ = tw.set_ignore_cursor_events(click_path.is_none());
        let _ = tw.set_position(PhysicalPosition::new(tx.max(12), ty.max(12)));
        let _ = tw.set_size(LogicalSize::new(370.0, 62.0));
        let _ = app.emit(
            "toast-show",
            serde_json::json!({
                "title": title,
                "subtitle": subtitle,
                "isError": is_error,
                "clickable": click_path.is_some(),
            }),
        );
        let _ = tw.show();
        apply_floating_tool_style(&tw, true);
        pin_topmost_no_activate(&tw);

        let app_clone = app.clone();
        std::thread::spawn(move || {
            let mut remaining_ms: i32 = if click_path.is_some() { 4200 } else { 2600 };
            while remaining_ms > 0 {
                std::thread::sleep(Duration::from_millis(120));
                let st = app_clone.state::<AppState>();
                if st.toast_seq.load(Ordering::SeqCst) != seq {
                    return;
                }
                if st.toast_hovered.load(Ordering::SeqCst) {
                    // Hold open while mouse hovers, then give 1.2s grace once cursor leaves.
                    remaining_ms = remaining_ms.max(1200);
                } else {
                    remaining_ms -= 120;
                }
            }
            let st = app_clone.state::<AppState>();
            if st.toast_seq.load(Ordering::SeqCst) == seq {
                if let Some(w) = app_clone.get_webview_window("toast") {
                    let _ = w.hide();
                }
            }
        });
    }
}

#[tauri::command]
fn toast_set_hover(state: State<AppState>, hovered: bool) {
    state.toast_hovered.store(hovered, Ordering::SeqCst);
}

#[tauri::command]
fn toast_clicked(app: AppHandle, state: State<AppState>) {
    let target = state.toast_path.lock().unwrap().clone();
    state.toast_seq.fetch_add(1, Ordering::SeqCst);
    if let Some(w) = app.get_webview_window("toast") {
        let _ = w.hide();
    }
    if let Some(p) = target {
        let _ = open_in_explorer(&PathBuf::from(p));
    }
}

fn finish_and_copy_sync(app: AppHandle) -> Result<CopiedClipInfo, String> {
    let state = app.state::<AppState>();
    if state.finalizing.swap(true, Ordering::SeqCst) {
        return Err("Already finalizing.".to_string());
    }

    let rec = {
        let mut guard = state.active.lock().unwrap();
        guard.take()
    };
    let opts = state.options.lock().unwrap().clone();
    *state.selected_rect.lock().unwrap() = None;
    let _ = app.emit("recording-stopped", serde_json::json!({}));
    hide_capture_chrome(&app);

    let Some(rec) = rec else {
        state.finalizing.store(false, Ordering::SeqCst);
        return Err("No active recording.".to_string());
    };

    let cfg = state.settings.lock().unwrap().clone();
    let out_dir = resolve_save_dir(&cfg);

    log_line("finish_and_copy: finalizing recording");
    let finish_res = match out_dir {
        Ok(dir) => rec.finish_in_dir(&dir),
        Err(e) => Err(e),
    };
    let result = match finish_res {
        Ok(mp4) => {
            log_line(&format!(
                "finish_and_copy: MP4 ok {} ({:.2}s, {} bytes)",
                mp4.file_name, mp4.duration_sec, mp4.size_bytes
            ));
            // Run quiet background auto-cleanup of old unpinned clips after saving!
            let cfg_clean = cfg.clone();
            std::thread::spawn(move || {
                let rep = cleanup_old_clips(&cfg_clean);
                if rep.deleted_count > 0 {
                    log_line(&format!(
                        "auto-cleanup: removed {} old clip(s) ({} bytes)",
                        rep.deleted_count, rep.freed_bytes
                    ));
                }
            });

            if opts.format.eq_ignore_ascii_case("gif") {
                let mp4_path = PathBuf::from(&mp4.path);
                let end = mp4.duration_sec.max(0.2).min(30.0);
                match export_gif(&mp4_path, 0.0, end, 15, 960) {
                    Ok(gif) => {
                        let _ = clipboard::copy_file_to_clipboard(&PathBuf::from(&gif.path));
                        let kb = (gif.size_bytes as f64) / 1024.0;
                        let sz = if kb >= 1024.0 {
                            format!("{:.1} MB", kb / 1024.0)
                        } else {
                            format!("{:.0} KB", kb)
                        };
                        show_toast(
                            &app,
                            "GIF copied — press Ctrl+V",
                            &format!("{} · Click to open folder", sz),
                            false,
                            Some(gif.path.clone()),
                        );
                        Ok(CopiedClipInfo {
                            path: gif.path,
                            file_name: gif.file_name,
                            format: "gif".to_string(),
                            size_bytes: gif.size_bytes,
                            duration_sec: end,
                        })
                    }
                    Err(e) => {
                        log_line(&format!("finish_and_copy: GIF error {e}"));
                        let _ = clipboard::copy_file_to_clipboard(&mp4_path);
                        show_toast(
                            &app,
                            "MP4 copied (GIF failed)",
                            &e,
                            true,
                            Some(mp4.path.clone()),
                        );
                        Ok(CopiedClipInfo {
                            path: mp4.path,
                            file_name: mp4.file_name,
                            format: "mp4".to_string(),
                            size_bytes: mp4.size_bytes,
                            duration_sec: mp4.duration_sec,
                        })
                    }
                }
            } else {
                let mp4_path = PathBuf::from(&mp4.path);
                let _ = clipboard::copy_file_to_clipboard(&mp4_path);
                let mb = (mp4.size_bytes as f64) / (1024.0 * 1024.0);
                let sz = if mb >= 1.0 {
                    format!("{:.1} MB", mb)
                } else {
                    format!("{:.0} KB", (mp4.size_bytes as f64) / 1024.0)
                };
                show_toast(
                    &app,
                    "Video copied — press Ctrl+V",
                    &format!("{:.1}s · {} · Click to open folder", mp4.duration_sec, sz),
                    false,
                    Some(mp4.path.clone()),
                );
                Ok(CopiedClipInfo {
                    path: mp4.path,
                    file_name: mp4.file_name,
                    format: "mp4".to_string(),
                    size_bytes: mp4.size_bytes,
                    duration_sec: mp4.duration_sec,
                })
            }
        }
        Err(e) => {
            log_line(&format!("finish_and_copy: FAIL {e}"));
            show_toast(&app, "Recording failed", &e, true, None);
            Err(e)
        }
    };

    state.finalizing.store(false, Ordering::SeqCst);
    result
}

pub fn handle_hotkey(app: &AppHandle) {
    let state = app.state::<AppState>();

    // Pressing Win+Shift+R while recording immediately stops & copies the clip to clipboard!
    if state.active.lock().map(|g| g.is_some()).unwrap_or(false) {
        log_line("hotkey: stopping active recording");
        let app_clone = app.clone();
        std::thread::spawn(move || {
            let _ = finish_and_copy_sync(app_clone);
        });
        return;
    }

    // Pressing Win+Shift+R while overlay or toolbar is already open cancels cleanly.
    if let Some(ov) = app.get_webview_window("overlay") {
        if ov.is_visible().unwrap_or(false) {
            *state.selected_rect.lock().unwrap() = None;
            hide_capture_chrome(app);
            return;
        }
    }

    hide_capture_chrome(app);
    let layout = query_desktop_layout();
    log_line(&format!(
        "hotkey: open overlay virtual=({},{}) {}x{} monitors={}",
        layout.virtual_x,
        layout.virtual_y,
        layout.virtual_width,
        layout.virtual_height,
        layout.monitors.len()
    ));
    if let Ok(mut g) = state.last_layout.lock() {
        *g = Some(layout.clone());
    }

    if let Some(ov) = app.get_webview_window("overlay") {
        let _ = ov.set_position(PhysicalPosition::new(layout.virtual_x, layout.virtual_y));
        let _ = ov.set_size(PhysicalSize::new(layout.virtual_width, layout.virtual_height));
        let _ = app.emit("overlay-open", &layout);
        let _ = ov.show();
        let _ = ov.set_always_on_top(true);
        let _ = ov.set_focus();
    }
}

#[tauri::command]
fn get_desktop_layout(state: State<AppState>) -> DesktopLayout {
    if let Ok(g) = state.last_layout.lock() {
        if let Some(ref l) = *g {
            return l.clone();
        }
    }
    let l = query_desktop_layout();
    if let Ok(mut g) = state.last_layout.lock() {
        *g = Some(l.clone());
    }
    l
}

#[tauri::command]
fn cancel_selection(app: AppHandle, state: State<AppState>) {
    log_line("cancel_selection");
    *state.selected_rect.lock().unwrap() = None;
    let _ = app.emit("recording-stopped", serde_json::json!({}));
    hide_capture_chrome(&app);
}

#[tauri::command]
fn confirm_selection(app: AppHandle, state: State<AppState>, rect: Rect) -> Result<(), String> {
    let layout = state
        .last_layout
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(query_desktop_layout);

    let target = resolve_capture_target(&rect, &layout.monitors)?;
    let norm = Rect {
        x: target.abs_x,
        y: target.abs_y,
        width: target.width,
        height: target.height,
    };
    log_line(&format!(
        "confirm_selection: ({},{}) {}x{} out_idx={} spans={}",
        norm.x, norm.y, norm.width, norm.height, target.output_idx, target.spans_multiple_monitors
    ));
    *state.selected_rect.lock().unwrap() = Some(norm.clone());

    if let Some(ov) = app.get_webview_window("overlay") {
        let _ = ov.hide();
    }

    // Click-through recording border placed 4 px OUTSIDE capture pixels so it never enters the video.
    let pad = 4i32;
    if let Some(bw) = app.get_webview_window("border") {
        let _ = bw.set_position(PhysicalPosition::new(norm.x - pad, norm.y - pad));
        let _ = bw.set_size(PhysicalSize::new(
            norm.width + (pad as u32) * 2,
            norm.height + (pad as u32) * 2,
        ));
        let _ = bw.set_ignore_cursor_events(true);
        let _ = app.emit(
            "border-state",
            serde_json::json!({ "recording": false, "paused": false }),
        );
        let _ = bw.show();
        apply_floating_tool_style(&bw, true);
        pin_topmost_no_activate(&bw);
    }

    // Show pure Win32 GDI play bar (ZERO WebView2!) right at the selection / top-center on full-screen.
    // Because it is pure GDI + SetWindowRgn + WDA_EXCLUDEFROMCAPTURE, DXGI DuplicateOutput1 sees
    // 100% straight through it — ZERO play bar, ZERO black box, ZERO yellow border!
    let opts = state.options.lock().unwrap().clone();
    let tb_w = 654i32;
    let tb_h = 44i32;
    let (tb_x, tb_y, overlaps) =
        place_toolbar_outside(&norm, tb_w, tb_h, target.output_idx, &layout.monitors);
    state
        .toolbar_overlaps_capture
        .store(overlaps, Ordering::SeqCst);
    native_bar::show_ready(tb_x, tb_y, opts);

    Ok(())
}

#[tauri::command]
fn start_new_snip(app: AppHandle) {
    handle_hotkey(&app);
}

fn start_recording_from_native(app: AppHandle, options: ClipOptions) {
    let state = app.state::<AppState>();
    log_line(&format!(
        "start_recording: fmt={} maxSec={} pc={} mic={}",
        options.format, options.max_sec, options.pc_audio, options.mic_audio
    ));
    *state.options.lock().unwrap() = options.clone();

    let Some(rect) = state.selected_rect.lock().unwrap().clone() else {
        native_bar::set_error("No capture region selected.".into());
        return;
    };
    let layout = state
        .last_layout
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(query_desktop_layout);

    let target = match resolve_capture_target(&rect, &layout.monitors) {
        Ok(t) => t,
        Err(e) => {
            native_bar::set_error(e);
            return;
        }
    };
    let fps = if options.format.eq_ignore_ascii_case("gif") {
        30
    } else {
        60
    };
    let pc = options.pc_audio;
    let mic = options.mic_audio;
    let max_sec = options.max_sec;

    if state.toolbar_overlaps_capture.load(Ordering::SeqCst) {
        if let Some(bw) = app.get_webview_window("border") {
            let _ = bw.hide();
        }
    }

    std::thread::spawn(move || {
        match ActiveRecording::start(target, fps, pc, mic) {
            Ok(rec) => {
                log_line(&format!(
                    "start_recording: RUNNING encoder={} pc={} mic={}",
                    rec.encoder, rec.pc_audio_enabled, rec.mic_audio_enabled
                ));
                let st = app.state::<AppState>();
                *st.active.lock().unwrap() = Some(rec);
                native_bar::set_recording(max_sec);
                let _ = app.emit(
                    "border-state",
                    serde_json::json!({ "recording": true, "paused": false }),
                );
            }
            Err(e) => {
                log_line(&format!("start_recording: ERROR {e}"));
                native_bar::set_error(e.clone());
                show_toast(&app, "Could not start recording", &e, true, None);
            }
        }
    });
}

fn handle_native_bar_action(app: &AppHandle, action: native_bar::BarAction) {
    let state = app.state::<AppState>();
    match action {
        native_bar::BarAction::Start(opts) => {
            start_recording_from_native(app.clone(), opts);
        }
        native_bar::BarAction::TogglePause => {
            let mut guard = state.active.lock().unwrap();
            if let Some(rec) = guard.as_mut() {
                let res = if rec.paused { rec.resume() } else { rec.pause() };
                if res.is_ok() {
                    let paused = rec.paused;
                    native_bar::set_paused(paused);
                    let _ = app.emit(
                        "border-state",
                        serde_json::json!({ "recording": !paused, "paused": paused }),
                    );
                }
            }
        }
        native_bar::BarAction::Stop => {
            let app_clone = app.clone();
            std::thread::spawn(move || {
                let _ = finish_and_copy_sync(app_clone);
            });
        }
        native_bar::BarAction::Discard => {
            log_line("discard_recording");
            if let Some(rec) = state.active.lock().unwrap().take() {
                std::thread::spawn(move || rec.discard());
            }
            *state.selected_rect.lock().unwrap() = None;
            hide_capture_chrome(app);
        }
        native_bar::BarAction::Cancel => {
            log_line("cancel_selection");
            *state.selected_rect.lock().unwrap() = None;
            hide_capture_chrome(app);
        }
        native_bar::BarAction::OpenSettings => {
            *state.selected_rect.lock().unwrap() = None;
            hide_capture_chrome(app);
            if let Some(sw) = app.get_webview_window("settings") {
                let _ = app.emit("settings-open", serde_json::json!({}));
                let _ = sw.center();
                let _ = sw.show();
                let _ = sw.unminimize();
                let _ = sw.set_focus();
            }
        }
        native_bar::BarAction::OptionsChanged(opts) => {
            *state.options.lock().unwrap() = opts;
        }
    }
}

#[tauri::command]
fn set_clip_options(state: State<AppState>, options: ClipOptions) {
    *state.options.lock().unwrap() = options;
}

#[tauri::command]
async fn start_recording(
    app: AppHandle,
    state: State<'_, AppState>,
    options: ClipOptions,
) -> Result<(), String> {
    log_line(&format!(
        "start_recording: fmt={} maxSec={} pc={} mic={}",
        options.format, options.max_sec, options.pc_audio, options.mic_audio
    ));
    *state.options.lock().unwrap() = options.clone();

    let rect = state
        .selected_rect
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "No capture region selected.".to_string())?;
    let layout = state
        .last_layout
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(query_desktop_layout);

    let target = resolve_capture_target(&rect, &layout.monitors)?;
    let fps = if options.format.eq_ignore_ascii_case("gif") {
        30
    } else {
        60
    };
    let pc = options.pc_audio;
    let mic = options.mic_audio;

    // Toolbar stays RIGHT IN PLACE on screen — its non-transparent rounded pill has
    // WDA_EXCLUDEFROMCAPTURE so DuplicateOutput1 sees straight through it (zero bar, zero black box!).
    // On full-screen captures, hide only the transparent border window so its edges don't intrude.
    if state.toolbar_overlaps_capture.load(Ordering::SeqCst) {
        if let Some(bw) = app.get_webview_window("border") {
            let _ = bw.hide();
        }
    }
    if let Some(tb) = app.get_webview_window("toolbar") {
        apply_see_through_pill(&tb, 340.0, 44.0);
    }

    // Run DXGI / FFmpeg / WASAPI startup off the main UI thread so the bar responds instantaneously!
    let rec_res =
        tauri::async_runtime::spawn_blocking(move || ActiveRecording::start(target, fps, pc, mic))
            .await
            .map_err(|e| format!("Recorder startup crashed: {e}"))?;

    let rec = match rec_res {
        Ok(r) => r,
        Err(e) => {
            log_line(&format!("start_recording: ERROR {e}"));
            if let Some(tb) = app.get_webview_window("toolbar") {
                let _ = tb.show();
                pin_topmost_no_activate(&tb);
            }
            show_toast(&app, "Could not start recording", &e, true, None);
            return Err(e);
        }
    };

    log_line(&format!(
        "start_recording: RUNNING encoder={} pc={} mic={}",
        rec.encoder, rec.pc_audio_enabled, rec.mic_audio_enabled
    ));
    *state.active.lock().unwrap() = Some(rec);

    let _ = app.emit(
        "border-state",
        serde_json::json!({ "recording": true, "paused": false }),
    );
    Ok(())
}

#[tauri::command]
fn toggle_pause(app: AppHandle, state: State<AppState>) -> Result<bool, String> {
    let mut guard = state.active.lock().unwrap();
    let rec = guard
        .as_mut()
        .ok_or_else(|| "Not currently recording.".to_string())?;
    if rec.paused {
        rec.resume()?;
    } else {
        rec.pause()?;
    }
    let paused = rec.paused;
    let _ = app.emit(
        "border-state",
        serde_json::json!({ "recording": !paused, "paused": paused }),
    );
    Ok(paused)
}

#[tauri::command]
async fn stop_recording(app: AppHandle) -> Result<CopiedClipInfo, String> {
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || finish_and_copy_sync(app_clone))
        .await
        .map_err(|e| format!("Finalizer failed: {e}"))?
}

#[tauri::command]
fn open_settings(app: AppHandle, state: State<AppState>) {
    *state.selected_rect.lock().unwrap() = None;
    hide_capture_chrome(&app);
    if let Some(sw) = app.get_webview_window("settings") {
        let _ = app.emit("settings-open", serde_json::json!({}));
        let _ = sw.center();
        let _ = sw.show();
        let _ = sw.unminimize();
        let _ = sw.set_focus();
    }
}

#[tauri::command]
fn get_settings(state: State<AppState>) -> Result<SettingsPayload, String> {
    let cfg = state.settings.lock().unwrap().clone();
    let dir = resolve_save_dir(&cfg)?;
    Ok(SettingsPayload {
        settings: cfg,
        effective_save_dir: dir.to_string_lossy().to_string(),
    })
}

#[tauri::command]
fn update_settings(
    state: State<AppState>,
    settings: AppSettings,
) -> Result<SettingsPayload, String> {
    let dir = resolve_save_dir(&settings)?;
    save_settings(&settings)?;
    {
        let mut guard = state.settings.lock().unwrap();
        *guard = settings.clone();
    }
    {
        let mut opts = state.options.lock().unwrap();
        opts.pc_audio = settings.default_pc_audio;
        opts.mic_audio = settings.default_mic_audio;
        opts.format = settings.default_format.clone();
    }
    Ok(SettingsPayload {
        settings,
        effective_save_dir: dir.to_string_lossy().to_string(),
    })
}

#[tauri::command]
async fn pick_save_folder(state: State<'_, AppState>) -> Result<Option<SettingsPayload>, String> {
    let cur_cfg = state.settings.lock().unwrap().clone();
    let cur_dir = resolve_save_dir(&cur_cfg).ok();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        pick_folder_dialog(cur_dir.as_deref())
    })
    .await
    .map_err(|e| format!("Folder dialog failed: {e}"))??;

    let Some(folder) = picked else {
        return Ok(None);
    };
    let mut next = state.settings.lock().unwrap().clone();
    next.save_dir = Some(folder);
    let dir = resolve_save_dir(&next)?;
    save_settings(&next)?;
    *state.settings.lock().unwrap() = next.clone();
    Ok(Some(SettingsPayload {
        settings: next,
        effective_save_dir: dir.to_string_lossy().to_string(),
    }))
}

#[tauri::command]
fn list_clips(state: State<AppState>) -> Result<Vec<ClipEntry>, String> {
    let cfg = state.settings.lock().unwrap().clone();
    let dir = resolve_save_dir(&cfg)?;
    Ok(list_clips_in_dir(&dir, &cfg.pinned_files))
}

#[tauri::command]
fn copy_clip_path(app: AppHandle, path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("Clip file no longer exists.".to_string());
    }
    clipboard::copy_file_to_clipboard(&p)?;
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Clip".to_string());
    show_toast(
        &app,
        "Clip copied — press Ctrl+V",
        &format!("{name} · Click to open folder"),
        false,
        Some(path),
    );
    Ok(())
}

#[tauri::command]
fn reveal_clip(path: String) -> Result<(), String> {
    open_in_explorer(&PathBuf::from(path))
}

#[tauri::command]
fn open_clips_folder(state: State<AppState>) -> Result<(), String> {
    let cfg = state.settings.lock().unwrap().clone();
    let dir = resolve_save_dir(&cfg)?;
    open_in_explorer(&dir)
}

#[tauri::command]
fn toggle_pin_clip(state: State<AppState>, file_name: String) -> Result<bool, String> {
    let mut cfg = state.settings.lock().unwrap();
    let pinned_now = if let Some(pos) = cfg
        .pinned_files
        .iter()
        .position(|p| p.eq_ignore_ascii_case(&file_name))
    {
        cfg.pinned_files.remove(pos);
        false
    } else {
        cfg.pinned_files.push(file_name);
        true
    };
    save_settings(&cfg)?;
    Ok(pinned_now)
}

#[tauri::command]
fn delete_clip(state: State<AppState>, path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .ok_or_else(|| "Invalid clip path.".to_string())?;
    if !is_vidsnip_clip_name(&name) {
        return Err("Refusing to delete non-VidSnip file.".to_string());
    }
    if p.is_file() {
        std::fs::remove_file(&p).map_err(|e| format!("Failed deleting clip: {e}"))?;
    }
    let mut cfg = state.settings.lock().unwrap();
    cfg.pinned_files.retain(|x| !x.eq_ignore_ascii_case(&name));
    let _ = save_settings(&cfg);
    Ok(())
}

#[tauri::command]
fn run_cleanup_now(state: State<AppState>) -> Result<CleanupReport, String> {
    let cfg = state.settings.lock().unwrap().clone();
    Ok(cleanup_old_clips(&cfg))
}

#[tauri::command]
fn discard_recording(app: AppHandle, state: State<AppState>) {
    log_line("discard_recording");
    if let Some(rec) = state.active.lock().unwrap().take() {
        std::thread::spawn(move || rec.discard());
    }
    *state.selected_rect.lock().unwrap() = None;
    let _ = app.emit("recording-stopped", serde_json::json!({}));
    hide_capture_chrome(&app);
}

pub fn run() {
    // Optional headless smoke-test mode for verifying the exact compiled release exe end-to-end.
    if std::env::args().any(|a| a == "--self-test") {
        let ff = find_ffmpeg().expect("ffmpeg not found");
        let enc = detect_best_encoder(&ff);
        let layout = query_desktop_layout();
        let m = layout.monitors.first().expect("no monitor");
        let sel = Rect {
            x: m.x + 200,
            y: m.y + 200,
            width: 640,
            height: 360,
        };
        let target = resolve_capture_target(&sel, &layout.monitors).expect("target");
        let rec = ActiveRecording::start(target, 60, true, false).expect("start 60fps");
        std::thread::sleep(Duration::from_millis(1200));
        let mp4 = rec.finish().expect("finish mp4");
        clipboard::copy_file_to_clipboard(&PathBuf::from(&mp4.path)).expect("clipboard");
        let _ = std::fs::remove_file(&mp4.path);
        println!(
            "SELF_TEST_OK: enc={} dur={:.2}s bytes={} pc_audio={}",
            enc, mp4.duration_sec, mp4.size_bytes, mp4.has_pc_audio
        );
        return;
    }

    let verify_seethrough = std::env::args().any(|a| a == "--verify-seethrough");

    if !verify_seethrough && !acquire_single_instance_mutex() {
        return;
    }

    let _ = clipboard::set_autostart_enabled(true);

    // Pre-warm FFmpeg path & hardware encoder probe off the UI thread right at daemon startup!
    std::thread::spawn(|| {
        match find_ffmpeg() {
            Ok(ff) => {
                let enc = detect_best_encoder(&ff);
                log_line(&format!("startup: ffmpeg={} encoder={}", ff.display(), enc));
            }
            Err(e) => log_line(&format!("startup: ffmpeg MISSING: {e}")),
        }
    });

    let app_state = AppState::from_disk();
    let startup_cfg = app_state.settings.lock().unwrap().clone();

    // Run quiet auto-cleanup of old unpinned VidSnip clips right on daemon startup!
    std::thread::spawn(move || {
        let rep = cleanup_old_clips(&startup_cfg);
        if rep.deleted_count > 0 {
            log_line(&format!(
                "startup auto-cleanup: removed {} old clip(s) ({} bytes)",
                rep.deleted_count, rep.freed_bytes
            ));
        }
    });

    tauri::Builder::default()
        .manage(app_state)
        .on_window_event(|win, ev| {
            // Closing the History & Settings window must HIDE it, NEVER exit the background daemon!
            if win.label() == "settings" {
                if let WindowEvent::CloseRequested { api, .. } = ev {
                    api.prevent_close();
                    let _ = win.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_desktop_layout,
            cancel_selection,
            confirm_selection,
            start_new_snip,
            set_clip_options,
            start_recording,
            toggle_pause,
            stop_recording,
            discard_recording,
            toast_set_hover,
            toast_clicked,
            open_settings,
            get_settings,
            update_settings,
            pick_save_folder,
            list_clips,
            copy_clip_path,
            reveal_clip,
            open_clips_folder,
            toggle_pin_clip,
            delete_clip,
            run_cleanup_now,
        ])
        .setup(move |app| {
            let bar_app = app.handle().clone();
            native_bar::init_native_bar(move |action| {
                handle_native_bar_action(&bar_app, action);
            });

            if verify_seethrough {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(250));
                    // Show REAL native Win32 GDI play bar in Recording state right over top-center sky!
                    native_bar::show_ready(2233, 18, ClipOptions::default());
                    std::thread::sleep(Duration::from_millis(100));
                    native_bar::set_recording(0);
                    std::thread::sleep(Duration::from_millis(250));
                    let layout = query_desktop_layout();
                    let sel = Rect { x: 2100, y: 0, width: 920, height: 120 };
                    if let Ok(target) = resolve_capture_target(&sel, &layout.monitors) {
                        if let Ok(rec) = ActiveRecording::start(target, 30, false, false) {
                            std::thread::sleep(Duration::from_millis(450));
                            if let Ok(mp4) = rec.finish() {
                                println!("VERIFY_MP4={}", mp4.path);
                            }
                        }
                    }
                    native_bar::hide();
                    handle.exit(0);
                });
                return Ok(());
            }
            // Lightweight topmost heartbeat: whenever border/bar are visible, keep them pinned
            // above any clicked app or video player behind the snip without stealing focus!
            let pin_app = app.handle().clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_millis(250));
                if let Some(bw) = pin_app.get_webview_window("border") {
                    if bw.is_visible().unwrap_or(false) {
                        pin_topmost_no_activate(&bw);
                    }
                }
                native_bar::pin_topmost();
            });
            let hk_handle = app.handle().clone();
            match hotkey::spawn_global_hotkey(move || {
                handle_hotkey(&hk_handle);
            }) {
                Ok(()) => log_line("startup: Win+Shift+R registered"),
                Err(e) => log_line(&format!("startup: hotkey error: {e}")),
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running VidSnip");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_bar_stays_at_top_center_of_selected_monitor() {
        let mons = vec![
            MonitorInfo {
                index: 0, hmonitor: 1, name: "DISPLAY1".into(),
                x: 0, y: 0, width: 5120, height: 1440,
                primary: true, hdr_enabled: true, sdr_white_nits: 200.0,
            },
            MonitorInfo {
                index: 1, hmonitor: 2, name: "DISPLAY2".into(),
                x: -1080, y: 0, width: 1080, height: 1920,
                primary: false, hdr_enabled: false, sdr_white_nits: 80.0,
            },
        ];
        let full = Rect { x: 0, y: 0, width: 5120, height: 1440 };
        let (rx, ry, overlaps) = place_toolbar_outside(&full, 620, 44, 0, &mons);
        assert!(overlaps);
        assert_eq!(rx, (5120 - 620) / 2);
        assert_eq!(ry, 18);
    }

    #[test]
    fn single_monitor_fullscreen_flags_overlap_cleanly() {
        let mons = vec![MonitorInfo {
            index: 0, hmonitor: 1, name: "DISPLAY1".into(),
            x: 0, y: 0, width: 5120, height: 1440,
            primary: true, hdr_enabled: true, sdr_white_nits: 200.0,
        }];
        let full = Rect { x: 0, y: 0, width: 5120, height: 1440 };
        let (_x, _y, overlaps) = place_toolbar_outside(&full, 700, 56, 0, &mons);
        assert!(overlaps);
    }
}
