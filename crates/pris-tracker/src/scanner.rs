use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowCandidate {
    pub hwnd: isize,
    pub pid: u32,
    pub exe_name: String,
    pub exe_path: Option<String>,
    pub window_class: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub is_foreground: bool,
    pub is_fullscreen_or_borderless: bool,
    pub is_minimized: bool,
    pub is_visible: bool,
    pub uwp_package: Option<String>,
}

pub trait WindowScanner: Send + Sync {
    fn scan_windows(&self) -> Vec<WindowCandidate>;
}

pub struct Win32WindowScanner;

impl WindowScanner for Win32WindowScanner {
    fn scan_windows(&self) -> Vec<WindowCandidate> {
        #[cfg(windows)]
        {
            win32::scan_windows_impl()
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }
}

pub struct MockWindowScanner {
    windows: Arc<Mutex<Vec<WindowCandidate>>>,
}

impl MockWindowScanner {
    pub fn new(windows: Vec<WindowCandidate>) -> Self {
        Self {
            windows: Arc::new(Mutex::new(windows)),
        }
    }

    pub fn set_windows(&self, windows: Vec<WindowCandidate>) {
        if let Ok(mut guard) = self.windows.lock() {
            *guard = windows;
        }
    }
}

impl WindowScanner for MockWindowScanner {
    fn scan_windows(&self) -> Vec<WindowCandidate> {
        self.windows
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

pub(crate) fn extract_uwp_package(exe_path: &str) -> Option<String> {
    let lower = exe_path.to_ascii_lowercase();
    let needle = "\\windowsapps\\";
    let start = lower.find(needle)? + needle.len();
    let rest = &exe_path[start..];
    let package = rest.split(['\\', '/']).next()?.trim();
    if package.is_empty() {
        None
    } else {
        Some(package.to_string())
    }
}

#[cfg(windows)]
mod win32 {
    use super::{extract_uwp_package, WindowCandidate};
    use std::path::Path;
    use windows::core::{BOOL, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    };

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

    struct EnumContext {
        foreground: HWND,
        candidates: Vec<WindowCandidate>,
    }

    pub(super) fn scan_windows_impl() -> Vec<WindowCandidate> {
        let mut ctx = EnumContext {
            foreground: unsafe { GetForegroundWindow() },
            candidates: Vec::new(),
        };

        unsafe {
            let lparam = LPARAM((&mut ctx as *mut EnumContext) as isize);
            let _ = EnumWindows(Some(enum_window_proc), lparam);
        }

        ctx.candidates
    }

    unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut EnumContext) };

        let is_visible = unsafe { IsWindowVisible(hwnd).as_bool() };
        if !is_visible {
            return BOOL(1);
        }

        let is_minimized = unsafe { IsIconic(hwnd).as_bool() };

        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return BOOL(1);
        }
        let width_i32 = rect.right.saturating_sub(rect.left);
        let height_i32 = rect.bottom.saturating_sub(rect.top);
        if width_i32 <= 0 || height_i32 <= 0 {
            return BOOL(1);
        }
        let width = width_i32 as u32;
        let height = height_i32 as u32;

        let mut pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 {
            return BOOL(1);
        }

        let Some((exe_path, exe_name)) = query_process_image(pid) else {
            return BOOL(1);
        };
        let uwp_package = extract_uwp_package(&exe_path);

        let title = read_window_text(hwnd);
        let window_class = read_class_name(hwnd);
        let is_foreground = hwnd == ctx.foreground;
        let is_fullscreen_or_borderless = if is_minimized {
            false
        } else {
            check_fullscreen_or_borderless(hwnd, width, height)
        };

        ctx.candidates.push(WindowCandidate {
            hwnd: hwnd.0 as isize,
            pid,
            exe_name,
            exe_path: Some(exe_path),
            window_class,
            title,
            width,
            height,
            is_foreground,
            is_fullscreen_or_borderless,
            is_minimized,
            is_visible,
            uwp_package,
        });

        BOOL(1)
    }

    fn query_process_image(pid: u32) -> Option<(String, String)> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let _guard = OwnedHandle(handle);

        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
            .ok()?;
        }

        let path_str = String::from_utf16_lossy(&buf[..size as usize]);
        let exe_name = Path::new(&path_str)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())?
            .to_string();

        Some((path_str, exe_name))
    }

    fn read_window_text(hwnd: HWND) -> String {
        let mut buf = vec![0u16; 512];
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if len <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..len as usize])
        }
    }

    fn read_class_name(hwnd: HWND) -> String {
        let mut buf = vec![0u16; 256];
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..len as usize])
        }
    }

    fn check_fullscreen_or_borderless(hwnd: HWND, width: u32, height: u32) -> bool {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_invalid() {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info).as_bool() } {
            return false;
        }
        let mon_w = info.rcMonitor.right.saturating_sub(info.rcMonitor.left);
        let mon_h = info.rcMonitor.bottom.saturating_sub(info.rcMonitor.top);
        if mon_w <= 0 || mon_h <= 0 {
            return false;
        }
        let mon_w = u64::from(mon_w as u32);
        let mon_h = u64::from(mon_h as u32);
        u64::from(width) * 100 >= mon_w * 95 && u64::from(height) * 100 >= mon_h * 95
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_scanner_returns_and_updates_windows() {
        let w1 = WindowCandidate {
            hwnd: 1,
            pid: 42,
            exe_name: "cs2.exe".to_string(),
            title: "Counter-Strike 2".to_string(),
            width: 1920,
            height: 1080,
            is_visible: true,
            ..Default::default()
        };
        let scanner = MockWindowScanner::new(vec![w1.clone()]);
        assert_eq!(scanner.scan_windows(), vec![w1]);

        scanner.set_windows(Vec::new());
        assert!(scanner.scan_windows().is_empty());
    }

    #[test]
    fn extracts_uwp_package_from_windows_apps_path() {
        assert_eq!(
            extract_uwp_package(
                r"C:\Program Files\WindowsApps\Microsoft.MinecraftUWP_1.20.0.0_x64__8wekyb3d8bbwe\Minecraft.Windows.exe"
            ),
            Some("Microsoft.MinecraftUWP_1.20.0.0_x64__8wekyb3d8bbwe".to_string())
        );
        assert_eq!(extract_uwp_package(r"C:\Games\cs2.exe"), None);
    }
}
