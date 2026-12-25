use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

use crate::matcher::MatchedTarget;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum CaptureModeHint {
    #[default]
    Wgc,
    DxgiDuplication,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreflightReport {
    pub target_alive: bool,
    pub is_elevated_mismatch: bool,
    pub open_gl_detected: bool,
    pub fso_disabled: bool,
    pub hybrid_gpu_mismatch: bool,
    pub recommended_mode: CaptureModeHint,
    pub warnings: Vec<String>,
}

pub trait PreflightInspector: Send + Sync {
    fn inspect(&self, target: &MatchedTarget) -> PreflightReport;
}

pub struct Win32PreflightInspector;

impl PreflightInspector for Win32PreflightInspector {
    fn inspect(&self, target: &MatchedTarget) -> PreflightReport {
        #[cfg(windows)]
        {
            win32::inspect_impl(target)
        }
        #[cfg(not(windows))]
        {
            let open_gl_detected = target.overrides.open_gl_fallback == Some(true);
            let fso_disabled = false;
            let recommended_mode = compute_recommended_mode(
                open_gl_detected,
                fso_disabled,
                target.overrides.preferred_capture_mode.as_deref(),
            );
            PreflightReport {
                target_alive: true,
                open_gl_detected,
                recommended_mode,
                ..Default::default()
            }
        }
    }
}

pub struct MockPreflightInspector {
    report: Arc<Mutex<PreflightReport>>,
}

impl MockPreflightInspector {
    pub fn new(report: PreflightReport) -> Self {
        Self {
            report: Arc::new(Mutex::new(report)),
        }
    }

    pub fn set_report(&self, report: PreflightReport) {
        if let Ok(mut guard) = self.report.lock() {
            *guard = report;
        }
    }
}

impl PreflightInspector for MockPreflightInspector {
    fn inspect(&self, _target: &MatchedTarget) -> PreflightReport {
        self.report
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

pub(crate) fn compute_recommended_mode(
    open_gl_detected: bool,
    fso_disabled: bool,
    preferred_capture_mode: Option<&str>,
) -> CaptureModeHint {
    let prefers_dxgi = preferred_capture_mode.is_some_and(|m| {
        m.eq_ignore_ascii_case("dxgi") || m.eq_ignore_ascii_case("dxgiDuplication")
    });
    if open_gl_detected || fso_disabled || prefers_dxgi {
        CaptureModeHint::DxgiDuplication
    } else {
        CaptureModeHint::Wgc
    }
}

#[cfg(windows)]
mod win32 {
    use super::{compute_recommended_mode, PreflightReport};
    use crate::matcher::MatchedTarget;
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HMODULE, HWND};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::ProcessStatus::{EnumProcessModules, GetModuleBaseNameW};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedKey(HKEY);

    impl Drop for OwnedKey {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    pub(super) fn inspect_impl(target: &MatchedTarget) -> PreflightReport {
        let mut warnings = Vec::new();

        let window_alive = if target.window.hwnd != 0 {
            unsafe { IsWindow(Some(HWND(target.window.hwnd as *mut c_void))).as_bool() }
        } else {
            true
        };

        let mut is_elevated_mismatch = false;
        let mut process_alive = false;
        let target_handle = unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, target.window.pid)
        };
        match target_handle {
            Ok(handle) => {
                process_alive = true;
                let _guard = OwnedHandle(handle);
                let self_elevated = is_process_elevated(unsafe { GetCurrentProcess() });
                let target_elevated = is_process_elevated(handle);
                if target_elevated == Some(true) && self_elevated == Some(false) {
                    is_elevated_mismatch = true;
                    warnings.push(
                        "Target game is running elevated (Administrator) while Pris is not. Run Pris as Administrator or lower game elevation to capture reliably."
                            .to_string(),
                    );
                }
            }
            Err(err) => {
                if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    process_alive = window_alive;
                    is_elevated_mismatch = true;
                    warnings.push(
                        "Access denied inspecting target process (likely elevated/protected). Run Pris as Administrator to capture this game."
                            .to_string(),
                    );
                }
            }
        }

        let target_alive = if target.window.hwnd != 0 {
            window_alive && (process_alive || is_elevated_mismatch)
        } else {
            process_alive
        };

        let open_gl_detected = target.overrides.open_gl_fallback == Some(true)
            || detect_opengl_module(target.window.pid);
        if open_gl_detected {
            warnings.push(
                "OpenGL rendering detected; recommending DXGI Desktop Duplication fallback."
                    .to_string(),
            );
        }

        let fso_disabled = target
            .window
            .exe_path
            .as_deref()
            .is_some_and(is_fso_disabled_for_exe);
        if fso_disabled {
            warnings.push(
                "Fullscreen Optimizations appear disabled for this executable (DISABLEDXMAXIMIZEDWINDOWEDMODE); recommending DXGI Desktop Duplication."
                    .to_string(),
            );
        }

        let hybrid_gpu_mismatch = has_multiple_hardware_adapters();
        if hybrid_gpu_mismatch {
            warnings.push(
                "Multiple hardware GPU adapters detected (hybrid graphics). Ensure Pris and the game run on the same GPU if capture appears black."
                    .to_string(),
            );
        }

        let recommended_mode = compute_recommended_mode(
            open_gl_detected,
            fso_disabled,
            target.overrides.preferred_capture_mode.as_deref(),
        );

        if !warnings.is_empty() {
            tracing::debug!(
                game_id = %target.game_id,
                pid = target.window.pid,
                ?warnings,
                "Preflight inspection produced warnings"
            );
        }

        PreflightReport {
            target_alive,
            is_elevated_mismatch,
            open_gl_detected,
            fso_disabled,
            hybrid_gpu_mismatch,
            recommended_mode,
            warnings,
        }
    }

    fn is_process_elevated(process: HANDLE) -> Option<bool> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
        let _guard = OwnedHandle(token);

        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned_len = 0u32;
        unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned_len,
            )
            .ok()?;
        }
        Some(elevation.TokenIsElevated != 0)
    }

    fn detect_opengl_module(pid: u32) -> bool {
        let Ok(handle) =
            (unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) })
        else {
            return false;
        };
        let _guard = OwnedHandle(handle);

        let mut modules = vec![HMODULE::default(); 512];
        let mut needed = 0u32;
        let bytes = (modules.len() * size_of::<HMODULE>()) as u32;
        if unsafe { EnumProcessModules(handle, modules.as_mut_ptr(), bytes, &mut needed) }.is_err()
        {
            return false;
        }
        let count = ((needed as usize) / size_of::<HMODULE>()).min(modules.len());
        let mut name_buf = [0u16; 260];
        for module in &modules[..count] {
            let len = unsafe { GetModuleBaseNameW(handle, Some(*module), &mut name_buf) };
            if len == 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&name_buf[..len as usize]);
            if name.eq_ignore_ascii_case("opengl32.dll") {
                return true;
            }
        }
        false
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn is_fso_disabled_for_exe(exe_path: &str) -> bool {
        let subkey = to_wide_null(
            r"Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Layers",
        );
        let mut hkey = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_READ,
                &mut hkey,
            )
        }
        .is_err()
        {
            return false;
        }
        let _guard = OwnedKey(hkey);

        let value_name = to_wide_null(exe_path);
        let mut value_type = REG_SZ;
        let mut data = vec![0u8; 1024];
        let mut data_len = data.len() as u32;
        if unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                None,
                Some(&mut value_type),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        }
        .is_err()
        {
            return false;
        }
        if value_type != REG_SZ || data_len < 2 {
            return false;
        }
        let u16_len = (data_len as usize) / 2;
        let wide: Vec<u16> = data[..u16_len * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .take_while(|&c| c != 0)
            .collect();
        let text = String::from_utf16_lossy(&wide);
        text.to_ascii_uppercase()
            .contains("DISABLEDXMAXIMIZEDWINDOWEDMODE")
    }

    fn has_multiple_hardware_adapters() -> bool {
        let Ok(factory): windows::core::Result<IDXGIFactory1> =
            (unsafe { CreateDXGIFactory1() })
        else {
            return false;
        };

        let mut seen_luids: Vec<(i32, u32)> = Vec::new();
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let is_software = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                if is_software {
                    continue;
                }
                let luid = (desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
                if !seen_luids.contains(&luid) {
                    seen_luids.push(luid);
                }
                if seen_luids.len() >= 2 {
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::WindowCandidate;
    use crate::GameCaptureOverrides;

    #[test]
    fn recommended_mode_rules() {
        assert_eq!(
            compute_recommended_mode(false, false, None),
            CaptureModeHint::Wgc
        );
        assert_eq!(
            compute_recommended_mode(false, false, Some("wgc")),
            CaptureModeHint::Wgc
        );
        assert_eq!(
            compute_recommended_mode(true, false, Some("wgc")),
            CaptureModeHint::DxgiDuplication
        );
        assert_eq!(
            compute_recommended_mode(false, true, Some("wgc")),
            CaptureModeHint::DxgiDuplication
        );
        assert_eq!(
            compute_recommended_mode(false, false, Some("dxgi")),
            CaptureModeHint::DxgiDuplication
        );
        assert_eq!(
            compute_recommended_mode(false, false, Some("dxgiDuplication")),
            CaptureModeHint::DxgiDuplication
        );
    }

    #[test]
    fn mock_preflight_inspector_returns_and_updates_report() {
        let target = MatchedTarget {
            game_id: "cs2".to_string(),
            game_name: "Counter-Strike 2".to_string(),
            window: WindowCandidate::default(),
            score: 1000,
            overrides: GameCaptureOverrides::default(),
        };

        let initial = PreflightReport {
            target_alive: true,
            is_elevated_mismatch: true,
            warnings: vec!["Run as Admin".to_string()],
            ..Default::default()
        };
        let inspector = MockPreflightInspector::new(initial.clone());
        assert_eq!(inspector.inspect(&target), initial);

        let updated = PreflightReport {
            target_alive: true,
            open_gl_detected: true,
            recommended_mode: CaptureModeHint::DxgiDuplication,
            ..Default::default()
        };
        inspector.set_report(updated.clone());
        assert_eq!(inspector.inspect(&target), updated);
    }
}
