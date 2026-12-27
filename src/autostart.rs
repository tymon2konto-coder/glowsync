//! Per-user Windows startup entry:
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` -> `GlowSync`.
//!
//! The entry runs this executable with `--minimized`, so GlowSync starts
//! hidden in the tray when the user signs in. No administrator rights needed.

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteValueW, RegSetValueExW,
};
use windows::core::{PCWSTR, PWSTR};

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "GlowSync";
/// Argument that makes GlowSync start hidden in the tray.
pub const STARTUP_ARG: &str = "--minimized";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_run_key() -> Result<HKEY> {
    let subkey = wide(RUN_KEY);
    let mut key = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(anyhow!("cannot open the Windows startup key (error {})", err.0));
    }
    Ok(key)
}

/// Add (or refresh) or remove the startup entry for this executable.
pub fn set(enabled: bool) -> Result<()> {
    let key = open_run_key()?;
    let name = wide(VALUE_NAME);
    let err = unsafe {
        if enabled {
            let exe = std::env::current_exe().context("cannot find the GlowSync executable path")?;
            let cmd = format!("\"{}\" {}", exe.display(), STARTUP_ARG);
            let data = wide(&cmd);
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            RegSetValueExW(key, PCWSTR(name.as_ptr()), Some(0), REG_SZ, Some(bytes))
        } else {
            let e = RegDeleteValueW(key, PCWSTR(name.as_ptr()));
            if e == ERROR_FILE_NOT_FOUND { ERROR_SUCCESS } else { e }
        }
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if err != ERROR_SUCCESS {
        return Err(anyhow!("cannot update the Windows startup entry (error {})", err.0));
    }
    Ok(())
}
