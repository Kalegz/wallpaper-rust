use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, RECT};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, FindWindowExW, FindWindowW, GetClassNameW, GetWindowRect, IsWindowVisible,
};
use windows::core::{BOOL, PCSTR, w};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskbarMode {
    #[default]
    Default,
    Clear,
    Blur,
    Acrylic,
}

impl TaskbarMode {
    pub fn label_id(self) -> &'static str {
        match self {
            TaskbarMode::Default => "Default (Bawaan Windows)",
            TaskbarMode::Clear => "Clear",
            TaskbarMode::Blur => "Blur",
            TaskbarMode::Acrylic => "Acrylic",
        }
    }

    fn log_key(self) -> u8 {
        match self {
            TaskbarMode::Default => 0,
            TaskbarMode::Clear => 1,
            TaskbarMode::Blur => 2,
            TaskbarMode::Acrylic => 3,
        }
    }
}

const WCA_ACCENT_POLICY: u32 = 19;

const ACCENT_DISABLED: u32 = 0;
const ACCENT_ENABLE_TRANSPARENTGRADIENT: u32 = 2;
const ACCENT_ENABLE_BLURBEHIND: u32 = 3;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;

const ACCENT_FLAG_NONE: u32 = 0;
const ACCENT_FLAG_DRAW_ALL_BORDERS: u32 = 2;

/// Color DWM memakai format AABBGGRR.
/// Alpha 0 sering diabaikan DWM sebagai "tanpa warna"; pakai alpha 1/255 agar
/// tetap nyaris sepenuhnya transparan tanpa kehilangan nilainya.
const CLEAR_GRADIENT_COLOR: u32 = 0x0100_0000;
/// Tint gelap semi-transparan untuk Acrylic: A=0x45, B=G=R=0x12.
const ACRYLIC_GRADIENT_COLOR: u32 = 0x4512_1212;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut core::ffi::c_void,
    cb_data: usize,
}

type SetWindowCompositionAttributeFn =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL;

static WARNED_NO_API: AtomicBool = AtomicBool::new(false);
static WARNED_NO_TASKBAR: AtomicBool = AtomicBool::new(false);
static WARNED_APPLY_FAILED: AtomicBool = AtomicBool::new(false);
static LAST_LOGGED_MODE: AtomicU8 = AtomicU8::new(u8::MAX);

fn accent_policy(mode: TaskbarMode) -> AccentPolicy {
    match mode {
        TaskbarMode::Default => AccentPolicy {
            accent_state: ACCENT_DISABLED,
            accent_flags: ACCENT_FLAG_NONE,
            gradient_color: 0,
            animation_id: 0,
        },
        TaskbarMode::Clear => AccentPolicy {
            accent_state: ACCENT_ENABLE_TRANSPARENTGRADIENT,
            accent_flags: ACCENT_FLAG_NONE,
            gradient_color: CLEAR_GRADIENT_COLOR,
            animation_id: 0,
        },
        TaskbarMode::Blur => AccentPolicy {
            accent_state: ACCENT_ENABLE_BLURBEHIND,
            accent_flags: ACCENT_FLAG_DRAW_ALL_BORDERS,
            gradient_color: 0,
            animation_id: 0,
        },
        TaskbarMode::Acrylic => AccentPolicy {
            accent_state: ACCENT_ENABLE_ACRYLICBLURBEHIND,
            accent_flags: ACCENT_FLAG_DRAW_ALL_BORDERS,
            gradient_color: ACRYLIC_GRADIENT_COLOR,
            animation_id: 0,
        },
    }
}

fn load_set_wca() -> Option<SetWindowCompositionAttributeFn> {
    const PROC_NAME: &[u8] = b"SetWindowCompositionAttribute\0";
    unsafe {
        let module = GetModuleHandleW(w!("user32.dll")).ok()?;
        let proc = GetProcAddress(module, PCSTR(PROC_NAME.as_ptr()));
        let raw: unsafe extern "system" fn() -> isize = proc?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            SetWindowCompositionAttributeFn,
        >(raw))
    }
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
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

fn taskbar_windows() -> Vec<HWND> {
    let mut list = Vec::new();
    if let Ok(primary) = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
        && !primary.is_invalid()
    {
        list.push(primary);
    }

    let mut prev: Option<HWND> = None;
    loop {
        match unsafe { FindWindowExW(None, prev, w!("Shell_SecondaryTrayWnd"), None) } {
            Ok(hwnd) if !hwnd.is_invalid() => {
                list.push(hwnd);
                prev = Some(hwnd);
            }
            _ => break,
        }
    }
    list
}

fn apply_policy(
    set_wca: SetWindowCompositionAttributeFn,
    hwnd: HWND,
    policy: &AccentPolicy,
) -> bool {
    let mut policy_copy = *policy;
    let mut data = WindowCompositionAttribData {
        attrib: WCA_ACCENT_POLICY,
        pv_data: (&mut policy_copy as *mut AccentPolicy).cast(),
        cb_data: std::mem::size_of::<AccentPolicy>(),
    };
    unsafe { set_wca(hwnd, &mut data) }.as_bool()
}

fn read_enable_transparency() -> Result<Option<u32>, String> {
    const PERSONALIZE_SUBKEY: windows::core::PCWSTR =
        w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    const VALUE_NAME: windows::core::PCWSTR = w!("EnableTransparency");
    unsafe {
        let mut hkey = HKEY::default();
        let err = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PERSONALIZE_SUBKEY,
            None,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if err != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW gagal: {:?}", err));
        }
        struct HKeyGuard(HKEY);
        impl Drop for HKeyGuard {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    unsafe {
                        let _ = RegCloseKey(self.0);
                    }
                }
            }
        }
        let _guard = HKeyGuard(hkey);

        let mut value = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let qerr = RegQueryValueExW(
            hkey,
            VALUE_NAME,
            None,
            None,
            Some(&mut value as *mut u32 as *mut u8),
            Some(&mut size),
        );
        if qerr != ERROR_SUCCESS {
            return Err(format!("RegQueryValueExW gagal: {:?}", qerr));
        }
        if size < std::mem::size_of::<u32>() as u32 {
            return Err(format!("Ukuran nilai tidak valid: {size} byte"));
        }
        Ok(Some(value))
    }
}

fn format_enable_transparency() -> String {
    match read_enable_transparency() {
        Ok(Some(1)) => "1 (aktif)".to_string(),
        Ok(Some(0)) => "0 (nonaktif)".to_string(),
        Ok(Some(v)) => format!("{v}"),
        Ok(None) => "tidak ada".to_string(),
        Err(e) => format!("gagal dibaca ({e})"),
    }
}

fn log_transparency_diagnostic(mode: TaskbarMode) {
    let status = format_enable_transparency();
    crate::log_info!("Taskbar: mode={:?} | EnableTransparency={}", mode, status);
    if matches!(mode, TaskbarMode::Blur | TaskbarMode::Acrylic)
        && read_enable_transparency().ok().flatten() != Some(1)
    {
        crate::log_warn!(
            "Taskbar: EnableTransparency bukan 1; efek Blur/Acrylic mungkin tidak terlihat transparan. \
             Aktifkan Settings > Personalization > Colors > Transparency effects."
        );
    }
}

/// Terapkan gaya taskbar ke `Shell_TrayWnd` dan semua `Shell_SecondaryTrayWnd`.
/// Aman dipanggil berulang; tidak melakukan injeksi DLL maupun hooking ke explorer.exe.
pub fn apply_mode(mode: TaskbarMode) {
    let hwnds = taskbar_windows();
    if hwnds.is_empty() {
        if !WARNED_NO_TASKBAR.swap(true, Ordering::Relaxed) {
            crate::log_warn!(
                "Taskbar: Shell_TrayWnd / Shell_SecondaryTrayWnd tidak ditemukan; gaya taskbar dilewati."
            );
        }
        return;
    }

    let Some(set_wca) = load_set_wca() else {
        if !WARNED_NO_API.swap(true, Ordering::Relaxed) {
            crate::log_warn!(
                "Taskbar: SetWindowCompositionAttribute tidak tersedia di user32.dll; gaya taskbar dilewati."
            );
        }
        return;
    };

    let policy = accent_policy(mode);
    let mut applied = 0usize;
    for hwnd in &hwnds {
        if apply_policy(set_wca, *hwnd, &policy) {
            applied += 1;
        }
    }
    if applied < hwnds.len() && !WARNED_APPLY_FAILED.swap(true, Ordering::Relaxed) {
        crate::log_warn!(
            "Taskbar: SetWindowCompositionAttribute gagal pada sebagian taskbar ({} dari {} berhasil).",
            applied,
            hwnds.len()
        );
    }

    if LAST_LOGGED_MODE.swap(mode.log_key(), Ordering::Relaxed) != mode.log_key() {
        log_transparency_diagnostic(mode);
        crate::log_info!(
            "Taskbar: gaya {:?} diterapkan ke {} dari {} taskbar.",
            mode,
            applied,
            hwnds.len()
        );
    }
}

/// Kembalikan taskbar ke tampilan bawaan Windows (`ACCENT_DISABLED`).
pub fn restore_default() {
    apply_mode(TaskbarMode::Default);
    LAST_LOGGED_MODE.store(TaskbarMode::Default.log_key(), Ordering::Relaxed);
}

struct ChildInfo {
    hwnd: HWND,
    class_name: String,
    rect: RECT,
    visible: bool,
}

unsafe extern "system" fn collect_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<ChildInfo>) };
    list.push(ChildInfo {
        hwnd,
        class_name: window_class_name(hwnd),
        rect: hwnd_rect(hwnd),
        visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
    });
    BOOL(1)
}

pub fn dump_taskbar_to_log() {
    crate::log_info!("=== DUMP TASKBAR ===");
    crate::log_info!("EnableTransparency: {}", format_enable_transparency());

    unsafe {
        match GetModuleHandleW(w!("user32.dll")) {
            Ok(module) => {
                const PROC_NAME: &[u8] = b"SetWindowCompositionAttribute\0";
                let proc = GetProcAddress(module, PCSTR(PROC_NAME.as_ptr()));
                match proc {
                    Some(f) => crate::log_info!(
                        "GetProcAddress(\"SetWindowCompositionAttribute\"): tersedia @ 0x{:X}",
                        f as usize
                    ),
                    None => crate::log_warn!(
                        "GetProcAddress(\"SetWindowCompositionAttribute\"): tidak ditemukan (None)"
                    ),
                }
            }
            Err(e) => crate::log_error!("GetModuleHandleW(\"user32.dll\") gagal: {e}"),
        }
    }

    let tray_windows = taskbar_windows();
    crate::log_info!("Jumlah taskbar ditemukan: {}", tray_windows.len());
    for tb in tray_windows {
        let rc = hwnd_rect(tb);
        crate::log_info!(
            "Taskbar 0x{:X} class='{}' visible={} rect=({}, {}, {}, {})",
            tb.0 as usize,
            window_class_name(tb),
            unsafe { IsWindowVisible(tb) }.as_bool(),
            rc.left,
            rc.top,
            rc.right,
            rc.bottom
        );
        let mut children: Vec<ChildInfo> = Vec::new();
        let ptr = &mut children as *mut Vec<ChildInfo>;
        unsafe {
            let _ = EnumChildWindows(Some(tb), Some(collect_child), LPARAM(ptr as isize));
        }
        for child in children {
            crate::log_info!(
                "  Child 0x{:X} class='{}' visible={} rect=({}, {}, {}, {})",
                child.hwnd.0 as usize,
                child.class_name,
                child.visible,
                child.rect.left,
                child.rect.top,
                child.rect.right,
                child.rect.bottom
            );
        }
    }
    crate::log_info!("=== END DUMP TASKBAR ===");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accent_policies_match_mode_contract() {
        let def = accent_policy(TaskbarMode::Default);
        assert_eq!(def.accent_state, ACCENT_DISABLED);
        assert_eq!(def.gradient_color, 0);

        let clear = accent_policy(TaskbarMode::Clear);
        assert_eq!(clear.accent_state, ACCENT_ENABLE_TRANSPARENTGRADIENT);
        // Alpha tidak boleh 0 agar DWM tidak mengabaikannya, tapi tetap nyaris transparan.
        let clear_alpha = (clear.gradient_color >> 24) & 0xFF;
        assert!((1..=2).contains(&clear_alpha));

        let blur = accent_policy(TaskbarMode::Blur);
        assert_eq!(blur.accent_state, ACCENT_ENABLE_BLURBEHIND);

        let acrylic = accent_policy(TaskbarMode::Acrylic);
        assert_eq!(acrylic.accent_state, ACCENT_ENABLE_ACRYLICBLURBEHIND);
        assert_eq!(acrylic.gradient_color, 0x4512_1212);
        assert_eq!((acrylic.gradient_color >> 24) & 0xFF, 0x45);
    }

    #[test]
    fn ffi_struct_layout_matches_win32() {
        assert_eq!(std::mem::size_of::<AccentPolicy>(), 16);
        assert_eq!(std::mem::align_of::<AccentPolicy>(), 4);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<WindowCompositionAttribData>(), 24);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(std::mem::size_of::<WindowCompositionAttribData>(), 12);
        assert_eq!(WCA_ACCENT_POLICY, 19);
    }
}
