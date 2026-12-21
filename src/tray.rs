use crate::config::{AppConfig, FpsMode, ScaleMode, ScalingFilter};
use crate::taskbar::TaskbarMode;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC,
};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    HICON, HMENU, ICONINFO, MF_CHECKED, MF_DISABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, PostMessageW, RegisterWindowMessageW, SetForegroundWindow, SW_SHOWNORMAL,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TrackPopupMenu, WM_APP, WM_NULL,
};
use windows::core::{PCWSTR, PWSTR, w};

pub const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const TRAY_UID: u32 = 1;

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    PauseResume = 1001,
    PickWallpaper = 1002,
    ScaleFill = 1010,
    ScaleFit = 1011,
    ScaleCenter = 1012,
    ScaleStretch = 1013,
    FilterBicubic = 1020,
    FilterBilinear = 1021,
    FpsNative = 1030,
    Fps30 = 1031,
    Fps60 = 1032,
    Fps120 = 1033,
    TaskbarDefault = 1060,
    TaskbarClear = 1061,
    TaskbarBlur = 1062,
    TaskbarAcrylic = 1063,
    ToggleMute = 1040,
    ToggleAutostart = 1041,
    Reload = 1050,
    OpenWallpaperFolder = 1051,
    OpenLog = 1052,
    Exit = 1099,
}

impl TrayCommand {
    pub fn from_u32(val: u32) -> Option<Self> {
        match val {
            1001 => Some(Self::PauseResume),
            1002 => Some(Self::PickWallpaper),
            1010 => Some(Self::ScaleFill),
            1011 => Some(Self::ScaleFit),
            1012 => Some(Self::ScaleCenter),
            1013 => Some(Self::ScaleStretch),
            1020 => Some(Self::FilterBicubic),
            1021 => Some(Self::FilterBilinear),
            1030 => Some(Self::FpsNative),
            1031 => Some(Self::Fps30),
            1032 => Some(Self::Fps60),
            1033 => Some(Self::Fps120),
            1060 => Some(Self::TaskbarDefault),
            1061 => Some(Self::TaskbarClear),
            1062 => Some(Self::TaskbarBlur),
            1063 => Some(Self::TaskbarAcrylic),
            1040 => Some(Self::ToggleMute),
            1041 => Some(Self::ToggleAutostart),
            1050 => Some(Self::Reload),
            1051 => Some(Self::OpenWallpaperFolder),
            1052 => Some(Self::OpenLog),
            1099 => Some(Self::Exit),
            _ => None,
        }
    }
}

pub struct TrayIcon {
    hwnd: HWND,
    icon: HICON,
    pub taskbar_created_msg: u32,
}

impl TrayIcon {
    pub fn new(hwnd: HWND) -> Self {
        let icon = create_programmatic_tray_icon();
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        let tray = Self {
            hwnd,
            icon,
            taskbar_created_msg,
        };
        tray.add();
        tray
    }

    pub fn add(&self) {
        let mut nid = self.base_nid();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = self.icon;
        copy_wide("wallpaper-rust", &mut nid.szTip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    pub fn show_error_balloon(&self, title: &str, message: &str) {
        let mut nid = self.base_nid();
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_ERROR;
        copy_wide(title, &mut nid.szInfoTitle);
        copy_wide(message, &mut nid.szInfo);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn show_context_menu(
        &self,
        status_header: &str,
        is_user_paused: bool,
        cfg: &AppConfig,
        autostart_enabled: bool,
    ) -> Option<TrayCommand> {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return None;
            };

            append_str(menu, MF_STRING | MF_GRAYED | MF_DISABLED, 0, status_header);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

            let pause_label = if is_user_paused { "Resume" } else { "Pause" };
            append_str(
                menu,
                MF_STRING,
                TrayCommand::PauseResume as usize,
                pause_label,
            );
            append_str(
                menu,
                MF_STRING,
                TrayCommand::PickWallpaper as usize,
                "Pilih Wallpaper...",
            );

            // Submenu Mode Scale
            if let Ok(scale_sub) = CreatePopupMenu() {
                append_checked(
                    scale_sub,
                    cfg.scale_mode == ScaleMode::Fill,
                    TrayCommand::ScaleFill as usize,
                    ScaleMode::Fill.label_id(),
                );
                append_checked(
                    scale_sub,
                    cfg.scale_mode == ScaleMode::Fit,
                    TrayCommand::ScaleFit as usize,
                    ScaleMode::Fit.label_id(),
                );
                append_checked(
                    scale_sub,
                    cfg.scale_mode == ScaleMode::Center,
                    TrayCommand::ScaleCenter as usize,
                    ScaleMode::Center.label_id(),
                );
                append_checked(
                    scale_sub,
                    cfg.scale_mode == ScaleMode::Stretch,
                    TrayCommand::ScaleStretch as usize,
                    ScaleMode::Stretch.label_id(),
                );
                append_str(menu, MF_POPUP, scale_sub.0 as usize, "Mode Scale");
            }

            // Submenu Scaling Filter
            if let Ok(filter_sub) = CreatePopupMenu() {
                append_checked(
                    filter_sub,
                    cfg.scaling_filter == ScalingFilter::Bicubic,
                    TrayCommand::FilterBicubic as usize,
                    ScalingFilter::Bicubic.label_id(),
                );
                append_checked(
                    filter_sub,
                    cfg.scaling_filter == ScalingFilter::Bilinear,
                    TrayCommand::FilterBilinear as usize,
                    ScalingFilter::Bilinear.label_id(),
                );
                append_str(menu, MF_POPUP, filter_sub.0 as usize, "Scaling Filter");
            }

            // Submenu Target FPS
            if let Ok(fps_sub) = CreatePopupMenu() {
                append_checked(
                    fps_sub,
                    cfg.fps_mode == FpsMode::Native,
                    TrayCommand::FpsNative as usize,
                    FpsMode::Native.label_id(),
                );
                append_checked(
                    fps_sub,
                    cfg.fps_mode == FpsMode::Fps30,
                    TrayCommand::Fps30 as usize,
                    FpsMode::Fps30.label_id(),
                );
                append_checked(
                    fps_sub,
                    cfg.fps_mode == FpsMode::Fps60,
                    TrayCommand::Fps60 as usize,
                    FpsMode::Fps60.label_id(),
                );
                append_checked(
                    fps_sub,
                    cfg.fps_mode == FpsMode::Fps120,
                    TrayCommand::Fps120 as usize,
                    FpsMode::Fps120.label_id(),
                );
                append_str(menu, MF_POPUP, fps_sub.0 as usize, "Target FPS");
            }

            // Submenu Taskbar Style (translucency tanpa injeksi DLL)
            if let Ok(taskbar_sub) = CreatePopupMenu() {
                append_checked(
                    taskbar_sub,
                    cfg.taskbar_mode == TaskbarMode::Default,
                    TrayCommand::TaskbarDefault as usize,
                    TaskbarMode::Default.label_id(),
                );
                append_checked(
                    taskbar_sub,
                    cfg.taskbar_mode == TaskbarMode::Clear,
                    TrayCommand::TaskbarClear as usize,
                    TaskbarMode::Clear.label_id(),
                );
                append_checked(
                    taskbar_sub,
                    cfg.taskbar_mode == TaskbarMode::Blur,
                    TrayCommand::TaskbarBlur as usize,
                    TaskbarMode::Blur.label_id(),
                );
                append_checked(
                    taskbar_sub,
                    cfg.taskbar_mode == TaskbarMode::Acrylic,
                    TrayCommand::TaskbarAcrylic as usize,
                    TaskbarMode::Acrylic.label_id(),
                );
                append_str(menu, MF_POPUP, taskbar_sub.0 as usize, "Taskbar Style");
            }

            append_checked(
                menu,
                cfg.muted,
                TrayCommand::ToggleMute as usize,
                "Mute Audio Video",
            );
            append_checked(
                menu,
                autostart_enabled,
                TrayCommand::ToggleAutostart as usize,
                "Auto-start Windows",
            );

            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append_str(
                menu,
                MF_STRING,
                TrayCommand::Reload as usize,
                "Reload Wallpaper / Shader",
            );
            append_str(
                menu,
                MF_STRING,
                TrayCommand::OpenWallpaperFolder as usize,
                "Buka Folder Wallpaper",
            );
            append_str(
                menu,
                MF_STRING,
                TrayCommand::OpenLog as usize,
                "Buka Log",
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append_str(menu, MF_STRING, TrayCommand::Exit as usize, "Exit");

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);

            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                pt.x,
                pt.y,
                Some(0),
                self.hwnd,
                None,
            );
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);

            if cmd.as_bool() {
                TrayCommand::from_u32(cmd.0 as u32)
            } else {
                None
            }
        }
    }

    fn base_nid(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_UID,
            ..Default::default()
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        let nid = self.base_nid();
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            if !self.icon.is_invalid() {
                let _ = DestroyIcon(self.icon);
            }
        }
    }
}

pub fn pick_wallpaper_file(owner: HWND, initial_dir: Option<&PathBuf>) -> Option<PathBuf> {
    let filter_str = concat!(
        "Semua Wallpaper (*.mp4;*.mov;*.m4v;*.wmv;*.mkv;*.webm;*.avi;*.png;*.jpg;*.jpeg;*.bmp;*.webp;*.hlsl)\0",
        "*.mp4;*.mov;*.m4v;*.wmv;*.mkv;*.webm;*.avi;*.png;*.jpg;*.jpeg;*.bmp;*.webp;*.hlsl\0",
        "Video (*.mp4;*.mov;*.m4v;*.wmv;*.mkv;*.webm;*.avi)\0",
        "*.mp4;*.mov;*.m4v;*.wmv;*.mkv;*.webm;*.avi\0",
        "Gambar (*.png;*.jpg;*.jpeg;*.bmp;*.webp)\0",
        "*.png;*.jpg;*.jpeg;*.bmp;*.webp\0",
        "Shader HLSL (*.hlsl)\0",
        "*.hlsl\0\0"
    );
    let filter_wide: Vec<u16> = filter_str.encode_utf16().collect();
    let title_wide: Vec<u16> = "Pilih Wallpaper (Video / Gambar / Shader)"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let init_dir_wide: Option<Vec<u16>> = initial_dir.map(|p| {
        p.as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    });

    let mut file_buf = vec![0u16; 4096];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter_wide.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrInitialDir: init_dir_wide
            .as_ref()
            .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        lpstrTitle: PCWSTR(title_wide.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    if unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        let len = file_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(file_buf.len());
        let os = OsString::from_wide(&file_buf[..len]);
        Some(PathBuf::from(os))
    } else {
        None
    }
}

pub fn shell_open_path(path: &std::path::Path) {
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn append_checked(
    menu: HMENU,
    checked: bool,
    id: usize,
    text: &str,
) {
    let flag = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
    append_str(menu, flag, id, text);
}

fn append_str(
    menu: HMENU,
    flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS,
    id: usize,
    text: &str,
) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr()));
    }
}

fn copy_wide(text: &str, dst: &mut [u16]) {
    dst.fill(0);
    for (i, ch) in text.encode_utf16().take(dst.len().saturating_sub(1)).enumerate() {
        dst[i] = ch;
    }
}

/// Membuat HICON 32x32 ARGB secara programatik agar tidak memerlukan file .ico eksternal.
fn create_programmatic_tray_icon() -> HICON {
    const SIZE: i32 = 32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbm_color) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return HICON::default();
        };

        if !bits.is_null() {
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (SIZE * SIZE) as usize);
            for y in 0..SIZE {
                for x in 0..SIZE {
                    let fx = (x as f32 + 0.5) / SIZE as f32;
                    let fy = (y as f32 + 0.5) / SIZE as f32;
                    // Rounded square mask
                    let dx = (fx - 0.5).abs() - 0.36;
                    let dy = (fy - 0.5).abs() - 0.36;
                    let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0);
                    let in_box = dist <= 0.10;

                    if !in_box {
                        pixels[(y * SIZE + x) as usize] = 0x0000_0000;
                    } else {
                        // Border vs inner gradient + sharp diagonal prism
                        let is_border = dist > 0.065;
                        if is_border {
                            pixels[(y * SIZE + x) as usize] = 0xFF38_BDF8; // luminous cyan border
                        } else {
                            let wave = (fx * 0.7 + (1.0 - fy) * 0.8).clamp(0.0, 1.0);
                            let r = (18.0 + wave * 36.0) as u32;
                            let g = (42.0 + wave * 145.0) as u32;
                            let b = (88.0 + wave * 142.0) as u32;
                            // Crisp inner mountain / diamond highlight
                            let tri = (fx - 0.5).abs() * 1.4 + (fy - 0.58).abs() < 0.28;
                            let (r, g, b) = if tri {
                                (225u32, 245u32, 255u32)
                            } else {
                                (r, g, b)
                            };
                            pixels[(y * SIZE + x) as usize] = (0xFF << 24) | (r << 16) | (g << 8) | b;
                        }
                    }
                }
            }
        }

        let hbm_mask = CreateBitmap(SIZE, SIZE, 1, 1, None);
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&ii).unwrap_or_default();

        let _ = DeleteObject(hbm_color.into());
        let _ = DeleteObject(hbm_mask.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        icon
    }
}
