//! Pure native Win32 GDI floating play bar (ZERO WebView2 / ZERO DirectComposition!).
//!
//! Why: On Windows 10 (build 19045), `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`
//! renders WebView2 DirectComposition surfaces as solid black boxes in DXGI `DuplicateOutput1`,
//! whereas a pure Win32 GDI window is 100% SEE-THROUGH (zero play bar, zero black box, AND zero
//! Windows 10 yellow capture border!).

use crate::ClipOptions;
use std::sync::mpsc::{self, Sender};
use std::sync::OnceLock;
use std::time::Instant;

#[derive(Debug, Clone)]
pub enum BarAction {
    Start(ClipOptions),
    TogglePause,
    Stop,
    Discard,
    Cancel,
    OpenSettings,
    OptionsChanged(ClipOptions),
}

#[derive(Debug, Clone)]
enum BarCmd {
    ShowReady { x: i32, y: i32, opts: ClipOptions },
    SetRecording { max_sec: u32 },
    SetPaused(bool),
    SetSaving,
    SetError(String),
    Hide,
    PinTopmost,
}

static BAR_TX: OnceLock<Sender<BarCmd>> = OnceLock::new();

#[cfg(windows)]
mod win_bar {
    use super::*;
    use std::cell::RefCell;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
        CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW,
        Ellipse, EndPaint, FillRect, GetStockObject, InvalidateRect, LineTo, MoveToEx,
        RoundRect, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_END_ELLIPSIS,
        DT_LEFT, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD, FW_SEMIBOLD, HDC, NULL_PEN,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        ReleaseCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowRect,
        KillTimer, LoadCursorW, PostMessageW, RegisterClassW, SendMessageW, SetTimer,
        SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW,
        CS_VREDRAW, HTCAPTION, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL, MSG,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
        WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
        WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    const WM_MOUSELEAVE: u32 = 0x02A3;

    const WM_BAR_CMD: u32 = WM_APP + 1;
    const TIMER_REC: usize = 1;
    const BAR_H: i32 = 44;

    const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ViewMode {
        Ready,
        Starting,
        Recording,
        Saving,
        Error,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HitId {
        Grip,
        Record,
        Len5,
        Len10,
        Len15,
        Len30,
        FmtMp4,
        FmtGif,
        PcAudio,
        MicAudio,
        Settings,
        Cancel,
        Pause,
        Stop,
        Discard,
        ErrClose,
    }

    #[derive(Clone)]
    struct ButtonBox {
        id: HitId,
        rect: RECT,
        label: String,
        bg: COLORREF,
        bg_hover: COLORREF,
        border: Option<COLORREF>,
        fg: COLORREF,
        bold: bool,
    }

    struct BarState {
        hwnd: HWND,
        visible: bool,
        mode: ViewMode,
        opts: ClipOptions,
        paused: bool,
        started_at: Option<Instant>,
        accum_ms: u64,
        max_sec: u32,
        error_msg: String,
        hover: Option<HitId>,
        tracking_leave: bool,
        buttons: Vec<ButtonBox>,
        width: i32,
        cb: Box<dyn Fn(BarAction) + Send + 'static>,
        rx: mpsc::Receiver<BarCmd>,
    }

    thread_local! {
        static STATE: RefCell<Option<BarState>> = const { RefCell::new(None) };
    }

    impl BarState {
        fn target_width(&self) -> i32 {
            match self.mode {
                ViewMode::Ready => 654,
                ViewMode::Starting => 144,
                ViewMode::Recording => {
                    if self.max_sec > 0 { 382 } else { 336 }
                }
                ViewMode::Saving => 156,
                ViewMode::Error => 420,
            }
        }

        fn rebuild_layout(&mut self) {
            self.buttons.clear();
            let y0 = 7;
            let y1 = BAR_H - 7;
            let mut x = 10;

            let mut push_btn = |x: &mut i32, id: HitId, w: i32, label: &str, bg: COLORREF, bg_h: COLORREF, border: Option<COLORREF>, fg: COLORREF, bold: bool| {
                self.buttons.push(ButtonBox {
                    id,
                    rect: RECT { left: *x, top: y0, right: *x + w, bottom: y1 },
                    label: label.to_string(),
                    bg,
                    bg_hover: bg_h,
                    border,
                    fg,
                    bold,
                });
                *x += w + 6;
            };

            let bg_def = rgb(31, 37, 49);
            let bg_def_h = rgb(49, 57, 74);
            let bg_red = rgb(239, 68, 68);
            let bg_red_h = rgb(220, 38, 38);
            let bg_on = rgb(22, 69, 44);
            let bg_on_h = rgb(28, 86, 55);
            let brd_on = Some(rgb(34, 197, 94));
            let fg_on = rgb(134, 239, 172);
            let bg_act = rgb(58, 66, 84);
            let fg_def = rgb(226, 232, 240);
            let fg_muted = rgb(148, 163, 184);
            let fg_white = rgb(255, 255, 255);
            let fg_danger = rgb(252, 165, 165);
            let bg_danger_h = rgb(95, 30, 38);

            match self.mode {
                ViewMode::Ready => {
                    push_btn(&mut x, HitId::Grip, 18, "⋮⋮", rgb(16, 19, 27), rgb(28, 33, 45), None, rgb(100, 116, 139), false);
                    push_btn(&mut x, HitId::Record, 82, "● Record", bg_red, bg_red_h, None, fg_white, true);
                    x += 4;
                    push_btn(&mut x, HitId::Len5, 34, "5s", bg_def, bg_red, None, fg_def, true);
                    push_btn(&mut x, HitId::Len10, 38, "10s", bg_def, bg_red, None, fg_def, true);
                    push_btn(&mut x, HitId::Len15, 38, "15s", bg_def, bg_red, None, fg_def, true);
                    push_btn(&mut x, HitId::Len30, 38, "30s", bg_def, bg_red, None, fg_def, true);
                    x += 4;
                    let mp4_on = self.opts.format.eq_ignore_ascii_case("mp4");
                    push_btn(
                        &mut x,
                        HitId::FmtMp4,
                        44,
                        "MP4",
                        if mp4_on { bg_act } else { bg_def },
                        bg_def_h,
                        if mp4_on { Some(rgb(148, 163, 184)) } else { None },
                        if mp4_on { fg_white } else { fg_muted },
                        true,
                    );
                    push_btn(
                        &mut x,
                        HitId::FmtGif,
                        40,
                        "GIF",
                        if !mp4_on { bg_act } else { bg_def },
                        bg_def_h,
                        if !mp4_on { Some(rgb(148, 163, 184)) } else { None },
                        if !mp4_on { fg_white } else { fg_muted },
                        true,
                    );
                    x += 4;
                    push_btn(
                        &mut x,
                        HitId::PcAudio,
                        80,
                        if self.opts.pc_audio { "PC Audio" } else { "PC Mute" },
                        if self.opts.pc_audio { bg_on } else { bg_def },
                        if self.opts.pc_audio { bg_on_h } else { bg_def_h },
                        if self.opts.pc_audio { brd_on } else { None },
                        if self.opts.pc_audio { fg_on } else { fg_muted },
                        true,
                    );
                    push_btn(
                        &mut x,
                        HitId::MicAudio,
                        56,
                        if self.opts.mic_audio { "Mic On" } else { "Mic" },
                        if self.opts.mic_audio { bg_on } else { bg_def },
                        if self.opts.mic_audio { bg_on_h } else { bg_def_h },
                        if self.opts.mic_audio { brd_on } else { None },
                        if self.opts.mic_audio { fg_on } else { fg_muted },
                        true,
                    );
                    push_btn(&mut x, HitId::Settings, 30, "⚙", bg_def, bg_def_h, None, fg_def, false);
                    push_btn(&mut x, HitId::Cancel, 30, "✕", bg_def, bg_danger_h, None, fg_danger, true);
                }
                ViewMode::Recording => {
                    push_btn(&mut x, HitId::Grip, 18, "⋮⋮", rgb(16, 19, 27), rgb(28, 33, 45), None, rgb(100, 116, 139), false);
                    x += if self.max_sec > 0 { 116 } else { 70 };
                    push_btn(
                        &mut x,
                        HitId::Pause,
                        78,
                        if self.paused { "▶ Resume" } else { "⏸ Pause" },
                        bg_def,
                        bg_def_h,
                        None,
                        fg_def,
                        true,
                    );
                    push_btn(&mut x, HitId::Stop, 76, "■ Stop", bg_red, bg_red_h, None, fg_white, true);
                    push_btn(&mut x, HitId::Discard, 30, "✕", bg_def, bg_danger_h, None, fg_danger, true);
                }
                ViewMode::Error => {
                    self.buttons.push(ButtonBox {
                        id: HitId::ErrClose,
                        rect: RECT { left: self.width - 38, top: y0, right: self.width - 8, bottom: y1 },
                        label: "✕".into(),
                        bg: bg_def,
                        bg_hover: bg_danger_h,
                        border: None,
                        fg: fg_danger,
                        bold: true,
                    });
                }
                ViewMode::Starting | ViewMode::Saving => {}
            }
        }

        fn apply_size_and_region(&mut self, keep_center: bool, forced_pos: Option<(i32, i32)>) {
            let new_w = self.target_width();
            let mut x = 0;
            let mut y = 0;
            if let Some((fx, fy)) = forced_pos {
                x = fx;
                y = fy;
            } else {
                let mut rc = RECT::default();
                if unsafe { GetWindowRect(self.hwnd, &mut rc) }.is_ok() {
                    if keep_center {
                        let cx = (rc.left + rc.right) / 2;
                        x = cx - new_w / 2;
                    } else {
                        x = rc.left;
                    }
                    y = rc.top;
                }
            }
            self.width = new_w;
            self.rebuild_layout();
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    new_w,
                    BAR_H,
                    SWP_NOACTIVATE,
                );
                let rgn = CreateRoundRectRgn(0, 0, new_w + 1, BAR_H + 1, 22, 22);
                let _ = SetWindowRgn(self.hwnd, Some(rgn), true);
                let _ = SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE);
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }

        fn elapsed_sec(&self) -> f64 {
            let extra = if self.paused {
                0
            } else {
                self.started_at.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0)
            };
            (self.accum_ms + extra) as f64 / 1000.0
        }

        fn format_time(sec: f64) -> String {
            let s = sec.max(0.0).floor() as u64;
            format!("{:02}:{:02}", s / 60, s % 60)
        }

        fn hit_test(&self, pt: POINT) -> Option<HitId> {
            for b in &self.buttons {
                if pt.x >= b.rect.left
                    && pt.x < b.rect.right
                    && pt.y >= b.rect.top
                    && pt.y < b.rect.bottom
                {
                    return Some(b.id);
                }
            }
            None
        }

        fn process_commands(&mut self) {
            while let Ok(cmd) = self.rx.try_recv() {
                match cmd {
                    BarCmd::ShowReady { x, y, opts } => {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), TIMER_REC);
                        }
                        self.opts = opts;
                        self.mode = ViewMode::Ready;
                        self.paused = false;
                        self.started_at = None;
                        self.accum_ms = 0;
                        self.max_sec = 0;
                        self.hover = None;
                        self.visible = true;
                        self.apply_size_and_region(false, Some((x, y)));
                        unsafe {
                            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                            let _ = SetWindowPos(
                                self.hwnd,
                                Some(HWND_TOPMOST),
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                            );
                            let _ = SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE);
                        }
                    }
                    BarCmd::SetRecording { max_sec } => {
                        self.mode = ViewMode::Recording;
                        self.paused = false;
                        self.accum_ms = 0;
                        self.max_sec = max_sec;
                        self.started_at = Some(Instant::now());
                        self.hover = None;
                        self.apply_size_and_region(true, None);
                        unsafe {
                            let _ = SetTimer(Some(self.hwnd), TIMER_REC, 150, None);
                        }
                    }
                    BarCmd::SetPaused(p) => {
                        if p && !self.paused {
                            if let Some(t) = self.started_at.take() {
                                self.accum_ms += t.elapsed().as_millis() as u64;
                            }
                        } else if !p && self.paused {
                            self.started_at = Some(Instant::now());
                        }
                        self.paused = p;
                        self.rebuild_layout();
                        unsafe {
                            let _ = InvalidateRect(Some(self.hwnd), None, false);
                        }
                    }
                    BarCmd::SetSaving => {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), TIMER_REC);
                        }
                        self.mode = ViewMode::Saving;
                        self.hover = None;
                        self.apply_size_and_region(true, None);
                    }
                    BarCmd::SetError(msg) => {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), TIMER_REC);
                        }
                        self.mode = ViewMode::Error;
                        self.error_msg = msg;
                        self.hover = None;
                        self.visible = true;
                        self.apply_size_and_region(true, None);
                        unsafe {
                            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                        }
                    }
                    BarCmd::Hide => {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), TIMER_REC);
                            let _ = ShowWindow(self.hwnd, SW_HIDE);
                        }
                        self.visible = false;
                        self.hover = None;
                    }
                    BarCmd::PinTopmost => {
                        if self.visible {
                            unsafe {
                                let _ = SetWindowPos(
                                    self.hwnd,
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
                }
            }
        }

        fn paint(&self, hdc_win: HDC) {
            unsafe {
                let w = self.width;
                let h = BAR_H;
                let mem_dc = CreateCompatibleDC(Some(hdc_win));
                let bmp = CreateCompatibleBitmap(hdc_win, w, h);
                let old_bmp = SelectObject(mem_dc, bmp.into());

                // Background pill + crisp 1px border
                let bg_br = CreateSolidBrush(rgb(16, 19, 27));
                let brd_pen = CreatePen(PS_SOLID, 1, rgb(62, 72, 92));
                let old_br = SelectObject(mem_dc, bg_br.into());
                let old_pen = SelectObject(mem_dc, brd_pen.into());
                let full_rc = RECT { left: 0, top: 0, right: w, bottom: h };
                FillRect(mem_dc, &full_rc, bg_br);
                let _ = RoundRect(mem_dc, 0, 0, w, h, 22, 22);
                SelectObject(mem_dc, old_pen);
                SelectObject(mem_dc, old_br);
                let _ = DeleteObject(brd_pen.into());
                let _ = DeleteObject(bg_br.into());

                let font_name: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
                let font_reg = CreateFontW(
                    -15, 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0,
                    DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    PCWSTR(font_name.as_ptr()),
                );
                let font_bold = CreateFontW(
                    -15, 0, 0, 0, FW_BOLD.0 as i32, 0, 0, 0,
                    DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    PCWSTR(font_name.as_ptr()),
                );

                SetBkMode(mem_dc, TRANSPARENT);
                let null_pen = GetStockObject(NULL_PEN);

                // Draw buttons
                for b in &self.buttons {
                    let hovered = self.hover == Some(b.id);
                    let fill = CreateSolidBrush(if hovered { b.bg_hover } else { b.bg });
                    let ob = SelectObject(mem_dc, fill.into());
                    let op = if let Some(bc) = b.border {
                        let p = CreatePen(PS_SOLID, 1, bc);
                        let prev = SelectObject(mem_dc, p.into());
                        let _ = RoundRect(
                            mem_dc,
                            b.rect.left,
                            b.rect.top,
                            b.rect.right,
                            b.rect.bottom,
                            12,
                            12,
                        );
                        SelectObject(mem_dc, prev);
                        let _ = DeleteObject(p.into());
                        None
                    } else {
                        let prev = SelectObject(mem_dc, null_pen);
                        let _ = RoundRect(
                            mem_dc,
                            b.rect.left,
                            b.rect.top,
                            b.rect.right + 1,
                            b.rect.bottom + 1,
                            12,
                            12,
                        );
                        Some(prev)
                    };
                    if let Some(prev) = op {
                        SelectObject(mem_dc, prev);
                    }
                    SelectObject(mem_dc, ob);
                    let _ = DeleteObject(fill.into());

                    let of = SelectObject(mem_dc, if b.bold { font_bold.into() } else { font_reg.into() });
                    SetTextColor(mem_dc, b.fg);
                    let mut wide: Vec<u16> = b.label.encode_utf16().collect();
                    let mut r = b.rect;
                    DrawTextW(mem_dc, &mut wide, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    SelectObject(mem_dc, of);
                }

                // Draw mode-specific status elements (dot + timer / status text)
                match self.mode {
                    ViewMode::Ready => {
                        // Subtle vertical separators
                        let sep_pen = CreatePen(PS_SOLID, 1, rgb(44, 52, 68));
                        let op = SelectObject(mem_dc, sep_pen.into());
                        for &sx in &[119, 297, 395] {
                            let _ = MoveToEx(mem_dc, sx, 11, None);
                            let _ = LineTo(mem_dc, sx, BAR_H - 11);
                        }
                        SelectObject(mem_dc, op);
                        let _ = DeleteObject(sep_pen.into());
                    }
                    ViewMode::Starting => {
                        let dot_br = CreateSolidBrush(rgb(239, 68, 68));
                        let ob = SelectObject(mem_dc, dot_br.into());
                        let op = SelectObject(mem_dc, null_pen);
                        let _ = Ellipse(mem_dc, 18, 17, 28, 27);
                        SelectObject(mem_dc, op);
                        SelectObject(mem_dc, ob);
                        let _ = DeleteObject(dot_br.into());

                        let of = SelectObject(mem_dc, font_bold.into());
                        SetTextColor(mem_dc, rgb(248, 250, 252));
                        let mut wide: Vec<u16> = "Starting...".encode_utf16().collect();
                        let mut r = RECT { left: 34, top: 0, right: w - 10, bottom: h };
                        DrawTextW(mem_dc, &mut wide, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                        SelectObject(mem_dc, of);
                    }
                    ViewMode::Recording => {
                        let dot_col = if self.paused { rgb(245, 158, 11) } else { rgb(239, 68, 68) };
                        let dot_br = CreateSolidBrush(dot_col);
                        let ob = SelectObject(mem_dc, dot_br.into());
                        let op = SelectObject(mem_dc, null_pen);
                        let _ = Ellipse(mem_dc, 36, 17, 46, 27);
                        SelectObject(mem_dc, op);
                        SelectObject(mem_dc, ob);
                        let _ = DeleteObject(dot_br.into());

                        let elapsed = self.elapsed_sec();
                        let txt = if self.max_sec > 0 {
                            format!("{} / {}", Self::format_time(elapsed), Self::format_time(self.max_sec as f64))
                        } else {
                            Self::format_time(elapsed)
                        };
                        let of = SelectObject(mem_dc, font_bold.into());
                        SetTextColor(mem_dc, rgb(248, 250, 252));
                        let mut wide: Vec<u16> = txt.encode_utf16().collect();
                        let timer_r = if self.max_sec > 0 { 148 } else { 102 };
                        let mut r = RECT { left: 52, top: 0, right: timer_r, bottom: h };
                        DrawTextW(mem_dc, &mut wide, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                        SelectObject(mem_dc, of);
                    }
                    ViewMode::Saving => {
                        let of = SelectObject(mem_dc, font_bold.into());
                        SetTextColor(mem_dc, rgb(147, 197, 253));
                        let mut wide: Vec<u16> = "Copying clip...".encode_utf16().collect();
                        let mut r = RECT { left: 10, top: 0, right: w - 10, bottom: h };
                        DrawTextW(mem_dc, &mut wide, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                        SelectObject(mem_dc, of);
                    }
                    ViewMode::Error => {
                        let of = SelectObject(mem_dc, font_reg.into());
                        SetTextColor(mem_dc, rgb(252, 165, 165));
                        let mut wide: Vec<u16> = self.error_msg.encode_utf16().collect();
                        let mut r = RECT { left: 14, top: 0, right: w - 44, bottom: h };
                        DrawTextW(mem_dc, &mut wide, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                        SelectObject(mem_dc, of);
                    }
                }

                let _ = DeleteObject(font_reg.into());
                let _ = DeleteObject(font_bold.into());

                let _ = BitBlt(hdc_win, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(mem_dc);
            }
        }

        fn handle_click(&mut self, id: HitId) {
            match id {
                HitId::Grip => {
                    unsafe {
                        let _ = ReleaseCapture();
                        SendMessageW(
                            self.hwnd,
                            WM_NCLBUTTONDOWN,
                            Some(WPARAM(HTCAPTION as usize)),
                            Some(LPARAM(0)),
                        );
                    }
                }
                HitId::Record => {
                    self.opts.max_sec = 0;
                    self.mode = ViewMode::Starting;
                    self.apply_size_and_region(true, None);
                    (self.cb)(BarAction::Start(self.opts.clone()));
                }
                HitId::Len5 | HitId::Len10 | HitId::Len15 | HitId::Len30 => {
                    self.opts.max_sec = match id {
                        HitId::Len5 => 5,
                        HitId::Len10 => 10,
                        HitId::Len15 => 15,
                        _ => 30,
                    };
                    self.mode = ViewMode::Starting;
                    self.apply_size_and_region(true, None);
                    (self.cb)(BarAction::Start(self.opts.clone()));
                }
                HitId::FmtMp4 => {
                    self.opts.format = "mp4".into();
                    self.rebuild_layout();
                    unsafe { let _ = InvalidateRect(Some(self.hwnd), None, false); }
                    (self.cb)(BarAction::OptionsChanged(self.opts.clone()));
                }
                HitId::FmtGif => {
                    self.opts.format = "gif".into();
                    self.rebuild_layout();
                    unsafe { let _ = InvalidateRect(Some(self.hwnd), None, false); }
                    (self.cb)(BarAction::OptionsChanged(self.opts.clone()));
                }
                HitId::PcAudio => {
                    self.opts.pc_audio = !self.opts.pc_audio;
                    self.rebuild_layout();
                    unsafe { let _ = InvalidateRect(Some(self.hwnd), None, false); }
                    (self.cb)(BarAction::OptionsChanged(self.opts.clone()));
                }
                HitId::MicAudio => {
                    self.opts.mic_audio = !self.opts.mic_audio;
                    self.rebuild_layout();
                    unsafe { let _ = InvalidateRect(Some(self.hwnd), None, false); }
                    (self.cb)(BarAction::OptionsChanged(self.opts.clone()));
                }
                HitId::Settings => (self.cb)(BarAction::OpenSettings),
                HitId::Cancel => (self.cb)(BarAction::Cancel),
                HitId::Pause => (self.cb)(BarAction::TogglePause),
                HitId::Stop => {
                    unsafe { let _ = KillTimer(Some(self.hwnd), TIMER_REC); }
                    self.mode = ViewMode::Saving;
                    self.apply_size_and_region(true, None);
                    (self.cb)(BarAction::Stop);
                }
                HitId::Discard => {
                    unsafe { let _ = KillTimer(Some(self.hwnd), TIMER_REC); }
                    (self.cb)(BarAction::Discard);
                }
                HitId::ErrClose => {
                    self.mode = ViewMode::Ready;
                    self.apply_size_and_region(true, None);
                }
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_BAR_CMD => {
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        st.process_commands();
                    }
                });
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                STATE.with(|cell| {
                    if let Some(ref st) = *cell.borrow() {
                        st.paint(hdc);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        if !st.tracking_leave {
                            let mut tme = TRACKMOUSEEVENT {
                                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                dwHoverTime: 0,
                            };
                            let _ = TrackMouseEvent(&mut tme);
                            st.tracking_leave = true;
                        }
                        let next = st.hit_test(POINT { x, y });
                        if next != st.hover {
                            st.hover = next;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        st.tracking_leave = false;
                        if st.hover.is_some() {
                            st.hover = None;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                });
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let cur_id = STATE.with(|cell| {
                    cell.borrow().as_ref().and_then(|st| st.hover).map(|h| {
                        if h == HitId::Grip { IDC_SIZEALL } else { IDC_HAND }
                    })
                });
                let cursor = LoadCursorW(None, cur_id.unwrap_or(IDC_ARROW));
                if let Ok(c) = cursor {
                    windows::Win32::UI::WindowsAndMessaging::SetCursor(Some(c));
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        if let Some(id) = st.hit_test(POINT { x, y }) {
                            st.handle_click(id);
                        } else {
                            // Drag anywhere on empty bar background too!
                            let _ = ReleaseCapture();
                            SendMessageW(
                                hwnd,
                                WM_NCLBUTTONDOWN,
                                Some(WPARAM(HTCAPTION as usize)),
                                Some(LPARAM(0)),
                            );
                        }
                    }
                });
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u32;
                STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        if st.mode == ViewMode::Ready {
                            if vk == 0x1B {
                                st.handle_click(HitId::Cancel);
                            } else if vk == 0x0D || vk == 0x20 {
                                st.handle_click(HitId::Record);
                            }
                        }
                    }
                });
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_REC {
                    STATE.with(|cell| {
                        if let Some(ref mut st) = *cell.borrow_mut() {
                            if st.mode == ViewMode::Recording {
                                let sec = st.elapsed_sec();
                                let _ = InvalidateRect(Some(hwnd), None, false);
                                if st.max_sec > 0 && sec >= st.max_sec as f64 {
                                    st.handle_click(HitId::Stop);
                                }
                            }
                        }
                    });
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    static BAR_HWND: OnceLock<isize> = OnceLock::new();

    pub fn init(on_action: impl Fn(BarAction) + Send + 'static) {
        let (tx, rx) = mpsc::channel::<BarCmd>();
        let _ = BAR_TX.set(tx);

        std::thread::Builder::new()
            .name("vidsnip-native-bar".into())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let cls_name: Vec<u16> = "VidSnipNativeBarClass\0".encode_utf16().collect();
                let wc = WNDCLASSW {
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: PCWSTR(cls_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let title: Vec<u16> = "VidSnip Bar\0".encode_utf16().collect();
                let Ok(hwnd) = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                    PCWSTR(cls_name.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP,
                    0,
                    0,
                    654,
                    BAR_H,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    return;
                };

                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let _ = BAR_HWND.set(hwnd.0 as isize);

                STATE.with(|cell| {
                    *cell.borrow_mut() = Some(BarState {
                        hwnd,
                        visible: false,
                        mode: ViewMode::Ready,
                        opts: ClipOptions::default(),
                        paused: false,
                        started_at: None,
                        accum_ms: 0,
                        max_sec: 0,
                        error_msg: String::new(),
                        hover: None,
                        tracking_leave: false,
                        buttons: Vec::new(),
                        width: 654,
                        cb: Box::new(on_action),
                        rx,
                    });
                });

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok();
    }

    pub fn send(cmd: BarCmd) {
        if let Some(tx) = BAR_TX.get() {
            let _ = tx.send(cmd);
        }
        if let Some(&raw) = BAR_HWND.get() {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_BAR_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[cfg(not(windows))]
mod win_bar {
    use super::*;
    pub fn init(_on_action: impl Fn(BarAction) + Send + 'static) {}
    pub fn send(_cmd: BarCmd) {}
}

pub fn init_native_bar(on_action: impl Fn(BarAction) + Send + 'static) {
    win_bar::init(on_action);
}

pub fn show_ready(x: i32, y: i32, opts: ClipOptions) {
    win_bar::send(BarCmd::ShowReady { x, y, opts });
}

pub fn set_recording(max_sec: u32) {
    win_bar::send(BarCmd::SetRecording { max_sec });
}

pub fn set_paused(paused: bool) {
    win_bar::send(BarCmd::SetPaused(paused));
}

pub fn set_saving() {
    win_bar::send(BarCmd::SetSaving);
}

pub fn set_error(msg: String) {
    win_bar::send(BarCmd::SetError(msg));
}

pub fn hide() {
    win_bar::send(BarCmd::Hide);
}

pub fn pin_topmost() {
    win_bar::send(BarCmd::PinTopmost);
}
