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
use crate::pause::PauseController;
use crate::renderer::Renderer;
use crate::renderer::video_backend::{log_video_probe_report, probe_video_metadata};
use crate::taskbar::TaskbarMode;
use crate::tray::{TrayCommand, TrayIcon, WM_TRAY_CALLBACK, pick_wallpaper_file, shell_open_path};
use std::cell::RefCell;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    WPARAM,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateMutexW, CreateWaitableTimerExW, INFINITE,
    SetWaitableTimer, TIMER_ALL_ACCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetWindowLongPtrW, HTTRANSPARENT, KillTimer, MA_NOACTIVATE, MSG,
    MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostQuitMessage,
    QS_ALLINPUT, RegisterClassExW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowLongPtrW, SetWindowPos, SetTimer, ShowWindow, TranslateMessage, WM_CONTEXTMENU,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST,
    WM_PAINT, WM_QUIT, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_THEMECHANGED, WM_TIMER,
    WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_CHILD, WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

const AUTO_PAUSE_TIMER_ID: usize = 1;
const AUTO_PAUSE_INTERVAL_MS: u32 = 1200;
const TASKBAR_REFRESH_TIMER_ID: usize = 2;
const TASKBAR_REFRESH_INTERVAL_MS: u32 = 800;

#[derive(Debug, Clone)]
enum AppEvent {
    TrayRightClick,
    TaskbarCreated,
    TaskbarReapply,
    DisplayChanged,
    WtsSessionChange(u32),
    AutoPauseTick,
    PaintWallpaper,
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

    pause::register_session_notifications(tray_hwnd);
    unsafe {
        let _ = SetTimer(
            Some(tray_hwnd),
            AUTO_PAUSE_TIMER_ID,
            AUTO_PAUSE_INTERVAL_MS,
            None,
        );
    }

    let mut renderer = Renderer::new(wallpaper_hwnd, monitor.width(), monitor.height(), &cfg)?;
    let mut pause_ctrl = PauseController::new(cfg.auto_pause);

    let wait_timer = unsafe {
        CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    }
    .map_err(|e| format!("CreateWaitableTimerExW gagal: {e}"))?;
    let _timer_guard = HandleGuard(wait_timer);

    // Inisialisasi gaya taskbar (hanya menerapkan bila mode bukan Default).
    taskbar::apply_mode(cfg.taskbar_mode);
    let mut taskbar_timer_active = false;

    let mut running = true;
    let mut was_paused = pause_ctrl.is_paused();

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
                    renderer.request_redraw();
                }
                AppEvent::WtsSessionChange(event_code) => {
                    pause_ctrl.handle_wts_session_change(event_code);
                }
                AppEvent::AutoPauseTick => {
                    let covered = pause::is_desktop_covered_or_fullscreen(monitor.rect);
                    pause_ctrl.update_desktop_covered(covered);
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
                    renderer.resize(
                        monitor.width(),
                        monitor.height(),
                        cfg.scale_mode,
                        cfg.scaling_filter,
                    );
                    if cfg.taskbar_mode != TaskbarMode::Default {
                        taskbar::apply_mode(cfg.taskbar_mode);
                    }
                }
                AppEvent::TrayRightClick => {
                    let status_header = renderer.status_text(pause_ctrl.state(), cfg.fps_mode);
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
                            &mut renderer,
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

        // 3. Handle pause/resume transitions
        let now_paused = pause_ctrl.is_paused();
        if now_paused != was_paused {
            if now_paused {
                log_info!("Playback dijeda (reason={:?})", pause_ctrl.reason());
                renderer.on_pause();
            } else {
                log_info!("Playback dilanjutkan (reason={:?})", pause_ctrl.reason());
                renderer.on_resume();
            }
            was_paused = now_paused;
        }

        // 4. Render tick (event-driven saat statis/paused, PTS-paced saat video/shader)
        if let Err(err) =
            renderer.tick_and_render(now_paused, cfg.scale_mode, cfg.scaling_filter, cfg.fps_mode)
        {
            log_error!("Kesalahan playback saat render: {err}");
            tray.show_error_balloon("wallpaper-rust: Playback Error", &err);
            cfg.kind = config::WallpaperKind::DefaultShader;
            cfg.path = None;
            let _ = config::save_config(&cfg);
            let _ = renderer.reload_from_config(&cfg);
        }

        // 5. Sleep cleanly without busy-loop
        match renderer.next_wait_ms(now_paused, cfg.fps_mode) {
            Some(0) => {
                // Frame berikutnya langsung siap; lakukan yield kecil bila message queue kosong
                let handles = [wait_timer];
                let due_100ns: i64 = -10_000; // 1 ms
                unsafe {
                    let _ = SetWaitableTimer(wait_timer, &due_100ns, 0, None, None, false);
                    let _ = MsgWaitForMultipleObjectsEx(
                        Some(&handles),
                        2,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                }
            }
            Some(wait_ms) => {
                let handles = [wait_timer];
                let due_100ns: i64 = -((wait_ms as i64) * 10_000);
                unsafe {
                    let _ = SetWaitableTimer(wait_timer, &due_100ns, 0, None, None, false);
                    let _ = MsgWaitForMultipleObjectsEx(
                        Some(&handles),
                        INFINITE,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                }
            }
            None => {
                // Paused atau static image: tidur penuh sampai pesan Windows masuk (0% CPU)
                unsafe {
                    let _ = MsgWaitForMultipleObjectsEx(
                        None,
                        INFINITE,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                }
            }
        }
    }

    // Cleanup rapi sebelum keluar
    unsafe {
        let _ = KillTimer(Some(tray_hwnd), AUTO_PAUSE_TIMER_ID);
        let _ = KillTimer(Some(tray_hwnd), TASKBAR_REFRESH_TIMER_ID);
    }
    if cfg.taskbar_mode != TaskbarMode::Default {
        taskbar::restore_default();
        log_info!("Gaya taskbar dikembalikan ke Default (ACCENT_DISABLED).");
    }
    pause::unregister_session_notifications(tray_hwnd);
    drop(tray);
    drop(renderer);
    unsafe {
        let _ = DestroyWindow(wallpaper_hwnd);
        let _ = DestroyWindow(tray_hwnd);
    }
    Ok(())
}

fn handle_tray_command(
    cmd: TrayCommand,
    tray_hwnd: HWND,
    tray: &TrayIcon,
    cfg: &mut AppConfig,
    renderer: &mut Renderer,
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
                apply_new_wallpaper_path(chosen_path, cfg, renderer, tray);
            }
        }
        TrayCommand::ScaleFill => update_scale_mode(ScaleMode::Fill, cfg, renderer),
        TrayCommand::ScaleFit => update_scale_mode(ScaleMode::Fit, cfg, renderer),
        TrayCommand::ScaleCenter => update_scale_mode(ScaleMode::Center, cfg, renderer),
        TrayCommand::ScaleStretch => update_scale_mode(ScaleMode::Stretch, cfg, renderer),
        TrayCommand::FilterBicubic => update_filter(ScalingFilter::Bicubic, cfg, renderer),
        TrayCommand::FilterBilinear => update_filter(ScalingFilter::Bilinear, cfg, renderer),
        TrayCommand::FpsNative => update_fps(FpsMode::Native, cfg),
        TrayCommand::Fps30 => update_fps(FpsMode::Fps30, cfg),
        TrayCommand::Fps60 => update_fps(FpsMode::Fps60, cfg),
        TrayCommand::Fps120 => update_fps(FpsMode::Fps120, cfg),
        TrayCommand::TaskbarDefault => update_taskbar_mode(TaskbarMode::Default, cfg),
        TrayCommand::TaskbarClear => update_taskbar_mode(TaskbarMode::Clear, cfg),
        TrayCommand::TaskbarBlur => update_taskbar_mode(TaskbarMode::Blur, cfg),
        TrayCommand::TaskbarAcrylic => update_taskbar_mode(TaskbarMode::Acrylic, cfg),
        TrayCommand::ToggleMute => {
            cfg.muted = !cfg.muted;
            renderer.set_muted(cfg.muted);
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
            if let Err(e) = renderer.reload_from_config(cfg) {
                log_error!("Reload wallpaper gagal: {e}");
                tray.show_error_balloon("Reload Gagal", &e);
            }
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
    renderer: &mut Renderer,
    tray: &TrayIcon,
) {
    let prev_cfg = cfg.clone();
    if let Err(e) = cfg.set_from_path(chosen_path.clone()) {
        log_error!("{e}");
        tray.show_error_balloon("Format Tidak Didukung", &e);
        return;
    }

    match renderer.reload_from_config(cfg) {
        Ok(()) => {
            let _ = config::save_config(cfg);
            log_info!("Wallpaper diganti ke: {}", chosen_path.display());
        }
        Err(e) => {
            log_error!(
                "Gagal memuat wallpaper '{}': {}. Mengembalikan wallpaper sebelumnya.",
                chosen_path.display(),
                e
            );
            *cfg = prev_cfg;
            let _ = renderer.reload_from_config(cfg);
            tray.show_error_balloon(
                "Gagal Memuat Wallpaper",
                "Codec tidak tersedia atau file rusak. Cek app.log untuk detail.",
            );
        }
    }
}

fn update_scale_mode(mode: ScaleMode, cfg: &mut AppConfig, renderer: &mut Renderer) {
    cfg.scale_mode = mode;
    let _ = config::save_config(cfg);
    renderer.request_redraw();
    renderer.render_current_and_present(cfg.scale_mode, cfg.scaling_filter);
}

fn update_filter(filter: ScalingFilter, cfg: &mut AppConfig, renderer: &mut Renderer) {
    cfg.scaling_filter = filter;
    let _ = config::save_config(cfg);
    renderer.request_redraw();
    renderer.render_current_and_present(cfg.scale_mode, cfg.scaling_filter);
}

fn update_fps(fps: FpsMode, cfg: &mut AppConfig) {
    cfg.fps_mode = fps;
    let _ = config::save_config(cfg);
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
                unsafe { push_event(hwnd, AppEvent::AutoPauseTick) };
            } else if wparam.0 == TASKBAR_REFRESH_TIMER_ID {
                unsafe { push_event(hwnd, AppEvent::TaskbarReapply) };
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
