use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{PCWSTR, w};

const RUN_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const VALUE_NAME: PCWSTR = w!("wallpaper-rust");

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

pub fn is_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        let err = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            None,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if err != ERROR_SUCCESS {
            return false;
        }
        let _guard = HKeyGuard(hkey);
        let mut size = 0u32;
        let qerr = RegQueryValueExW(hkey, VALUE_NAME, None, None, None, Some(&mut size));
        qerr == ERROR_SUCCESS && size > 2
    }
}

pub fn set_enabled(enable: bool) -> Result<(), String> {
    unsafe {
        let mut hkey = HKEY::default();
        let err = RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, None, KEY_SET_VALUE, &mut hkey);
        if err != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW gagal: {:?}", err));
        }
        let _guard = HKeyGuard(hkey);

        if enable {
            let exe = std::env::current_exe()
                .map_err(|e| format!("Gagal mendapatkan path executable: {e}"))?;
            let value_str = format!("\"{}\"", exe.display());
            let wide: Vec<u16> = value_str.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes =
                std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);

            let serr = RegSetValueExW(hkey, VALUE_NAME, None, REG_SZ, Some(bytes));
            if serr != ERROR_SUCCESS {
                return Err(format!("RegSetValueExW gagal: {:?}", serr));
            }
            crate::log_info!("Auto-start diaktifkan: {}", value_str);
        } else {
            let derr = RegDeleteValueW(hkey, VALUE_NAME);
            if derr != ERROR_SUCCESS && derr != ERROR_FILE_NOT_FOUND {
                return Err(format!("RegDeleteValueW gagal: {:?}", derr));
            }
            crate::log_info!("Auto-start dinonaktifkan");
        }
        Ok(())
    }
}
