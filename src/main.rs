#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod config;
mod desktop;
mod logging;
mod pause;
mod renderer;
mod taskbar;
mod tray;

use crate::config::{AppConfig, FpsMode, ScaleMode, ScalingFilter};
use crate::desktop::DesktopLayout;
use crate::pause::{PauseController, PlaybackState, WM_WINEVENT};
use crate::renderer::Renderer;
use crate::renderer::video_backend::{log_video_probe_report, probe_video_metadata};
use crate::taskbar::TaskbarMode;
use crate::tray::{TrayCommand, TrayIcon, WM_TRAY_CALLBACK, pick_wallpaper_file, shell_open_path};
use std::cell::RefCell;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::{Arc, RwLock, mpsc};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, RECT,
    WPARAM,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateMutexW, CreateWaitableTimerExW,
    INFINITE, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_OBJECT_CLOAKED, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_UNCLOAKED,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MOVESIZEEND, GWLP_USERDATA, GetWindowLongPtrW, HTTRANSPARENT, KillTimer,
    MA_NOACTIVATE, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
    PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassExW, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, SetTimer, ShowWindow,
    TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WM_RBUTTONUP,
    WM_SETTINGCHANGE, WM_THEMECHANGED, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_CHILD,
    WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

const AUTO_PAUSE_TIMER_ID: usize = 1;
const TASKBAR_REFRESH_TIMER_ID: usize = 2;
const TASKBAR_REFRESH_INTERVAL_MS: u32 = 800;
const PAUSE_DEBOUNCE_TIMER_ID: usize = 3;
/// Event dari render thread (error / notifikasi) ke UI thread via PostMessageW.
const WM_RENDER_EVENT: u32 = WM_APP + 21;

#[derive(Debug, Clone)]
enum AppEvent {
    TrayRightClick,
    TaskbarCreated,
    TaskbarReapply,
    DisplayChanged,
    WtsSessionChange(u32),
    WinEvent { event: u32, hwnd: isize },
    FallbackTick,
    PauseDebounceTick,
    RenderEvent,
    PaintWallpaper,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadOrigin {
    TrayReload,
    NewWallpaper,
}

/// Perintah UI thread -> render thread (dikirim lewat channel + auto-reset wake event).
enum RenderCommand {
    SetPlaybackState(PlaybackState),
    UpdateOptions {
        scale_mode: ScaleMode,
        scaling_filter: ScalingFilter,
        fps_mode: FpsMode,
        redraw: bool,
    },
    Resize {
        width: u32,
        height: u32,
    },
    SetMuted(bool),
    RequestRedraw,
    Reload {
        cfg: Box<AppConfig>,
        origin: ReloadOrigin,
        prev_cfg: Option<Box<AppConfig>>,
    },
    Shutdown,
}

enum RenderFailure {
    Playback {
        message: String,
    },
    Reload {
        origin: ReloadOrigin,
        message: String,
        prev_cfg: Option<Box<AppConfig>>,
    },
}

/// Status live render thread -> UI thread (dibaca saat tray menu dibuka).
struct SharedRenderState {
    status_text: String,
    init_error: Option<String>,
    failure: Option<RenderFailure>,
    loaded_new_wallpaper: Option<PathBuf>,
}

struct RenderThread {
    tx: mpsc::Sender<RenderCommand>,
    join: Option<std::thread::JoinHandle<()>>,
    wake: HANDLE,
    shared: Arc<RwLock<SharedRenderState>>,
}

impl RenderThread {
    fn spawn(
        hwnd: HWND,
        ui_hwnd: HWND,
        width: u32,
        height: u32,
        cfg: AppConfig,
        initial_state: PlaybackState,
    ) -> Result<Self, String> {
        let wake = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("CreateEventW wake render gagal: {e}"))?;
        let ready = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(wake);
                }
                return Err(format!("CreateEventW ready render gagal: {e}"));
            }
        };

        let shared = Arc::new(RwLock::new(SharedRenderState {
            status_text: "Starting...".to_string(),
            init_error: None,
            failure: None,
            loaded_new_wallpaper: None,
        }));
        let (tx, rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let hwnd_raw = hwnd.0 as isize;
        let ui_hwnd_raw = ui_hwnd.0 as isize;
        let wake_raw = wake.0 as isize;
        let ready_raw = ready.0 as isize;

        let join = match std::thread::Builder::new()
            .name("wallpaper-render".to_string())
            .spawn(move || {
                render_thread_main(
                    hwnd_raw,
                    ui_hwnd_raw,
                    width,
                    height,
                    cfg,
                    initial_state,
                    rx,
                    thread_shared,
                    wake_raw,
                    ready_raw,
                );
            }) {
            Ok(j) => j,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(wake);
                    let _ = CloseHandle(ready);
                }
                return Err(format!("Gagal membuat render thread: {e}"));
            }
        };

        // Tunggu inisialisasi D3D11 / Media Foundation di render thread selesai.
        unsafe {
            let _ = WaitForSingleObject(ready, INFINITE);
            let _ = CloseHandle(ready);
        }
        let init_error = shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .init_error
            .clone();
        if let Some(err) = init_error {
            let _ = join.join();
            unsafe {
                let _ = CloseHandle(wake);
            }
            return Err(err);
        }

        Ok(Self {
            tx,
            join: Some(join),
            wake,
            shared,
        })
    }

    fn send(&self, cmd: RenderCommand) {
        if self.tx.send(cmd).is_ok() {
            unsafe {
                let _ = SetEvent(self.wake);
            }
        } else {
            log_warn!("Render thread sudah tidak aktif; perintah diabaikan.");
        }
    }

    fn status(&self) -> String {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .status_text
            .clone()
    }

    fn take_events(&self) -> (Option<RenderFailure>, Option<PathBuf>) {
        let mut guard = self.shared.write().unwrap_or_else(|e| e.into_inner());
        (guard.failure.take(), guard.loaded_new_wallpaper.take())
    }

    fn stop(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = self.tx.send(RenderCommand::Shutdown);
            unsafe {
                let _ = SetEvent(self.wake);
            }
            let _ = join.join();
        }
        if !self.wake.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.wake);
            }
            self.wake = HANDLE(std::ptr::null_mut());
        }
    }

    fn shutdown(mut self) {
        self.stop();
    }
}

impl Drop for RenderThread {
    fn drop(&mut self) {
        self.stop();
    }
}

struct WindowBridge {
    events: RefCell<Vec<AppEvent>>,
    taskbar_created_msg: u32,
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct ThreadComGuard(bool);
impl Drop for ThreadComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn main() -> ExitCode {
    desktop::init_dpi_awareness();
    logging::init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        return handle_cli(&args);
    }

    // Single-instance mutex
    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\wallpaper-rust-single-instance")) };
    let _mutex_guard = match mutex {
        Ok(h) => {
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                log_info!("Instance lain wallpaper-rust sudah berjalan; instance baru keluar rapi.");
                unsafe {
                    let _ = CloseHandle(h);
                }
                return ExitCode::SUCCESS;
            }
            HandleGuard(h)
        }
        Err(e) => {
            log_error!("CreateMutexW gagal: {e}");
            return ExitCode::FAILURE;
        }
    };

    unsafe {
        if let Err(e) = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok() {
            log_error!("CoInitializeEx gagal: {e}");
            return ExitCode::FAILURE;
        }
    }
    let _com = ComGuard;

    if let Err(e) = run_app() {
        log_error!("Kesalahan fatal aplikasi: {e}");
        return ExitCode::FAILURE;
    }

    log_info!("Aplikasi wallpaper-rust berhenti bersih.");
    ExitCode::SUCCESS
}

fn handle_cli(args: &[String]) -> ExitCode {
    match args[0].as_str() {
        "--self-check" => {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            }
            let _com = ComGuard;
            let cfg = config::load_config();
            match renderer::run_self_check(&cfg) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    log_error!("Self-check GAGAL: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "--dump-desktop-tree" => {
            desktop::dump_desktop_tree_to_log();
            ExitCode::SUCCESS
        }
        "--dump-taskbar" => {
            taskbar::dump_taskbar_to_log();
            ExitCode::SUCCESS
        }
        "--probe-video" => {
            let Some(path_str) = args.get(1) else {
                log_error!("--probe-video membutuhkan argumen <path>");
                return ExitCode::FAILURE;
            };
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            }
            let _com = ComGuard;
            match probe_video_metadata(std::path::Path::new(path_str)) {
                Ok(meta) => {
                    log_video_probe_report(&meta);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    log_error!("Probe video gagal untuk '{}': {e}", path_str);
                    ExitCode::FAILURE
                }
            }
        }
        other => {
            log_warn!("Argumen CLI tidak dikenal: {other}");
            ExitCode::FAILURE
        }
    }
}

fn run_app() -> Result<(), String> {
    let mut cfg = config::load_config();
    let _ = config::ensure_wallpapers_folder();

    let hmodule = unsafe { GetModuleHandleW(None) }
        .map_err(|e| format!("GetModuleHandleW gagal: {e}"))?;
    let hinstance = HINSTANCE(hmodule.0);

    let mut monitor = desktop::primary_monitor()
        .ok_or_else(|| "Tidak ada monitor fisik yang terdeteksi".to_string())?;
    let mut desktop_target = desktop::discover_desktop_target()?;

    log_info!(
        "Target desktop: {} | Monitor '{}' {}x{} @ {} DPI ({}%)",
        desktop_target.layout.as_str(),
        monitor.device_name,
        monitor.width(),
        monitor.height(),
        monitor.dpi_x,
        monitor.scale_percent()
    );

    let bridge = Rc::new(WindowBridge {
        events: RefCell::new(Vec::new()),
        taskbar_created_msg: 0,
    });

    register_window_classes(hinstance)?;

    let (cx, cy, cw, ch) =
        desktop::monitor_rect_in_parent(monitor.rect, desktop_target.worker_w);

    let wallpaper_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            w!("WallpaperRustSurface"),
            w!("wallpaper-rust-surface"),
            WS_CHILD | WS_VISIBLE | WS_DISABLED,
            cx,
            cy,
            cw,
            ch,
            Some(desktop_target.worker_w),
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW wallpaper gagal: {e}"))?;

    if desktop_target.layout == DesktopLayout::ProgmanFallback
        && let Some(defview) = desktop_target.def_view
    {
        unsafe {
            let _ = SetWindowPos(
                wallpaper_hwnd,
                Some(defview),
                cx,
                cy,
                cw,
                ch,
                SWP_NOACTIVATE,
            );
        }
    }
    unsafe {
        let _ = ShowWindow(wallpaper_hwnd, SW_SHOWNOACTIVATE);
    }

    let tray_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("WallpaperRustController"),
            w!("wallpaper-rust-controller"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW controller gagal: {e}"))?;

    let tray = TrayIcon::new(tray_hwnd);
    let bridge = Rc::new(WindowBridge {
        events: bridge.events.clone(),
        taskbar_created_msg: tray.taskbar_created_msg,
    });
    let bridge_ptr = Rc::as_ptr(&bridge) as isize;
    unsafe {
        SetWindowLongPtrW(wallpaper_hwnd, GWLP_USERDATA, bridge_ptr);
        SetWindowLongPtrW(tray_hwnd, GWLP_USERDATA, bridge_ptr);
    }

    let mut pause_ctrl = PauseController::new(cfg.auto_pause);
    let initial_covered = pause::is_desktop_covered_or_fullscreen(monitor.rect);
    pause_ctrl.update_desktop_covered(initial_covered);
    log_info!(
        "Status playback awal: {:?} (reason={:?}, trigger={}, fallback_timer={}ms, pause_debounce={}ms)",
        pause_ctrl.state(),
        pause_ctrl.reason(),
        pause_ctrl.last_trigger(),
        pause::FALLBACK_INTERVAL_MS,
        pause::PAUSE_DEBOUNCE_MS
    );

    // Renderer D3D11 + decode video berjalan di dedicated render thread agar tidak
    // terblokir TrackPopupMenu / GetOpenFileNameW di UI thread.
    let render_thread = RenderThread::spawn(
        wallpaper_hwnd,
        tray_hwnd,
        monitor.width(),
        monitor.height(),
        cfg.clone(),
        pause_ctrl.state(),
    )?;

    let mut win_event_hooks = pause::WinEventHooks::install(tray_hwnd);
    pause::register_session_notifications(tray_hwnd);
    unsafe {
        let _ = SetTimer(
            Some(tray_hwnd),
            AUTO_PAUSE_TIMER_ID,
            pause::FALLBACK_INTERVAL_MS,
            None,
        );
    }

    // Inisialisasi gaya taskbar (hanya menerapkan ulang secara berkala bila mode bukan Default).
    taskbar::apply_mode(cfg.taskbar_mode);
    let mut taskbar_timer_active = false;

    let mut running = true;
    let mut last_state = pause_ctrl.state();

    while running {
        // 1. Drain Windows messages
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                running = false;
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if !running {
            break;
        }

        // 2. Process queued events cleanly outside WndProc
        let pending_events: Vec<AppEvent> = bridge.events.borrow_mut().drain(..).collect();
        for ev in pending_events {
            match ev {
                AppEvent::TaskbarCreated => {
                    log_info!("Explorer TaskbarCreated terdeteksi, memasang ulang tray icon.");
                    tray.add();
                    if cfg.taskbar_mode != TaskbarMode::Default {
                        taskbar::apply_mode(cfg.taskbar_mode);
                    }
                }
                AppEvent::TaskbarReapply => {
                    if cfg.taskbar_mode != TaskbarMode::Default {
                        taskbar::apply_mode(cfg.taskbar_mode);
                    }
                }
                AppEvent::PaintWallpaper => {
                    render_thread.send(RenderCommand::RequestRedraw);
                }
                AppEvent::WtsSessionChange(event_code) => {
                    pause_ctrl.handle_wts_session_change(event_code);
                }
                AppEvent::WinEvent { event, hwnd } => {
                    let now = now_ms();
                    handle_pause_win_event(&mut pause_ctrl, monitor.rect, event, hwnd, now);
                    schedule_pause_debounce(tray_hwnd, &pause_ctrl);
                }
                AppEvent::FallbackTick => {
                    // Jaring pengaman lambat (3 dtk): WinEvent hook adalah sumber latensi utama.
                    let now = now_ms();
                    let ignore = pause_ctrl.minimizing_hwnd(now).map(raw_to_hwnd);
                    let covered =
                        pause::is_desktop_covered_or_fullscreen_ignoring(monitor.rect, ignore);
                    pause_ctrl.observe_coverage(now, covered, "fallback_timer");
                    schedule_pause_debounce(tray_hwnd, &pause_ctrl);
                }
                AppEvent::PauseDebounceTick => {
                    let now = now_ms();
                    pause_ctrl.tick_pending_pause(now);
                    schedule_pause_debounce(tray_hwnd, &pause_ctrl);
                }
                AppEvent::RenderEvent => {
                    handle_render_event(&render_thread, &tray, &mut cfg);
                }
                AppEvent::DisplayChanged => {
                    if let Some(new_mon) = desktop::primary_monitor() {
                        monitor = new_mon;
                    }
                    if let Ok(new_target) = desktop::discover_desktop_target() {
                        desktop_target = new_target;
                    }
                    let (nx, ny, nw, nh) =
                        desktop::monitor_rect_in_parent(monitor.rect, desktop_target.worker_w);
                    unsafe {
                        let _ = SetWindowPos(
                            wallpaper_hwnd,
                            None,
                            nx,
                            ny,
                            nw,
                            nh,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    render_thread.send(RenderCommand::Resize {
                        width: monitor.width(),
                        height: monitor.height(),
                    });
                    if cfg.taskbar_mode != TaskbarMode::Default {
                        taskbar::apply_mode(cfg.taskbar_mode);
                    }
                }
                AppEvent::TrayRightClick => {
                    let status_header = render_thread.status();
                    let autostart_on = autostart::is_enabled();
                    if let Some(cmd) = tray.show_context_menu(
                        &status_header,
                        pause_ctrl.is_user_paused(),
                        &cfg,
                        autostart_on,
                    ) {
                        handle_tray_command(
                            cmd,
                            tray_hwnd,
                            &tray,
                            &mut cfg,
                            &render_thread,
                            &mut pause_ctrl,
                            &mut running,
                        );
                    }
                }
            }
        }

        // Timer re-apply ringan hanya aktif saat gaya taskbar bukan Default (0 overhead saat Default).
        let want_taskbar_timer = cfg.taskbar_mode != TaskbarMode::Default;
        if want_taskbar_timer != taskbar_timer_active {
            unsafe {
                if want_taskbar_timer {
                    let _ = SetTimer(
                        Some(tray_hwnd),
                        TASKBAR_REFRESH_TIMER_ID,
                        TASKBAR_REFRESH_INTERVAL_MS,
                        None,
                    );
                } else {
                    let _ = KillTimer(Some(tray_hwnd), TASKBAR_REFRESH_TIMER_ID);
                }
            }
            taskbar_timer_active = want_taskbar_timer;
        }

        if !running {
            break;
        }

        // 3. Propagate pause/resume transitions ke render thread (resume instan via wake event).
        let current_state = pause_ctrl.state();
        if current_state != last_state {
            let reason = pause_ctrl.reason();
            let trigger = pause_ctrl.last_trigger();
            if current_state == PlaybackState::Playing {
                log_info!("Playback dilanjutkan (reason={reason:?}, trigger={trigger})");
            } else if last_state == PlaybackState::Playing {
                log_info!("Playback dijeda (reason={reason:?}, trigger={trigger})");
            } else {
                log_info!(
                    "Status playback {:?} -> {:?} (reason={reason:?}, trigger={trigger})",
                    last_state,
                    current_state
                );
            }
            render_thread.send(RenderCommand::SetPlaybackState(current_state));
            last_state = current_state;
        }

        // 4. UI thread tidur sampai ada pesan Windows (tray, WinEvent, timer, render event).
        //    Render/decode loop berjalan mandiri di render thread.
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(None, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }

    // Cleanup rapi sebelum keluar
    unsafe {
        let _ = KillTimer(Some(tray_hwnd), AUTO_PAUSE_TIMER_ID);
        let _ = KillTimer(Some(tray_hwnd), TASKBAR_REFRESH_TIMER_ID);
        let _ = KillTimer(Some(tray_hwnd), PAUSE_DEBOUNCE_TIMER_ID);
    }
    win_event_hooks.uninstall();
    render_thread.shutdown();
    if cfg.taskbar_mode != TaskbarMode::Default {
        taskbar::restore_default();
        log_info!("Gaya taskbar dikembalikan ke Default (ACCENT_DISABLED).");
    }
    pause::unregister_session_notifications(tray_hwnd);
    drop(tray);
    unsafe {
        let _ = DestroyWindow(wallpaper_hwnd);
        let _ = DestroyWindow(tray_hwnd);
    }
    Ok(())
}

fn now_ms() -> u64 {
    unsafe { GetTickCount64() }
}

fn raw_to_hwnd(raw: isize) -> HWND {
    HWND(raw as *mut core::ffi::c_void)
}

fn schedule_pause_debounce(tray_hwnd: HWND, pause_ctrl: &PauseController) {
    let now = now_ms();
    unsafe {
        if let Some(remaining) = pause_ctrl.pending_pause_remaining_ms(now) {
            let _ = SetTimer(
                Some(tray_hwnd),
                PAUSE_DEBOUNCE_TIMER_ID,
                remaining.max(1) as u32,
                None,
            );
        } else {
            let _ = KillTimer(Some(tray_hwnd), PAUSE_DEBOUNCE_TIMER_ID);
        }
    }
}

fn handle_pause_win_event(
    pause_ctrl: &mut PauseController,
    monitor_rect: RECT,
    event: u32,
    hwnd_raw: isize,
    now: u64,
) {
    let trigger = match event {
        EVENT_SYSTEM_MINIMIZESTART => "win_event_minimize_start",
        EVENT_SYSTEM_MINIMIZEEND => "win_event_minimize_end",
        EVENT_SYSTEM_FOREGROUND => "win_event_foreground",
        EVENT_SYSTEM_MOVESIZEEND => "win_event_movesize_end",
        EVENT_OBJECT_CLOAKED => "win_event_cloaked",
        EVENT_OBJECT_UNCLOAKED => "win_event_uncloaked",
        EVENT_OBJECT_LOCATIONCHANGE => "win_event_location_change",
        _ => return,
    };
    let hwnd = raw_to_hwnd(hwnd_raw);
    let ignore = match event {
        EVENT_SYSTEM_MINIMIZESTART => {
            // Abaikan HWND yang sedang di-minimize selama transisi agar resume langsung (0 ms).
            pause_ctrl.begin_minimizing(hwnd, now);
            Some(hwnd)
        }
        EVENT_SYSTEM_MINIMIZEEND => {
            pause_ctrl.end_minimizing(hwnd);
            pause_ctrl.minimizing_hwnd(now).map(raw_to_hwnd)
        }
        _ => pause_ctrl.minimizing_hwnd(now).map(raw_to_hwnd),
    };
    let covered = pause::is_desktop_covered_or_fullscreen_ignoring(monitor_rect, ignore);
    pause_ctrl.observe_coverage(now, covered, trigger);
}

fn handle_render_event(render_thread: &RenderThread, tray: &TrayIcon, cfg: &mut AppConfig) {
    let (failure, loaded_path) = render_thread.take_events();
    if let Some(path) = loaded_path {
        let _ = config::save_config(cfg);
        log_info!("Wallpaper diganti ke: {}", path.display());
    }
    match failure {
        Some(RenderFailure::Playback { message }) => {
            log_error!("Kesalahan playback saat render: {message}");
            tray.show_error_balloon("wallpaper-rust: Playback Error", &message);
            cfg.kind = config::WallpaperKind::DefaultShader;
            cfg.path = None;
            let _ = config::save_config(cfg);
            render_thread.send(RenderCommand::Reload {
                cfg: Box::new(cfg.clone()),
                origin: ReloadOrigin::TrayReload,
                prev_cfg: None,
            });
        }
        Some(RenderFailure::Reload {
            origin,
            message,
            prev_cfg,
        }) => match origin {
            ReloadOrigin::NewWallpaper => {
                let attempted = cfg
                    .path
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                log_error!(
                    "Gagal memuat wallpaper '{attempted}': {message}. Mengembalikan wallpaper sebelumnya."
                );
                tray.show_error_balloon(
                    "Gagal Memuat Wallpaper",
                    "Codec tidak tersedia atau file rusak. Cek app.log untuk detail.",
                );
                if let Some(prev) = prev_cfg {
                    let prev = *prev;
                    cfg.kind = prev.kind;
                    cfg.path = prev.path;
                }
            }
            ReloadOrigin::TrayReload => {
                log_error!("Reload wallpaper gagal: {message}");
                tray.show_error_balloon("Reload Gagal", &message);
            }
        },
        None => {}
    }
}

fn handle_tray_command(
    cmd: TrayCommand,
    tray_hwnd: HWND,
    tray: &TrayIcon,
    cfg: &mut AppConfig,
    render_thread: &RenderThread,
    pause_ctrl: &mut PauseController,
    running: &mut bool,
) {
    match cmd {
        TrayCommand::PauseResume => {
            pause_ctrl.toggle_user_paused();
        }
        TrayCommand::PickWallpaper => {
            let init_dir = config::ensure_wallpapers_folder().ok();
            if let Some(chosen_path) = pick_wallpaper_file(tray_hwnd, init_dir.as_ref()) {
                apply_new_wallpaper_path(chosen_path, cfg, render_thread, tray);
            }
        }
        TrayCommand::ScaleFill => update_scale_mode(ScaleMode::Fill, cfg, render_thread),
        TrayCommand::ScaleFit => update_scale_mode(ScaleMode::Fit, cfg, render_thread),
        TrayCommand::ScaleCenter => update_scale_mode(ScaleMode::Center, cfg, render_thread),
        TrayCommand::ScaleStretch => update_scale_mode(ScaleMode::Stretch, cfg, render_thread),
        TrayCommand::FilterBicubic => {
            update_filter(ScalingFilter::Bicubic, cfg, render_thread)
        }
        TrayCommand::FilterBilinear => {
            update_filter(ScalingFilter::Bilinear, cfg, render_thread)
        }
        TrayCommand::FpsNative => update_fps(FpsMode::Native, cfg, render_thread),
        TrayCommand::Fps30 => update_fps(FpsMode::Fps30, cfg, render_thread),
        TrayCommand::Fps60 => update_fps(FpsMode::Fps60, cfg, render_thread),
        TrayCommand::Fps120 => update_fps(FpsMode::Fps120, cfg, render_thread),
        TrayCommand::TaskbarDefault => update_taskbar_mode(TaskbarMode::Default, cfg),
        TrayCommand::TaskbarClear => update_taskbar_mode(TaskbarMode::Clear, cfg),
        TrayCommand::TaskbarBlur => update_taskbar_mode(TaskbarMode::Blur, cfg),
        TrayCommand::TaskbarAcrylic => update_taskbar_mode(TaskbarMode::Acrylic, cfg),
        TrayCommand::ToggleMute => {
            cfg.muted = !cfg.muted;
            render_thread.send(RenderCommand::SetMuted(cfg.muted));
            let _ = config::save_config(cfg);
        }
        TrayCommand::ToggleAutostart => {
            let next = !autostart::is_enabled();
            if let Err(e) = autostart::set_enabled(next) {
                log_error!("Gagal mengubah Auto-start: {e}");
                tray.show_error_balloon("Auto-start Error", &e);
            }
        }
        TrayCommand::Reload => {
            render_thread.send(RenderCommand::Reload {
                cfg: Box::new(cfg.clone()),
                origin: ReloadOrigin::TrayReload,
                prev_cfg: None,
            });
        }
        TrayCommand::OpenWallpaperFolder => match config::ensure_wallpapers_folder() {
            Ok(dir) => shell_open_path(&dir),
            Err(e) => log_error!("Gagal membuka folder wallpaper: {e}"),
        },
        TrayCommand::OpenLog => {
            let log = logging::log_path();
            shell_open_path(&log);
        }
        TrayCommand::Exit => {
            *running = false;
        }
    }
}

fn apply_new_wallpaper_path(
    chosen_path: PathBuf,
    cfg: &mut AppConfig,
    render_thread: &RenderThread,
    tray: &TrayIcon,
) {
    let prev_cfg = cfg.clone();
    if let Err(e) = cfg.set_from_path(chosen_path) {
        log_error!("{e}");
        tray.show_error_balloon("Format Tidak Didukung", &e);
        return;
    }

    render_thread.send(RenderCommand::Reload {
        cfg: Box::new(cfg.clone()),
        origin: ReloadOrigin::NewWallpaper,
        prev_cfg: Some(Box::new(prev_cfg)),
    });
}

fn update_scale_mode(mode: ScaleMode, cfg: &mut AppConfig, render_thread: &RenderThread) {
    cfg.scale_mode = mode;
    let _ = config::save_config(cfg);
    render_thread.send(RenderCommand::UpdateOptions {
        scale_mode: cfg.scale_mode,
        scaling_filter: cfg.scaling_filter,
        fps_mode: cfg.fps_mode,
        redraw: true,
    });
}

fn update_filter(
    filter: ScalingFilter,
    cfg: &mut AppConfig,
    render_thread: &RenderThread,
) {
    cfg.scaling_filter = filter;
    let _ = config::save_config(cfg);
    render_thread.send(RenderCommand::UpdateOptions {
        scale_mode: cfg.scale_mode,
        scaling_filter: cfg.scaling_filter,
        fps_mode: cfg.fps_mode,
        redraw: true,
    });
}

fn update_fps(fps: FpsMode, cfg: &mut AppConfig, render_thread: &RenderThread) {
    cfg.fps_mode = fps;
    let _ = config::save_config(cfg);
    render_thread.send(RenderCommand::UpdateOptions {
        scale_mode: cfg.scale_mode,
        scaling_filter: cfg.scaling_filter,
        fps_mode: cfg.fps_mode,
        redraw: false,
    });
}

fn update_taskbar_mode(mode: TaskbarMode, cfg: &mut AppConfig) {
    cfg.taskbar_mode = mode;
    let _ = config::save_config(cfg);
    taskbar::apply_mode(mode);
}

fn register_window_classes(hinstance: HINSTANCE) -> Result<(), String> {
    let wc_surface = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(surface_wndproc),
        hInstance: hinstance,
        lpszClassName: w!("WallpaperRustSurface"),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&wc_surface) } == 0 {
        return Err("RegisterClassExW WallpaperRustSurface gagal".to_string());
    }

    let wc_ctrl = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(controller_wndproc),
        hInstance: hinstance,
        lpszClassName: w!("WallpaperRustController"),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&wc_ctrl) } == 0 {
        return Err("RegisterClassExW WallpaperRustController gagal".to_string());
    }

    Ok(())
}

unsafe fn push_event(hwnd: HWND, ev: AppEvent) {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr != 0 {
        let bridge = unsafe { &*(ptr as *const WindowBridge) };
        if let Ok(mut list) = bridge.events.try_borrow_mut() {
            list.push(ev);
        }
    }
}

unsafe extern "system" fn surface_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe {
                push_event(hwnd, AppEvent::PaintWallpaper);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn controller_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr != 0 {
        let bridge = unsafe { &*(ptr as *const WindowBridge) };
        if bridge.taskbar_created_msg != 0 && msg == bridge.taskbar_created_msg {
            unsafe { push_event(hwnd, AppEvent::TaskbarCreated) };
            return LRESULT(0);
        }
    }

    match msg {
        WM_TRAY_CALLBACK => {
            let sub_msg = lparam.0 as u32;
            if sub_msg == WM_RBUTTONUP || sub_msg == WM_CONTEXTMENU {
                unsafe { push_event(hwnd, AppEvent::TrayRightClick) };
            }
            LRESULT(0)
        }
        WM_WINEVENT => {
            let event = wparam.0 as u32;
            let hwnd_raw = lparam.0;
            unsafe {
                push_event(
                    hwnd,
                    AppEvent::WinEvent {
                        event,
                        hwnd: hwnd_raw,
                    },
                );
            }
            LRESULT(0)
        }
        WM_RENDER_EVENT => {
            unsafe { push_event(hwnd, AppEvent::RenderEvent) };
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            unsafe { push_event(hwnd, AppEvent::DisplayChanged) };
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED => {
            unsafe { push_event(hwnd, AppEvent::TaskbarReapply) };
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            unsafe { push_event(hwnd, AppEvent::WtsSessionChange(wparam.0 as u32)) };
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == AUTO_PAUSE_TIMER_ID {
                unsafe { push_event(hwnd, AppEvent::FallbackTick) };
            } else if wparam.0 == TASKBAR_REFRESH_TIMER_ID {
                unsafe { push_event(hwnd, AppEvent::TaskbarReapply) };
            } else if wparam.0 == PAUSE_DEBOUNCE_TIMER_ID {
                unsafe { push_event(hwnd, AppEvent::PauseDebounceTick) };
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn notify_render_event(ui_hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(ui_hwnd), WM_RENDER_EVENT, WPARAM(0), LPARAM(0));
    }
}

fn publish_render_status(
    shared: &Arc<RwLock<SharedRenderState>>,
    renderer: &Renderer,
    state: PlaybackState,
    fps_mode: FpsMode,
) {
    let status = renderer.status_text(state, fps_mode);
    let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
    if guard.status_text != status {
        guard.status_text = status;
    }
}

fn report_init_failure(shared: &Arc<RwLock<SharedRenderState>>, ready: HANDLE, err: String) {
    log_error!("Inisialisasi render thread gagal: {err}");
    let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
    guard.init_error = Some(err);
    drop(guard);
    unsafe {
        let _ = SetEvent(ready);
    }
}

/// Entry point dedicated render thread: memiliki D3D11 device, swap chain, decode video,
/// dan audio. Komunikasi dengan UI thread via channel + auto-reset wake event.
#[allow(clippy::too_many_arguments)]
fn render_thread_main(
    hwnd_raw: isize,
    ui_hwnd_raw: isize,
    width: u32,
    height: u32,
    initial_cfg: AppConfig,
    initial_state: PlaybackState,
    rx: mpsc::Receiver<RenderCommand>,
    shared: Arc<RwLock<SharedRenderState>>,
    wake_raw: isize,
    ready_raw: isize,
) {
    let hwnd = raw_to_hwnd(hwnd_raw);
    let ui_hwnd = raw_to_hwnd(ui_hwnd_raw);
    let wake = HANDLE(wake_raw as *mut core::ffi::c_void);
    let ready = HANDLE(ready_raw as *mut core::ffi::c_void);

    // COM MTA untuk Media Foundation / WASAPI di thread ini.
    let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .is_ok();
    let _com = ThreadComGuard(com_initialized);

    let mut renderer = match Renderer::new(hwnd, width, height, &initial_cfg) {
        Ok(r) => r,
        Err(err) => {
            report_init_failure(&shared, ready, err);
            return;
        }
    };

    let wait_timer = match unsafe {
        CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            report_init_failure(
                &shared,
                ready,
                format!("CreateWaitableTimerExW render gagal: {e}"),
            );
            return;
        }
    };
    let _timer_guard = HandleGuard(wait_timer);

    let mut scale_mode = initial_cfg.scale_mode;
    let mut scaling_filter = initial_cfg.scaling_filter;
    let mut fps_mode = initial_cfg.fps_mode;
    let mut playback_state = initial_state;
    let mut last_was_paused = playback_state != PlaybackState::Playing;
    let mut halted_for_error = false;

    publish_render_status(&shared, &renderer, playback_state, fps_mode);
    unsafe {
        let _ = SetEvent(ready);
    }

    loop {
        // 1. Drain semua perintah dari UI thread.
        let mut shutdown = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                RenderCommand::Shutdown => {
                    shutdown = true;
                    break;
                }
                RenderCommand::SetPlaybackState(state) => {
                    playback_state = state;
                }
                RenderCommand::UpdateOptions {
                    scale_mode: sm,
                    scaling_filter: sf,
                    fps_mode: fm,
                    redraw,
                } => {
                    scale_mode = sm;
                    scaling_filter = sf;
                    fps_mode = fm;
                    if redraw {
                        renderer.request_redraw();
                    }
                }
                RenderCommand::Resize {
                    width: w,
                    height: h,
                } => {
                    renderer.resize(w, h, scale_mode, scaling_filter);
                }
                RenderCommand::SetMuted(muted) => renderer.set_muted(muted),
                RenderCommand::RequestRedraw => renderer.request_redraw(),
                RenderCommand::Reload {
                    cfg,
                    origin,
                    prev_cfg,
                } => match renderer.reload_from_config(&cfg) {
                    Ok(()) => {
                        scale_mode = cfg.scale_mode;
                        scaling_filter = cfg.scaling_filter;
                        fps_mode = cfg.fps_mode;
                        halted_for_error = false;
                        if origin == ReloadOrigin::NewWallpaper {
                            let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
                            guard.loaded_new_wallpaper = cfg.path.clone();
                            drop(guard);
                            notify_render_event(ui_hwnd);
                        }
                    }
                    Err(message) => {
                        let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
                        guard.failure = Some(RenderFailure::Reload {
                            origin,
                            message,
                            prev_cfg,
                        });
                        drop(guard);
                        notify_render_event(ui_hwnd);
                    }
                },
            }
        }
        if shutdown {
            break;
        }

        // 2. Terapkan transisi pause/resume (reset anchor PTS di on_resume, tanpa frame hitam).
        let now_paused = playback_state != PlaybackState::Playing;
        if now_paused != last_was_paused {
            if now_paused {
                renderer.on_pause();
            } else {
                renderer.on_resume();
            }
            last_was_paused = now_paused;
        }

        // 3. Render tick (event-driven saat statis/paused, PTS-paced saat video/shader).
        if !halted_for_error
            && let Err(message) =
                renderer.tick_and_render(now_paused, scale_mode, scaling_filter, fps_mode)
        {
            let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
            guard.failure = Some(RenderFailure::Playback { message });
            drop(guard);
            halted_for_error = true;
            notify_render_event(ui_hwnd);
        }

        publish_render_status(&shared, &renderer, playback_state, fps_mode);

        // 4. Tunggu wake event atau timer resolusi tinggi (tanpa busy-loop).
        let wait_ms = if halted_for_error {
            None
        } else {
            renderer.next_wait_ms(now_paused, fps_mode)
        };
        match wait_ms {
            Some(ms) => {
                let handles = [wake, wait_timer];
                let due_100ns: i64 = -((ms.max(1) as i64) * 10_000);
                unsafe {
                    let _ = SetWaitableTimer(wait_timer, &due_100ns, 0, None, None, false);
                    let _ = WaitForMultipleObjects(&handles, false, INFINITE);
                }
            }
            None => {
                // Paused / static / menunggu reload: tidur penuh sampai wake event.
                unsafe {
                    let _ = WaitForSingleObject(wake, INFINITE);
                }
            }
        }
    }

    drop(renderer);
}
