#[cfg(windows)]
mod imp {
    use windows::core::w;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    const RUN_SUBKEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const VALUE_NAME: windows::core::PCWSTR = w!("Pris");

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            // SAFETY: self.0 was successfully opened via RegOpenKeyExW and is owned by this guard.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    pub fn is_launch_on_startup_enabled() -> Result<bool, String> {
        let mut raw_key = HKEY::default();
        // SAFETY: Reading HKCU Run key with valid null-terminated UTF-16 subkey.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                Some(0),
                KEY_QUERY_VALUE,
                &mut raw_key,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status != ERROR_SUCCESS {
            return Err(format!(
                "Failed to open Windows startup registry key (error {})",
                status.0
            ));
        }
        let _guard = RegKeyGuard(raw_key);

        let mut byte_len: u32 = 0;
        // SAFETY: Querying size of value "Pris" on open key handle.
        let query_status = unsafe {
            RegQueryValueExW(
                raw_key,
                VALUE_NAME,
                None,
                None,
                None,
                Some(&mut byte_len),
            )
        };
        if query_status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if query_status != ERROR_SUCCESS {
            return Err(format!(
                "Failed to query Windows startup registry value (error {})",
                query_status.0
            ));
        }
        // Empty null-terminated REG_SZ has byte_len == 2.
        Ok(byte_len > 2)
    }

    pub fn set_launch_on_startup(enabled: bool) -> Result<(), String> {
        let mut raw_key = HKEY::default();
        // SAFETY: Creating/opening HKCU Run key for writing value "Pris".
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut raw_key,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "Failed to open Windows startup registry key for writing (error {})",
                status.0
            ));
        }
        let _guard = RegKeyGuard(raw_key);

        if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("Failed to resolve current executable path: {e}"))?;
            let command = format!("\"{}\" --minimized", exe.display());
            let mut wide: Vec<u16> = command.encode_utf16().collect();
            wide.push(0);
            let bytes: Vec<u8> = wide.into_iter().flat_map(|c| c.to_le_bytes()).collect();

            // SAFETY: bytes contains a valid null-terminated UTF-16LE REG_SZ string.
            let set_status =
                unsafe { RegSetValueExW(raw_key, VALUE_NAME, Some(0), REG_SZ, Some(&bytes)) };
            if set_status != ERROR_SUCCESS {
                return Err(format!(
                    "Failed to write Windows startup registry value (error {})",
                    set_status.0
                ));
            }
        } else {
            // SAFETY: Deleting value "Pris" on open key handle.
            let del_status = unsafe { RegDeleteValueW(raw_key, VALUE_NAME) };
            if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
                return Err(format!(
                    "Failed to remove Windows startup registry value (error {})",
                    del_status.0
                ));
            }
        }

        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn is_launch_on_startup_enabled() -> Result<bool, String> {
        Ok(false)
    }

    pub fn set_launch_on_startup(_enabled: bool) -> Result<(), String> {
        Ok(())
    }
}

pub fn is_launch_on_startup_enabled() -> Result<bool, String> {
    imp::is_launch_on_startup_enabled()
}

pub fn set_launch_on_startup(enabled: bool) -> Result<(), String> {
    imp::set_launch_on_startup(enabled)
}
