use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MB

static LOGGER: OnceLock<Mutex<LoggerState>> = OnceLock::new();

struct LoggerState {
    path: PathBuf,
    file: Option<File>,
}

pub fn app_local_data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.is_empty()
    {
        return PathBuf::from(local).join("wallpaper-rust");
    }
    std::env::temp_dir().join("wallpaper-rust")
}

pub fn log_path() -> PathBuf {
    app_local_data_dir().join("app.log")
}

pub fn init() {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    rotate_if_needed(&path);
    let file = OpenOptions::new().create(true).append(true).open(&path).ok();
    let _ = LOGGER.set(Mutex::new(LoggerState { path, file }));
}

fn rotate_if_needed(path: &PathBuf) {
    if let Ok(meta) = fs::metadata(path)
        && meta.len() > MAX_LOG_BYTES
    {
        let backup = path.with_extension("log.old");
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(path, &backup);
    }
}

fn format_timestamp() -> String {
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

pub fn write_log(level: &str, msg: &str) {
    let line = format!("[{}] [{}] {}\r\n", format_timestamp(), level, msg);

    if let Some(lock) = LOGGER.get() {
        if let Ok(mut guard) = lock.lock() {
            if let Ok(meta) = fs::metadata(&guard.path)
                && meta.len() > MAX_LOG_BYTES
            {
                guard.file = None;
                rotate_if_needed(&guard.path);
                guard.file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&guard.path)
                    .ok();
            }
            if guard.file.is_none() {
                guard.file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&guard.path)
                    .ok();
            }
            if let Some(f) = guard.file.as_mut() {
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
            }
        }
    } else {
        // Fallback if called before init()
        let path = log_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::write_log("INFO", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::logging::write_log("WARN", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::logging::write_log("ERROR", &format!($($arg)*))
    };
}
