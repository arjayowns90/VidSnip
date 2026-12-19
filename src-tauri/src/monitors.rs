use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub index: u32,
    pub hmonitor: u64,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub hdr_enabled: bool,
    pub sdr_white_nits: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowRectInfo {
    pub hwnd: isize,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopLayout {
    pub virtual_x: i32,
    pub virtual_y: i32,
    pub virtual_width: u32,
    pub virtual_height: u32,
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub monitors: Vec<MonitorInfo>,
    pub windows: Vec<WindowRectInfo>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaptureTarget {
    pub output_idx: u32,
    pub hmonitor: u64,
    pub monitor_width: u32,
    pub monitor_height: u32,
    pub local_x: u32,
    pub local_y: u32,
    pub abs_x: i32,
    pub abs_y: i32,
    pub width: u32,
    pub height: u32,
    pub spans_multiple_monitors: bool,
    pub hdr_enabled: bool,
    pub sdr_white_nits: f32,
}

/// Normalize a desktop selection rectangle into even pixel dimensions mapped to the best monitor.
pub fn resolve_capture_target(sel: &Rect, monitors: &[MonitorInfo]) -> Result<CaptureTarget, String> {
    if sel.width < 16 || sel.height < 16 {
        return Err("Selection is too small (minimum 16×16 px).".to_string());
    }
    if monitors.is_empty() {
        return Err("No displays detected.".to_string());
    }

    let sel_r = sel.x + sel.width as i32;
    let sel_b = sel.y + sel.height as i32;

    // Pick monitor with largest intersection area with selection.
    let mut best_mon: Option<&MonitorInfo> = None;
    let mut best_area: i64 = -1;
    let mut touched_monitors = 0u32;

    for m in monitors {
        let mr = m.x + m.width as i32;
        let mb = m.y + m.height as i32;
        let ix0 = sel.x.max(m.x);
        let iy0 = sel.y.max(m.y);
        let ix1 = sel_r.min(mr);
        let iy1 = sel_b.min(mb);
        if ix1 > ix0 && iy1 > iy0 {
            touched_monitors += 1;
            let area = (ix1 - ix0) as i64 * (iy1 - iy0) as i64;
            if area > best_area {
                best_area = area;
                best_mon = Some(m);
            }
        }
    }

    let mon = best_mon.unwrap_or(&monitors[0]);
    let spans = touched_monitors > 1;

    if spans {
        // Multi-monitor span uses gdigrab with virtual desktop coordinates, forced even dimensions.
        let w = (sel.width & !1).max(16);
        let h = (sel.height & !1).max(16);
        return Ok(CaptureTarget {
            output_idx: mon.index,
            hmonitor: mon.hmonitor,
            monitor_width: mon.width,
            monitor_height: mon.height,
            local_x: 0,
            local_y: 0,
            abs_x: sel.x,
            abs_y: sel.y,
            width: w,
            height: h,
            spans_multiple_monitors: true,
            hdr_enabled: false,
            sdr_white_nits: 80.0,
        });
    }

    // Clamp cleanly inside chosen monitor & force even dimensions for H.264 yuv420p.
    let mr = mon.x + mon.width as i32;
    let mb = mon.y + mon.height as i32;
    let x0 = sel.x.clamp(mon.x, mr - 16);
    let y0 = sel.y.clamp(mon.y, mb - 16);
    let max_w = (mr - x0) as u32;
    let max_h = (mb - y0) as u32;
    let mut w = sel.width.min(max_w) & !1;
    let mut h = sel.height.min(max_h) & !1;
    if w < 16 {
        w = 16.min(max_w & !1);
    }
    if h < 16 {
        h = 16.min(max_h & !1);
    }

    Ok(CaptureTarget {
        output_idx: mon.index,
        hmonitor: mon.hmonitor,
        monitor_width: mon.width,
        monitor_height: mon.height,
        local_x: (x0 - mon.x) as u32,
        local_y: (y0 - mon.y) as u32,
        abs_x: x0,
        abs_y: y0,
        width: w,
        height: h,
        spans_multiple_monitors: false,
        hdr_enabled: mon.hdr_enabled,
        sdr_white_nits: mon.sdr_white_nits,
    })
}

/// Query Windows DisplayConfig for each monitor's exact HDR enabled state and SDR white level in nits
/// (identical to 2cord hdrcap.cpp: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO + GET_SDR_WHITE_LEVEL).
#[cfg(windows)]
fn query_hdr_info_by_device() -> std::collections::HashMap<String, (bool, f32)> {
    use std::collections::HashMap;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };

    let mut map = HashMap::new();
    let mut num_paths = 0u32;
    let mut num_modes = 0u32;
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
            .is_err()
            || num_paths == 0
        {
            return map;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); num_paths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); num_modes as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut num_paths,
            paths.as_mut_ptr(),
            &mut num_modes,
            modes.as_mut_ptr(),
            None,
        )
        .is_err()
        {
            return map;
        }
        for path in &paths[..num_paths as usize] {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src_name.header) != 0 {
                continue;
            }
            let dev_name: String = String::from_utf16_lossy(
                &src_name
                    .viewGdiDeviceName
                    .iter()
                    .copied()
                    .take_while(|&c| c != 0)
                    .collect::<Vec<u16>>(),
            );

            let mut adv = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            let hdr_on = if DisplayConfigGetDeviceInfo(&mut adv.header) == 0 {
                (adv.Anonymous.value & 2) != 0
            } else {
                false
            };

            let mut wl = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                SDRWhiteLevel: 1000,
            };
            let sdr_nits = if DisplayConfigGetDeviceInfo(&mut wl.header) == 0 && wl.SDRWhiteLevel > 0
            {
                ((wl.SDRWhiteLevel as f32) / 1000.0 * 80.0).clamp(80.0, 1000.0)
            } else {
                80.0
            };

            map.insert(dev_name, (hdr_on, sdr_nits));
        }
    }
    map
}

#[cfg(windows)]
pub fn query_desktop_layout() -> DesktopLayout {
    use std::ffi::c_void;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    };
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetCursorPos, GetSystemMetrics, GetWindowLongW, GetWindowRect,
        GetWindowTextLengthW, GetWindowTextW, IsIconic, IsWindowVisible, GWL_EXSTYLE,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        WS_EX_TOOLWINDOW,
    };

    const MONITORINFOF_PRIMARY: u32 = 1;

    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1) as u32;
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1) as u32;

    let mut monitors: Vec<MonitorInfo> = Vec::new();

    unsafe extern "system" fn mon_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<MonitorInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let raw_name: Vec<u16> = info
                .szDevice
                .iter()
                .copied()
                .take_while(|&c| c != 0)
                .collect();
            let name = String::from_utf16_lossy(&raw_name);
            list.push(MonitorInfo {
                index: list.len() as u32,
                hmonitor: hmon.0 as usize as u64,
                name,
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(1) as u32,
                height: (r.bottom - r.top).max(1) as u32,
                primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                hdr_enabled: false,
                sdr_white_nits: 80.0,
            });
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_cb),
            LPARAM(&mut monitors as *mut Vec<MonitorInfo> as isize),
        );
    }

    // DXGI puts the primary output first on Windows; match that ordering cleanly and attach live HDR info.
    let hdr_map = query_hdr_info_by_device();
    monitors.sort_by_key(|m| (!m.primary, m.x, m.y));
    for (i, m) in monitors.iter_mut().enumerate() {
        m.index = i as u32;
        if let Some(&(hdr_on, nits)) = hdr_map.get(&m.name) {
            m.hdr_enabled = hdr_on;
            m.sdr_white_nits = nits;
        }
    }

    let windows_list: Vec<WindowRectInfo> = Vec::new();
    let my_pid = std::process::id();

    unsafe extern "system" fn win_cb(hwnd: HWND, data: LPARAM) -> BOOL {
        let (list, my_pid) = &mut *(data.0 as *mut (Vec<WindowRectInfo>, u32));
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
            hwnd,
            Some(&mut pid),
        );
        if pid == *my_pid {
            return BOOL(1);
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return BOOL(1);
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let got = GetWindowTextW(hwnd, &mut buf);
        if got <= 0 {
            return BOOL(1);
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..got as usize]);
        if matches!(
            title.as_str(),
            "Program Manager"
                | "Windows Input Experience"
                | "Default IME"
                | "MSCTFIME UI"
                | "NVIDIA GeForce Overlay"
        ) {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        if hr.is_err() && GetWindowRect(hwnd, &mut rect).is_err() {
            return BOOL(1);
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w < 64 || h < 64 {
            return BOOL(1);
        }
        list.push(WindowRectInfo {
            hwnd: hwnd.0 as isize,
            title,
            x: rect.left,
            y: rect.top,
            width: w as u32,
            height: h as u32,
        });
        BOOL(1)
    }

    let mut ctx = (windows_list, my_pid);
    unsafe {
        let _ = EnumWindows(
            Some(win_cb),
            LPARAM(&mut ctx as *mut (Vec<WindowRectInfo>, u32) as isize),
        );
    }

    let mut cur = POINT::default();
    let _ = unsafe { GetCursorPos(&mut cur) };

    DesktopLayout {
        virtual_x: vx,
        virtual_y: vy,
        virtual_width: vw,
        virtual_height: vh,
        cursor_x: cur.x,
        cursor_y: cur.y,
        monitors,
        windows: ctx.0,
    }
}

#[cfg(not(windows))]
pub fn query_desktop_layout() -> DesktopLayout {
    DesktopLayout {
        virtual_x: 0,
        virtual_y: 0,
        virtual_width: 1920,
        virtual_height: 1080,
        cursor_x: 960,
        cursor_y: 540,
        monitors: vec![MonitorInfo {
            index: 0,
            hmonitor: 0,
            name: "DISPLAY1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
            hdr_enabled: false,
            sdr_white_nits: 80.0,
        }],
        windows: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ultrawide_selection_with_even_dimensions() {
        let mons = vec![MonitorInfo {
            index: 0,
            hmonitor: 1,
            name: "DISPLAY1".into(),
            x: 0,
            y: 0,
            width: 5120,
            height: 1440,
            primary: true,
            hdr_enabled: true,
            sdr_white_nits: 200.0,
        }];
        let t = resolve_capture_target(
            &Rect { x: 101, y: 203, width: 1281, height: 721 },
            &mons,
        )
        .unwrap();
        assert_eq!(t.output_idx, 0);
        assert_eq!(t.hmonitor, 1);
        assert_eq!(t.monitor_width, 5120);
        assert_eq!(t.monitor_height, 1440);
        assert_eq!(t.local_x, 101);
        assert_eq!(t.local_y, 203);
        assert_eq!(t.width, 1280);
        assert_eq!(t.height, 720);
        assert!(!t.spans_multiple_monitors);
        assert!(t.hdr_enabled);
        assert_eq!(t.sdr_white_nits, 200.0);
    }

    #[test]
    fn detects_multi_monitor_span() {
        let mons = vec![
            MonitorInfo { index: 0, hmonitor: 1, name: "D1".into(), x: 0, y: 0, width: 1920, height: 1080, primary: true, hdr_enabled: true, sdr_white_nits: 200.0 },
            MonitorInfo { index: 1, hmonitor: 2, name: "D2".into(), x: 1920, y: 0, width: 1920, height: 1080, primary: false, hdr_enabled: false, sdr_white_nits: 80.0 },
        ];
        let t = resolve_capture_target(
            &Rect { x: 1800, y: 100, width: 400, height: 300 },
            &mons,
        )
        .unwrap();
        assert!(t.spans_multiple_monitors);
        assert_eq!(t.abs_x, 1800);
        assert_eq!(t.width, 400);
    }
}
