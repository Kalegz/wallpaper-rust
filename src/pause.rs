use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowRect, IsIconic, IsWindowVisible,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    None,
    User,
    FullscreenOrCovered,
    SessionLocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Playing,
    Paused,
    AutoPaused,
}

impl PlaybackState {
    pub fn label_id(self) -> &'static str {
        match self {
            PlaybackState::Playing => "Playing",
            PlaybackState::Paused => "Paused",
            PlaybackState::AutoPaused => "Auto-Paused",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PauseController {
    user_paused: bool,
    auto_pause_enabled: bool,
    session_locked: bool,
    desktop_covered: bool,
}

impl Default for PauseController {
    fn default() -> Self {
        Self::new(true)
    }
}

impl PauseController {
    pub fn new(auto_pause_enabled: bool) -> Self {
        Self {
            user_paused: false,
            auto_pause_enabled,
            session_locked: false,
            desktop_covered: false,
        }
    }

    #[allow(dead_code)]
    pub fn set_user_paused(&mut self, paused: bool) {
        self.user_paused = paused;
    }

    pub fn toggle_user_paused(&mut self) -> bool {
        self.user_paused = !self.user_paused;
        self.user_paused
    }

    pub fn is_user_paused(&self) -> bool {
        self.user_paused
    }

    #[allow(dead_code)]
    pub fn set_auto_pause_enabled(&mut self, enabled: bool) {
        self.auto_pause_enabled = enabled;
    }

    #[allow(dead_code)]
    pub fn set_session_locked(&mut self, locked: bool) {
        self.session_locked = locked;
    }

    pub fn update_desktop_covered(&mut self, covered: bool) {
        self.desktop_covered = covered;
    }

    pub fn handle_wts_session_change(&mut self, event: u32) {
        if event == WTS_SESSION_LOCK {
            self.session_locked = true;
        } else if event == WTS_SESSION_UNLOCK {
            self.session_locked = false;
        }
    }

    pub fn state(&self) -> PlaybackState {
        if self.user_paused {
            return PlaybackState::Paused;
        }
        if self.session_locked || (self.auto_pause_enabled && self.desktop_covered) {
            return PlaybackState::AutoPaused;
        }
        PlaybackState::Playing
    }

    pub fn reason(&self) -> PauseReason {
        if self.user_paused {
            PauseReason::User
        } else if self.session_locked {
            PauseReason::SessionLocked
        } else if self.auto_pause_enabled && self.desktop_covered {
            PauseReason::FullscreenOrCovered
        } else {
            PauseReason::None
        }
    }

    pub fn is_paused(&self) -> bool {
        self.state() != PlaybackState::Playing
    }
}

pub fn register_session_notifications(hwnd: HWND) {
    unsafe {
        if let Err(e) = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
            crate::log_warn!("WTSRegisterSessionNotification gagal: {e}");
        }
    }
}

pub fn unregister_session_notifications(hwnd: HWND) {
    unsafe {
        let _ = WTSUnRegisterSessionNotification(hwnd);
    }
}

pub fn is_desktop_covered_or_fullscreen(target_monitor_rect: RECT) -> bool {
    if let Ok(state) = unsafe { SHQueryUserNotificationState() }
        && (state == QUNS_NOT_PRESENT
            || state == QUNS_BUSY
            || state == QUNS_RUNNING_D3D_FULL_SCREEN
            || state == QUNS_PRESENTATION_MODE)
    {
        return true;
    }

    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return false;
    }
    if !unsafe { IsWindowVisible(fg) }.as_bool() || unsafe { IsIconic(fg) }.as_bool() {
        return false;
    }

    let class_name = window_class_name(fg);
    if is_ignored_shell_class(&class_name) {
        return false;
    }

    let fg_rect = window_extended_or_regular_rect(fg);
    rect_covers_monitor(fg_rect, target_monitor_rect)
}

fn is_ignored_shell_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "XamlExplorerHostIslandWindow"
            | "#32768"
            | "TaskListThumbnailWnd"
            | "Shell_InputSwitchTopLevelWindow"
    )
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

fn window_extended_or_regular_rect(hwnd: HWND) -> RECT {
    let mut rc = RECT::default();
    let dwm_res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rc as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm_res.is_ok() {
        return rc;
    }
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rc);
    }
    rc
}

pub fn rect_covers_monitor(fg_rect: RECT, monitor_rect: RECT) -> bool {
    let mon_w = (monitor_rect.right - monitor_rect.left).max(0) as i64;
    let mon_h = (monitor_rect.bottom - monitor_rect.top).max(0) as i64;
    let mon_area = mon_w * mon_h;
    if mon_area <= 0 {
        return false;
    }

    let ix_left = fg_rect.left.max(monitor_rect.left);
    let ix_top = fg_rect.top.max(monitor_rect.top);
    let ix_right = fg_rect.right.min(monitor_rect.right);
    let ix_bottom = fg_rect.bottom.min(monitor_rect.bottom);

    let ix_w = (ix_right - ix_left).max(0) as i64;
    let ix_h = (ix_bottom - ix_top).max(0) as i64;
    let ix_area = ix_w * ix_h;

    // >= 90% cakupan (mencakup aplikasi fullscreen 100% maupun maximized di atas taskbar)
    ix_area * 100 >= mon_area * 90
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_controller_transitions() {
        let mut ctrl = PauseController::new(true);
        assert_eq!(ctrl.state(), PlaybackState::Playing);
        assert!(!ctrl.is_paused());

        // Fullscreen menutupi desktop -> AutoPaused
        ctrl.update_desktop_covered(true);
        assert_eq!(ctrl.state(), PlaybackState::AutoPaused);
        assert_eq!(ctrl.reason(), PauseReason::FullscreenOrCovered);
        assert!(ctrl.is_paused());

        // Desktop terlihat lagi -> langsung resume
        ctrl.update_desktop_covered(false);
        assert_eq!(ctrl.state(), PlaybackState::Playing);
        assert!(!ctrl.is_paused());

        // Lock screen -> AutoPaused
        ctrl.handle_wts_session_change(WTS_SESSION_LOCK);
        assert_eq!(ctrl.state(), PlaybackState::AutoPaused);
        assert_eq!(ctrl.reason(), PauseReason::SessionLocked);

        // Unlock -> Playing
        ctrl.handle_wts_session_change(WTS_SESSION_UNLOCK);
        assert_eq!(ctrl.state(), PlaybackState::Playing);

        // User pause menang atas semua
        ctrl.set_user_paused(true);
        ctrl.update_desktop_covered(true);
        assert_eq!(ctrl.state(), PlaybackState::Paused);
        assert_eq!(ctrl.reason(), PauseReason::User);

        // Saat desktop kosong lagi tapi user masih pause -> tetap Paused
        ctrl.update_desktop_covered(false);
        assert_eq!(ctrl.state(), PlaybackState::Paused);

        // User resume -> Playing
        ctrl.set_user_paused(false);
        assert_eq!(ctrl.state(), PlaybackState::Playing);
    }

    #[test]
    fn rect_coverage_detection() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        // Fullscreen
        assert!(rect_covers_monitor(mon, mon));
        // Maximized above taskbar (48px taskbar)
        let maximized = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        assert!(rect_covers_monitor(maximized, mon));
        // Small window
        let small = RECT {
            left: 100,
            top: 100,
            right: 900,
            bottom: 700,
        };
        assert!(!rect_covers_monitor(small, mon));
    }

    #[test]
    fn shell_classes_are_ignored() {
        assert!(is_ignored_shell_class("Progman"));
        assert!(is_ignored_shell_class("WorkerW"));
        assert!(is_ignored_shell_class("Shell_TrayWnd"));
        assert!(is_ignored_shell_class("Shell_SecondaryTrayWnd"));
        // Menu klik kanan taskbar (#32768) dan flyout XAML taskbar bukan penutup fullscreen.
        assert!(is_ignored_shell_class("#32768"));
        assert!(is_ignored_shell_class("XamlExplorerHostIslandWindow"));
        assert!(!is_ignored_shell_class("Chrome_WidgetWin_1"));
    }
}
