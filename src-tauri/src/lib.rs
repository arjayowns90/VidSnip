pub mod audio;
pub mod clipboard;
pub mod dxgi_cap;
pub mod hotkey;
pub mod monitors;
pub mod recorder;

use monitors::{query_desktop_layout, resolve_capture_target, DesktopLayout, MonitorInfo, Rect};
use recorder::{detect_best_encoder, export_gif, find_ffmpeg, ActiveRecording};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, State};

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

#[derive(Default)]
pub struct AppState {
    pub active: Mutex<Option<ActiveRecording>>,
    pub selected_rect: Mutex<Option<Rect>>,
    pub last_layout: Mutex<Option<DesktopLayout>>,
    pub options: Mutex<ClipOptions>,
    pub finalizing: AtomicBool,
    pub toolbar_overlaps_capture: AtomicBool,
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
    for label in ["overlay", "border", "toolbar"] {
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.hide();
        }
    }
}

fn show_toast(app: &AppHandle, title: &str, subtitle: &str, is_error: bool) {
    let layout = query_desktop_layout();
    let prim = layout
        .monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| layout.monitors.first());

    if let Some(tw) = app.get_webview_window("toast") {
        let sf = tw.scale_factor().unwrap_or(1.0);
        let tw_w = (360.0 * sf).round() as i32;
        let tw_h = (58.0 * sf).round() as i32;
        let (tx, ty) = prim
            .map(|m| {
                (
                    m.x + m.width as i32 - tw_w - 20,
                    m.y + m.height as i32 - tw_h - 60,
                )
            })
            .unwrap_or((1500, 940));
        let _ = tw.set_ignore_cursor_events(true);
        let _ = tw.set_position(PhysicalPosition::new(tx.max(12), ty.max(12)));
        let _ = tw.set_size(LogicalSize::new(360.0, 58.0));
        let _ = app.emit(
            "toast-show",
            serde_json::json!({
                "title": title,
                "subtitle": subtitle,
                "isError": is_error,
            }),
        );
        let _ = tw.show();
        apply_floating_tool_style(&tw, true);
        pin_topmost_no_activate(&tw);

        let app_clone = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2600));
            if let Some(w) = app_clone.get_webview_window("toast") {
                let _ = w.hide();
            }
        });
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

    log_line("finish_and_copy: finalizing recording");
    let finish_res = rec.finish();
    let result = match finish_res {
        Ok(mp4) => {
            log_line(&format!(
                "finish_and_copy: MP4 ok {} ({:.2}s, {} bytes)",
                mp4.file_name, mp4.duration_sec, mp4.size_bytes
            ));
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
                            &format!("{} ({})", gif.file_name, sz),
                            false,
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
                        show_toast(&app, "MP4 copied (GIF failed)", &e, true);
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
                    &format!("{:.1}s · {}", mp4.duration_sec, sz),
                    false,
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
            show_toast(&app, "Recording failed", &e, true);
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

    // Place compact play bar cleanly near the selection (or top-center on full-screen).
    // Because toolbar is a non-transparent rounded-region window with WDA_EXCLUDEFROMCAPTURE,
    // DXGI DuplicateOutput1 sees straight through it — ZERO play bar, ZERO black box, ZERO yellow border!
    let opts = state.options.lock().unwrap().clone();
    if let Some(tb) = app.get_webview_window("toolbar") {
        let sf = tb.scale_factor().unwrap_or(1.0);
        let tb_w = (620.0 * sf).round() as i32;
        let tb_h = (44.0 * sf).round() as i32;

        let (tb_x, tb_y, overlaps) =
            place_toolbar_outside(&norm, tb_w, tb_h, target.output_idx, &layout.monitors);
        state
            .toolbar_overlaps_capture
            .store(overlaps, Ordering::SeqCst);

        let _ = tb.set_position(PhysicalPosition::new(tb_x, tb_y));
        let _ = tb.set_size(LogicalSize::new(620.0, 44.0));
        let _ = app.emit(
            "toolbar-ready",
            serde_json::json!({
                "rect": norm,
                "options": opts,
            }),
        );
        let _ = tb.show();
        let _ = tb.set_size(LogicalSize::new(620.0, 44.0));
        apply_floating_tool_style(&tb, false);
        apply_see_through_pill(&tb, 620.0, 44.0);
        pin_topmost_no_activate(&tb);
        let _ = tb.set_focus();
    }

    Ok(())
}

#[tauri::command]
fn start_new_snip(app: AppHandle) {
    handle_hotkey(&app);
}

#[tauri::command]
fn resize_toolbar(app: AppHandle, width: f64, height: f64) {
    if let Some(tb) = app.get_webview_window("toolbar") {
        let sf = tb.scale_factor().unwrap_or(1.0);
        let new_pw = (width * sf).round() as i32;
        if let (Ok(pos), Ok(size)) = (tb.outer_position(), tb.outer_size()) {
            let center_x = pos.x + (size.width as i32) / 2;
            let new_x = center_x - new_pw / 2;
            let _ = tb.set_position(PhysicalPosition::new(new_x, pos.y));
        }
        let _ = tb.set_size(LogicalSize::new(width, height));
        apply_see_through_pill(&tb, width, height);
        pin_topmost_no_activate(&tb);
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
            show_toast(&app, "Could not start recording", &e, true);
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

    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            get_desktop_layout,
            cancel_selection,
            confirm_selection,
            start_new_snip,
            resize_toolbar,
            set_clip_options,
            start_recording,
            toggle_pause,
            stop_recording,
            discard_recording,
        ])
        .setup(move |app| {
            if verify_seethrough {
                let handle = app.handle().clone();
                if let Some(tb) = app.get_webview_window("toolbar") {
                    let _ = tb.set_position(PhysicalPosition::new(1700, 420));
                    let _ = tb.set_size(LogicalSize::new(620.0, 44.0));
                    let _ = tb.show();
                    apply_floating_tool_style(&tb, false);
                    apply_see_through_pill(&tb, 620.0, 44.0);
                    pin_topmost_no_activate(&tb);
                }
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    let layout = query_desktop_layout();
                    let sel = Rect { x: 1620, y: 380, width: 780, height: 130 };
                    if let Ok(target) = resolve_capture_target(&sel, &layout.monitors) {
                        if let Ok(rec) = ActiveRecording::start(target, 30, false, false) {
                            std::thread::sleep(Duration::from_millis(450));
                            if let Ok(mp4) = rec.finish() {
                                println!("VERIFY_MP4={}", mp4.path);
                            }
                        }
                    }
                    handle.exit(0);
                });
                return Ok(());
            }
            // Lightweight topmost heartbeat: whenever border/toolbar are visible, keep them pinned
            // above any clicked app or video player behind the snip without stealing focus!
            let pin_app = app.handle().clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_millis(250));
                if let Some(bw) = pin_app.get_webview_window("border") {
                    if bw.is_visible().unwrap_or(false) {
                        pin_topmost_no_activate(&bw);
                    }
                }
                if let Some(tb) = pin_app.get_webview_window("toolbar") {
                    if tb.is_visible().unwrap_or(false) {
                        pin_topmost_no_activate(&tb);
                    }
                }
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
