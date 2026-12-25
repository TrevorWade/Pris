use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

pub const LOW_DISK_WARN_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const LOW_DISK_BLOCK_BYTES: u64 = 512 * 1024 * 1024;

pub trait DiskSpaceProvider: Send + Sync {
    fn available_bytes(&self, path: &Path) -> Option<u64>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Win32DiskSpaceProvider;

impl DiskSpaceProvider for Win32DiskSpaceProvider {
    #[cfg(windows)]
    fn available_bytes(&self, path: &Path) -> Option<u64> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let target = path
            .ancestors()
            .find(|p| p.exists())
            .unwrap_or(path);
        let wide: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_bytes_available: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide.as_ptr()),
                Some(&mut free_bytes_available),
                None,
                None,
            )
            .is_ok()
        };
        if ok {
            Some(free_bytes_available)
        } else {
            None
        }
    }

    #[cfg(not(windows))]
    fn available_bytes(&self, _path: &Path) -> Option<u64> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct MockDiskSpaceProvider {
    bytes: Arc<Mutex<Option<u64>>>,
}

impl MockDiskSpaceProvider {
    pub fn new(bytes: Option<u64>) -> Self {
        Self {
            bytes: Arc::new(Mutex::new(bytes)),
        }
    }

    pub fn set_bytes(&self, bytes: Option<u64>) {
        if let Ok(mut guard) = self.bytes.lock() {
            *guard = bytes;
        }
    }
}

impl DiskSpaceProvider for MockDiskSpaceProvider {
    fn available_bytes(&self, _path: &Path) -> Option<u64> {
        self.bytes.lock().ok().and_then(|g| *g)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsLifecycleEvent {
    SessionLocked,
    SessionUnlocked,
    SystemSuspend,
    SystemResume,
}

pub struct OsLifecycleMonitor {
    #[cfg(windows)]
    thread_id: u32,
    join_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl OsLifecycleMonitor {
    #[cfg(windows)]
    pub fn spawn(tx: UnboundedSender<OsLifecycleEvent>) -> Result<Self, String> {
        use std::cell::RefCell;
        use std::sync::mpsc;
        use tracing::{debug, info, warn};
        use windows::core::w;
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::RemoteDesktop::{
            WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
            NOTIFY_FOR_THIS_SESSION,
        };
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            PeekMessageW, RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, PM_NOREMOVE,
            WINDOW_EX_STYLE, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_OVERLAPPED,
        };

        const WTS_SESSION_LOCK_CODE: usize = 0x7;
        const WTS_SESSION_UNLOCK_CODE: usize = 0x8;
        const PBT_APMSUSPEND_CODE: usize = 0x0004;
        const PBT_APMRESUMESUSPEND_CODE: usize = 0x0007;
        const PBT_APMRESUMEAUTOMATIC_CODE: usize = 0x0012;

        thread_local! {
            static EVENT_TX: RefCell<Option<UnboundedSender<OsLifecycleEvent>>> =
                const { RefCell::new(None) };
        }

        unsafe extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            let ev = match msg {
                WM_WTSSESSION_CHANGE => match wparam.0 {
                    WTS_SESSION_LOCK_CODE => Some(OsLifecycleEvent::SessionLocked),
                    WTS_SESSION_UNLOCK_CODE => Some(OsLifecycleEvent::SessionUnlocked),
                    _ => None,
                },
                WM_POWERBROADCAST => match wparam.0 {
                    PBT_APMSUSPEND_CODE => Some(OsLifecycleEvent::SystemSuspend),
                    PBT_APMRESUMEAUTOMATIC_CODE | PBT_APMRESUMESUSPEND_CODE => {
                        Some(OsLifecycleEvent::SystemResume)
                    }
                    _ => None,
                },
                _ => None,
            };

            if let Some(event) = ev {
                EVENT_TX.with(|cell| {
                    if let Some(sender) = cell.borrow().as_ref() {
                        let _ = sender.send(event);
                    }
                });
            }

            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let handle = std::thread::Builder::new()
            .name("pris-os-guards".to_string())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let tid = GetCurrentThreadId();

                let class_name = w!("PrisOsLifecycleGuardWindow");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                // RegisterClassW returns 0 if already registered (e.g. second daemon in tests).
                let _ = RegisterClassW(&wc);

                let hwnd = match CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class_name,
                    w!("PrisOsLifecycleGuard"),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                ) {
                    Ok(h) => h,
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {err}")));
                        return;
                    }
                };

                EVENT_TX.with(|cell| {
                    *cell.borrow_mut() = Some(tx);
                });

                let wts_registered = match WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
                    Ok(()) => true,
                    Err(err) => {
                        warn!("WTSRegisterSessionNotification failed: {err}");
                        false
                    }
                };

                info!(wts_registered, "OS lifecycle monitor started");
                let _ = ready_tx.send(Ok(tid));

                loop {
                    let ret = GetMessageW(&mut msg, None, 0, 0);
                    if ret.0 == -1 {
                        warn!(
                            "OS lifecycle GetMessageW failed: {}",
                            std::io::Error::last_os_error()
                        );
                        break;
                    }
                    if ret.0 == 0 {
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if wts_registered {
                    if let Err(err) = WTSUnRegisterSessionNotification(hwnd) {
                        warn!("WTSUnRegisterSessionNotification failed: {err}");
                    }
                }
                if let Err(err) = DestroyWindow(hwnd) {
                    warn!("DestroyWindow failed for OS lifecycle monitor: {err}");
                }
                EVENT_TX.with(|cell| {
                    *cell.borrow_mut() = None;
                });
                debug!("OS lifecycle monitor stopped");
            })
            .map_err(|e| format!("failed to spawn OS lifecycle monitor thread: {e}"))?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| "OS lifecycle monitor thread exited before signaling ready".to_string())??;

        Ok(Self {
            thread_id,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    #[cfg(not(windows))]
    pub fn spawn(_tx: UnboundedSender<OsLifecycleEvent>) -> Result<Self, String> {
        Ok(Self {
            join_handle: Mutex::new(None),
        })
    }

    pub fn shutdown(&self) {
        let handle = match self.join_handle.lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => return,
        };
        if let Some(handle) = handle {
            #[cfg(windows)]
            unsafe {
                use windows::Win32::Foundation::{LPARAM, WPARAM};
                use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = handle.join();
        }
    }
}

impl Drop for OsLifecycleMonitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}
