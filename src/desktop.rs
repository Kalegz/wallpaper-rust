use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetWindowRect, GetWindowTextW,
    MONITORINFOF_PRIMARY, SMTO_NORMAL, SendMessageTimeoutW,
};
use windows::core::{BOOL, w};

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub handle_raw: isize,
    pub device_name: String,
    pub rect: RECT,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub is_primary: bool,
}

impl MonitorInfo {
    pub fn width(&self) -> u32 {
        (self.rect.right - self.rect.left).max(1) as u32
    }

    pub fn height(&self) -> u32 {
        (self.rect.bottom - self.rect.top).max(1) as u32
    }

    pub fn scale_percent(&self) -> u32 {
        ((self.dpi_x as f32 / 96.0) * 100.0).round() as u32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopLayout {
    ClassicSiblingWorkerW,
    Win11_24H2ChildWorkerW,
    ProgmanFallback,
}

impl DesktopLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            DesktopLayout::ClassicSiblingWorkerW => "Classic Sibling WorkerW",
            DesktopLayout::Win11_24H2ChildWorkerW => "Windows 11 24H2+ Child WorkerW (in Progman)",
            DesktopLayout::ProgmanFallback => "Progman Direct Fallback",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DesktopTarget {
    pub progman: HWND,
    pub def_view: Option<HWND>,
    pub worker_w: HWND,
    pub layout: DesktopLayout,
    pub worker_rect: RECT,
}

pub fn init_dpi_awareness() {
    let res = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    match res {
        Ok(()) => crate::log_info!("DPI awareness aktif: PER_MONITOR_AWARE_V2"),
        Err(e) => crate::log_warn!("SetProcessDpiAwarenessContext gagal (mungkin sudah disetel): {e}"),
    }
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    let ptr = &mut monitors as *mut Vec<MonitorInfo>;
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM(ptr as isize),
        );
    }
    // Primary monitor first
    monitors.sort_by_key(|m| !m.is_primary);
    monitors
}

pub fn primary_monitor() -> Option<MonitorInfo> {
    enumerate_monitors().into_iter().next()
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprc: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<MonitorInfo>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;

    if unsafe { GetMonitorInfoW(hmonitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) }.as_bool() {
        let len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let device_name = OsString::from_wide(&info.szDevice[..len])
            .to_string_lossy()
            .into_owned();

        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let _ = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };

        list.push(MonitorInfo {
            handle_raw: hmonitor.0 as isize,
            device_name,
            rect: info.monitorInfo.rcMonitor,
            dpi_x,
            dpi_y,
            is_primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
        });
    }
    BOOL(1)
}

fn hwnd_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    OsString::from_wide(&buf[..len as usize])
        .to_string_lossy()
        .into_owned()
}

fn hwnd_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    OsString::from_wide(&buf[..len as usize])
        .to_string_lossy()
        .into_owned()
}

fn hwnd_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rc);
    }
    rc
}

fn trigger_workerw_spawn(progman: HWND) {
    let mut result = 0usize;
    unsafe {
        let _ = SendMessageTimeoutW(
            progman,
            0x052C,
            WPARAM(0x0000_000D),
            LPARAM(0x0000_0001),
            SMTO_NORMAL,
            1000,
            Some(&mut result),
        );
    }
}

pub fn discover_desktop_target() -> Result<DesktopTarget, String> {
    let progman = unsafe { FindWindowW(w!("Progman"), None) }
        .map_err(|e| format!("Progman tidak ditemukan: {e}"))?;
    if progman.is_invalid() {
        return Err("HWND Progman tidak valid".to_string());
    }

    trigger_workerw_spawn(progman);

    // 1. Cek Layout 2 (Windows 11 24H2+): SHELLDLL_DefView & WorkerW berada di dalam Progman
    let defview_in_progman =
        unsafe { FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None) }.ok();

    if let Some(defview) = defview_in_progman
        && !defview.is_invalid()
    {
        // Cari child WorkerW milik Progman yang berada di belakang SHELLDLL_DefView
        if let Some(child_worker) = find_child_workerw_after(progman, defview) {
            let worker_rect = hwnd_rect(child_worker);
            return Ok(DesktopTarget {
                progman,
                def_view: Some(defview),
                worker_w: child_worker,
                layout: DesktopLayout::Win11_24H2ChildWorkerW,
                worker_rect,
            });
        }

        // Cek juga apakah tetap ada top-level WorkerW yang dibuat
        if let Some(top_worker) = find_top_level_empty_workerw() {
            let worker_rect = hwnd_rect(top_worker);
            return Ok(DesktopTarget {
                progman,
                def_view: Some(defview),
                worker_w: top_worker,
                layout: DesktopLayout::ClassicSiblingWorkerW,
                worker_rect,
            });
        }
    }

    // 2. Cek Layout 1 (Klasik): Top-level WorkerW yang berisi SHELLDLL_DefView, diikuti sibling WorkerW
    if let Some((defview, worker_w)) = find_classic_sibling_workerw() {
        let worker_rect = hwnd_rect(worker_w);
        return Ok(DesktopTarget {
            progman,
            def_view: Some(defview),
            worker_w,
            layout: DesktopLayout::ClassicSiblingWorkerW,
            worker_rect,
        });
    }

    // Coba kirim (0, 0) sekali lagi bila sistem butuh parameter klasik
    let mut result = 0usize;
    unsafe {
        let _ = SendMessageTimeoutW(
            progman,
            0x052C,
            WPARAM(0),
            LPARAM(0),
            SMTO_NORMAL,
            1000,
            Some(&mut result),
        );
    }

    if let Some((defview, worker_w)) = find_classic_sibling_workerw() {
        let worker_rect = hwnd_rect(worker_w);
        return Ok(DesktopTarget {
            progman,
            def_view: Some(defview),
            worker_w,
            layout: DesktopLayout::ClassicSiblingWorkerW,
            worker_rect,
        });
    }

    // 3. Fallback ke Progman langsung
    let worker_rect = hwnd_rect(progman);
    Ok(DesktopTarget {
        progman,
        def_view: defview_in_progman,
        worker_w: progman,
        layout: DesktopLayout::ProgmanFallback,
        worker_rect,
    })
}

fn direct_children_in_z_order(parent: HWND) -> Vec<HWND> {
    let mut result = Vec::new();
    let mut prev: Option<HWND> = None;
    loop {
        let next = unsafe { FindWindowExW(Some(parent), prev, None, None) }.ok();
        match next {
            Some(hwnd) if !hwnd.is_invalid() => {
                result.push(hwnd);
                prev = Some(hwnd);
            }
            _ => break,
        }
    }
    result
}

fn find_child_workerw_after(progman: HWND, defview: HWND) -> Option<HWND> {
    let children = direct_children_in_z_order(progman);

    let mut seen_defview = false;
    let mut any_workerw = None;
    for child in children {
        if child == defview {
            seen_defview = true;
            continue;
        }
        if hwnd_class_name(child) == "WorkerW" {
            let has_def = unsafe { FindWindowExW(Some(child), None, w!("SHELLDLL_DefView"), None) }
                .ok()
                .is_some_and(|h| !h.is_invalid());
            if !has_def {
                if seen_defview {
                    return Some(child);
                }
                if any_workerw.is_none() {
                    any_workerw = Some(child);
                }
            }
        }
    }
    any_workerw
}

fn find_top_level_empty_workerw() -> Option<HWND> {
    let mut tops: Vec<HWND> = Vec::new();
    let ptr = &mut tops as *mut Vec<HWND>;
    unsafe {
        let _ = EnumWindows(Some(collect_top_windows), LPARAM(ptr as isize));
    }
    for hwnd in tops {
        if hwnd_class_name(hwnd) == "WorkerW" {
            let has_def = unsafe { FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), None) }
                .ok()
                .is_some_and(|h| !h.is_invalid());
            if !has_def {
                return Some(hwnd);
            }
        }
    }
    None
}

fn find_classic_sibling_workerw() -> Option<(HWND, HWND)> {
    let mut tops: Vec<HWND> = Vec::new();
    let ptr = &mut tops as *mut Vec<HWND>;
    unsafe {
        let _ = EnumWindows(Some(collect_top_windows), LPARAM(ptr as isize));
    }

    for hwnd in tops {
        if hwnd_class_name(hwnd) == "WorkerW"
            && let Ok(defview) = unsafe { FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), None) }
            && !defview.is_invalid()
            && let Ok(sibling_worker) =
                unsafe { FindWindowExW(None, Some(hwnd), w!("WorkerW"), None) }
            && !sibling_worker.is_invalid()
        {
            return Some((defview, sibling_worker));
        }
    }
    None
}

unsafe extern "system" fn collect_top_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let vec = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    vec.push(hwnd);
    BOOL(1)
}

/// Konversi koordinat fisik monitor di virtual desktop ke koordinat client relatif terhadap parent `WorkerW`/`Progman`.
pub fn monitor_rect_in_parent(monitor_rect: RECT, parent: HWND) -> (i32, i32, i32, i32) {
    let parent_rc = hwnd_rect(parent);
    let x = monitor_rect.left - parent_rc.left;
    let y = monitor_rect.top - parent_rc.top;
    let w = (monitor_rect.right - monitor_rect.left).max(1);
    let h = (monitor_rect.bottom - monitor_rect.top).max(1);
    (x, y, w, h)
}

pub fn dump_desktop_tree_to_log() {
    crate::log_info!("=== DUMP DESKTOP TREE & MONITOR ===");
    let monitors = enumerate_monitors();
    for (idx, m) in monitors.iter().enumerate() {
        crate::log_info!(
            "Monitor[{}] '{}' (hmon=0x{:X}): primary={}, phys={}x{}, rect=({}, {}, {}, {}), dpi={}x{} ({}%)",
            idx,
            m.device_name,
            m.handle_raw,
            m.is_primary,
            m.width(),
            m.height(),
            m.rect.left,
            m.rect.top,
            m.rect.right,
            m.rect.bottom,
            m.dpi_x,
            m.dpi_y,
            m.scale_percent()
        );
    }

    match discover_desktop_target() {
        Ok(target) => {
            crate::log_info!(
                "Desktop Target: layout='{}', progman=0x{:X}, defview={:?}, worker_w=0x{:X}, worker_rect=({}, {}, {}, {})",
                target.layout.as_str(),
                target.progman.0 as usize,
                target.def_view.map(|h| format!("0x{:X}", h.0 as usize)),
                target.worker_w.0 as usize,
                target.worker_rect.left,
                target.worker_rect.top,
                target.worker_rect.right,
                target.worker_rect.bottom,
            );
        }
        Err(e) => {
            crate::log_error!("Gagal discover_desktop_target: {e}");
        }
    }

    if let Ok(progman) = unsafe { FindWindowW(w!("Progman"), None) }
        && !progman.is_invalid()
    {
        let rc = hwnd_rect(progman);
        crate::log_info!(
            "Progman 0x{:X} title='{}' rect=({}, {}, {}, {})",
            progman.0 as usize,
            hwnd_title(progman),
            rc.left,
            rc.top,
            rc.right,
            rc.bottom
        );
        let children = direct_children_in_z_order(progman);
        for c in children {
            let crc = hwnd_rect(c);
            crate::log_info!(
                "  Progman child 0x{:X} class='{}' rect=({}, {}, {}, {})",
                c.0 as usize,
                hwnd_class_name(c),
                crc.left,
                crc.top,
                crc.right,
                crc.bottom
            );
        }
    }

    let mut tops = Vec::new();
    let ptr = &mut tops as *mut Vec<HWND>;
    unsafe {
        let _ = EnumWindows(Some(collect_top_windows), LPARAM(ptr as isize));
    }
    for t in tops {
        let cls = hwnd_class_name(t);
        if cls == "WorkerW" || cls == "Progman" {
            let trc = hwnd_rect(t);
            let has_def = unsafe { FindWindowExW(Some(t), None, w!("SHELLDLL_DefView"), None) }
                .ok()
                .filter(|h| !h.is_invalid());
            crate::log_info!(
                "Top-level {} 0x{:X} has_SHELLDLL_DefView={:?} rect=({}, {}, {}, {})",
                cls,
                t.0 as usize,
                has_def.map(|h| format!("0x{:X}", h.0 as usize)),
                trc.left,
                trc.top,
                trc.right,
                trc.bottom
            );
        }
    }
    crate::log_info!("=== END DUMP DESKTOP TREE ===");
}
