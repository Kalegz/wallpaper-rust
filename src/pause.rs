use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_CLOAKED, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_UNCLOAKED,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MOVESIZEEND, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowRect, IsIconic, IsWindowVisible, OBJID_WINDOW, PostMessageW, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_APP, WS_CHILD, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

pub const WM_WINEVENT: u32 = WM_APP + 20;

/// Debounce saat transisi Playing -> AutoPaused (agar Alt+Tab cepat tidak memicu stutter).
pub const PAUSE_DEBOUNCE_MS: u64 = 300;
/// Jendela waktu transisi minimize di mana HWND yang sedang di-minimize diabaikan.
pub const MINIMIZE_IGNORE_MS: u64 = 600;
/// Timer fallback lambat sebagai jaring pengaman SHQueryUserNotificationState.
pub const FALLBACK_INTERVAL_MS: u32 = 3000;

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
    pending_cover_at_ms: Option<u64>,
    pending_cover_trigger: &'static str,
    minimizing: Option<(isize, u64)>,
    last_trigger: &'static str,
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
            pending_cover_at_ms: None,
            pending_cover_trigger: "startup",
            minimizing: None,
            last_trigger: "startup",
        }
    }

    #[allow(dead_code)]
    pub fn set_user_paused(&mut self, paused: bool) {
        self.user_paused = paused;
        self.last_trigger = "user_toggle";
    }

    pub fn toggle_user_paused(&mut self) -> bool {
        self.user_paused = !self.user_paused;
        self.last_trigger = "user_toggle";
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

    /// Update langsung tanpa debounce (dipertahankan untuk kompatibilitas/test lama).
    #[allow(dead_code)]
    pub fn update_desktop_covered(&mut self, covered: bool) {
        self.desktop_covered = covered;
        self.pending_cover_at_ms = None;
        if !covered {
            self.minimizing = None;
        }
    }

    pub fn handle_wts_session_change(&mut self, event: u32) {
        if event == WTS_SESSION_LOCK {
            self.session_locked = true;
            self.last_trigger = "wts_session_lock";
        } else if event == WTS_SESSION_UNLOCK {
            self.session_locked = false;
            self.last_trigger = "wts_session_unlock";
        }
    }

    pub fn begin_minimizing(&mut self, hwnd: HWND, now_ms: u64) {
        self.minimizing = Some((hwnd.0 as isize, now_ms.saturating_add(MINIMIZE_IGNORE_MS)));
    }

    pub fn end_minimizing(&mut self, hwnd: HWND) {
        if let Some((raw, _)) = self.minimizing
            && raw == hwnd.0 as isize
        {
            self.minimizing = None;
        }
    }

    /// HWND yang sedang di-minimize dan masih dalam jendela transisi (None bila kedaluwarsa).
    pub fn minimizing_hwnd(&mut self, now_ms: u64) -> Option<isize> {
        if let Some((raw, expiry)) = self.minimizing {
            if now_ms >= expiry {
                self.minimizing = None;
                None
            } else {
                Some(raw)
            }
        } else {
            None
        }
    }

    /// Terapkan hysteresis asimetris:
    /// - Resume (`covered == false`): langsung commit (0 ms).
    /// - Pause (`covered == true`): tunda `PAUSE_DEBOUNCE_MS`; commit saat deadline lewat.
    ///
    /// Mengembalikan `true` bila `desktop_covered` berubah.
    pub fn observe_coverage(&mut self, now_ms: u64, covered: bool, trigger: &'static str) -> bool {
        if covered {
            if self.desktop_covered {
                self.pending_cover_at_ms = None;
                return false;
            }
            match self.pending_cover_at_ms {
                None => {
                    self.pending_cover_at_ms = Some(now_ms.saturating_add(PAUSE_DEBOUNCE_MS));
                    self.pending_cover_trigger = trigger;
                    false
                }
                Some(deadline) if now_ms >= deadline => {
                    self.desktop_covered = true;
                    self.pending_cover_at_ms = None;
                    self.last_trigger = self.pending_cover_trigger;
                    true
                }
                Some(_) => false,
            }
        } else {
            self.pending_cover_at_ms = None;
            if self.desktop_covered {
                self.desktop_covered = false;
                self.last_trigger = trigger;
                true
            } else {
                false
            }
        }
    }

    /// Commit pause yang tertunda saat timer debounce berbunyi.
    pub fn tick_pending_pause(&mut self, now_ms: u64) -> bool {
        if let Some(deadline) = self.pending_cover_at_ms
            && now_ms >= deadline
        {
            self.desktop_covered = true;
            self.pending_cover_at_ms = None;
            self.last_trigger = self.pending_cover_trigger;
            return true;
        }
        false
    }

    pub fn pending_pause_remaining_ms(&self, now_ms: u64) -> Option<u64> {
        self.pending_cover_at_ms
            .map(|deadline| deadline.saturating_sub(now_ms))
    }

    #[allow(dead_code)]
    pub fn has_pending_pause(&self) -> bool {
        self.pending_cover_at_ms.is_some()
    }

    pub fn last_trigger(&self) -> &'static str {
        self.last_trigger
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

    #[allow(dead_code)]
    pub fn is_paused(&self) -> bool {
        self.state() != PlaybackState::Playing
    }
}

static WINEVENT_UI_HWND: AtomicIsize = AtomicIsize::new(0);

/// Hook WinEvent out-of-context; callback hanya memfilter event dan mengirim
/// pesan ringan ke UI thread (tanpa pekerjaan berat di dalam callback).
pub struct WinEventHooks {
    hooks: Vec<HWINEVENTHOOK>,
}

impl WinEventHooks {
    pub fn install(ui_hwnd: HWND) -> Self {
        WINEVENT_UI_HWND.store(ui_hwnd.0 as isize, Ordering::SeqCst);
        let events = [
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_MOVESIZEEND,
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
            EVENT_OBJECT_LOCATIONCHANGE,
        ];
        let total = events.len();
        let mut hooks = Vec::new();
        for event in events {
            let hook = unsafe {
                SetWinEventHook(
                    event,
                    event,
                    None,
                    Some(winevent_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.0.is_null() {
                crate::log_warn!("SetWinEventHook gagal untuk event 0x{event:04X}");
            } else {
                hooks.push(hook);
            }
        }
        let count = hooks.len();
        if count == 0 {
            crate::log_warn!("SetWinEventHook tidak terpasang; auto-pause memakai timer fallback.");
        } else {
            crate::log_info!(
                "SetWinEventHook terpasang: {count}/{total} hook (out-of-context, skip own process)"
            );
        }
        Self { hooks }
    }

    pub fn uninstall(&mut self) {
        if self.hooks.is_empty() {
            return;
        }
        let count = self.hooks.len();
        for hook in self.hooks.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        WINEVENT_UI_HWND.store(0, Ordering::SeqCst);
        crate::log_info!("SetWinEventHook dilepas ({count} hook).");
    }
}

impl Drop for WinEventHooks {
    fn drop(&mut self) {
        self.uninstall();
    }
}

unsafe extern "system" fn winevent_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.is_invalid() {
        return;
    }
    match event {
        EVENT_OBJECT_CLOAKED | EVENT_OBJECT_UNCLOAKED => {
            if id_object != OBJID_WINDOW.0 || id_child != 0 {
                return;
            }
            let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
            if (style & WS_CHILD.0) != 0 {
                return;
            }
        }
        EVENT_OBJECT_LOCATIONCHANGE => {
            // Dibatasi ketat: hanya foreground window top-level agar tidak membebani UI thread.
            if id_object != OBJID_WINDOW.0 || id_child != 0 {
                return;
            }
            if unsafe { GetForegroundWindow() } != hwnd {
                return;
            }
            let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
            if (style & WS_CHILD.0) != 0 {
                return;
            }
        }
        EVENT_SYSTEM_FOREGROUND
        | EVENT_SYSTEM_MOVESIZEEND
        | EVENT_SYSTEM_MINIMIZESTART
        | EVENT_SYSTEM_MINIMIZEEND => {}
        _ => return,
    }

    let ui_raw = WINEVENT_UI_HWND.load(Ordering::Relaxed);
    if ui_raw == 0 {
        return;
    }
    let ui_hwnd = HWND(ui_raw as *mut core::ffi::c_void);
    unsafe {
        let _ = PostMessageW(
            Some(ui_hwnd),
            WM_WINEVENT,
            WPARAM(event as usize),
            LPARAM(hwnd.0 as isize),
        );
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

/// Cek apakah foreground window saat ini adalah HWND yang sedang di-minimize.
pub fn foreground_matches_ignore(foreground_raw: isize, ignore_raw: Option<isize>) -> bool {
    ignore_raw.is_some_and(|ignored| ignored == foreground_raw)
}

pub fn is_desktop_covered_or_fullscreen(target_monitor_rect: RECT) -> bool {
    is_desktop_covered_or_fullscreen_ignoring(target_monitor_rect, None)
}

/// Evaluasi coverage; bila `ignore_hwnd` diisi (transisi minimize), HWND tersebut
/// dianggap tidak menutupi desktop dan state fullscreen SHQuery diabaikan sementara.
pub fn is_desktop_covered_or_fullscreen_ignoring(
    target_monitor_rect: RECT,
    ignore_hwnd: Option<HWND>,
) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    let ignore_raw = ignore_hwnd.map(|h| h.0 as isize);
    let ignoring_foreground = !fg.is_invalid() && foreground_matches_ignore(fg.0 as isize, ignore_raw);

    if !ignoring_foreground
        && let Ok(state) = unsafe { SHQueryUserNotificationState() }
        && (state == QUNS_NOT_PRESENT
            || state == QUNS_BUSY
            || state == QUNS_RUNNING_D3D_FULL_SCREEN
            || state == QUNS_PRESENTATION_MODE)
    {
        return true;
    }

    if fg.is_invalid() || ignoring_foreground {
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
    fn hysteresis_pause_is_debounced_and_resume_is_immediate() {
        let mut ctrl = PauseController::new(true);
        let t0 = 10_000;

        // Covered: belum pause, hanya pending
        assert!(!ctrl.observe_coverage(t0, true, "win_event_foreground"));
        assert_eq!(ctrl.state(), PlaybackState::Playing);
        assert_eq!(ctrl.pending_pause_remaining_ms(t0), Some(PAUSE_DEBOUNCE_MS));
        assert!(!ctrl.tick_pending_pause(t0 + PAUSE_DEBOUNCE_MS - 1));
        assert_eq!(ctrl.state(), PlaybackState::Playing);

        // Lewat debounce -> pause commit dengan trigger asli
        assert!(ctrl.tick_pending_pause(t0 + PAUSE_DEBOUNCE_MS));
        assert_eq!(ctrl.state(), PlaybackState::AutoPaused);
        assert_eq!(ctrl.reason(), PauseReason::FullscreenOrCovered);
        assert_eq!(ctrl.last_trigger(), "win_event_foreground");
        assert!(!ctrl.has_pending_pause());

        // Resume: 0 ms delay, langsung commit
        let t1 = t0 + 5000;
        assert!(ctrl.observe_coverage(t1, false, "win_event_minimize_start"));
        assert_eq!(ctrl.state(), PlaybackState::Playing);
        assert_eq!(ctrl.last_trigger(), "win_event_minimize_start");
    }

    #[test]
    fn fast_alt_tab_never_triggers_pause() {
        let mut ctrl = PauseController::new(true);
        assert!(!ctrl.observe_coverage(1000, true, "win_event_foreground"));
        assert!(ctrl.has_pending_pause());

        // Kembali ke desktop sebelum debounce habis -> pending dibatalkan, tidak pernah pause
        assert!(!ctrl.observe_coverage(1150, false, "win_event_foreground"));
        assert!(!ctrl.has_pending_pause());
        assert_eq!(ctrl.state(), PlaybackState::Playing);
        assert!(!ctrl.tick_pending_pause(2000));
        assert_eq!(ctrl.state(), PlaybackState::Playing);
    }

    #[test]
    fn minimize_start_ignores_minimizing_hwnd_during_transition() {
        let mut ctrl = PauseController::new(true);
        ctrl.observe_coverage(0, true, "win_event_foreground");
        assert!(ctrl.tick_pending_pause(PAUSE_DEBOUNCE_MS));
        assert_eq!(ctrl.state(), PlaybackState::AutoPaused);

        let hwnd = HWND(0x1234 as *mut core::ffi::c_void);
        let raw = hwnd.0 as isize;
        let t = 5000;
        ctrl.begin_minimizing(hwnd, t);

        // HWND yang sedang minimize diabaikan selama jendela transisi
        assert_eq!(ctrl.minimizing_hwnd(t), Some(raw));
        assert!(foreground_matches_ignore(raw, Some(raw)));
        assert!(!foreground_matches_ignore(0xBEEF, Some(raw)));
        // Event MINIMIZESTART memakai ignore -> desktop dianggap akan terlihat -> resume instan
        assert!(ctrl.observe_coverage(t, false, "win_event_minimize_start"));
        assert_eq!(ctrl.state(), PlaybackState::Playing);
        assert_eq!(ctrl.last_trigger(), "win_event_minimize_start");

        // Masih diabaikan sebelum kedaluwarsa, lalu otomatis dilepas
        assert_eq!(
            ctrl.minimizing_hwnd(t + MINIMIZE_IGNORE_MS - 1),
            Some(raw)
        );
        assert_eq!(ctrl.minimizing_hwnd(t + MINIMIZE_IGNORE_MS), None);
        assert!(!foreground_matches_ignore(raw, None));
    }

    #[test]
    fn minimize_end_clears_ignore_immediately() {
        let mut ctrl = PauseController::new(true);
        let hwnd = HWND(0x4321 as *mut core::ffi::c_void);
        ctrl.begin_minimizing(hwnd, 100);
        assert!(ctrl.minimizing_hwnd(150).is_some());
        ctrl.end_minimizing(hwnd);
        assert_eq!(ctrl.minimizing_hwnd(150), None);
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
