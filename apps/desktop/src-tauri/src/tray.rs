use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static QUITTING: AtomicBool = AtomicBool::new(false);
static MINIMIZE_TO_TRAY: AtomicBool = AtomicBool::new(true);

pub fn is_quitting() -> bool {
    QUITTING.load(Ordering::SeqCst)
}

pub fn set_quitting(value: bool) {
    QUITTING.store(value, Ordering::SeqCst);
}

pub fn should_minimize_to_tray() -> bool {
    MINIMIZE_TO_TRAY.load(Ordering::SeqCst)
}

pub fn set_minimize_to_tray(value: bool) {
    MINIMIZE_TO_TRAY.store(value, Ordering::SeqCst);
}

pub fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn spawn_tray_clip_command() {
    thread::spawn(|| {
        let bin_name = if cfg!(windows) {
            "pris-daemon.exe"
        } else {
            "pris-daemon"
        };
        let Some(bin_path) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(bin_name)))
        else {
            eprintln!("Warning: could not resolve {bin_name} path for tray clip trigger");
            return;
        };

        if !bin_path.is_file() {
            eprintln!(
                "Warning: {bin_name} not found at {} for tray clip trigger",
                bin_path.display()
            );
            return;
        }

        let mut cmd = Command::new(&bin_path);
        cmd.arg("clip")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        if let Err(err) = cmd.status() {
            eprintln!("Warning: tray clip trigger failed: {err}");
        }
    });
}

pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open", "Open Pris", true, None::<&str>)?;
    let save_clip_item = MenuItem::with_id(app, "save_clip", "Save Clip (F8)", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Pris", true, None::<&str>)?;

    let menu = Menu::with_items(app, &[&open_item, &save_clip_item, &separator, &quit_item])?;

    let mut builder = TrayIconBuilder::with_id("pris-tray")
        .tooltip("Pris — Local Game Recorder")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "save_clip" => spawn_tray_clip_command(),
            "quit" => {
                set_quitting(true);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    let _tray = builder.build(app)?;
    Ok(())
}

#[cfg(windows)]
pub fn try_acquire_single_instance() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    // SAFETY: Creating a named per-session mutex with a valid static null-terminated UTF-16 name.
    let handle = match unsafe { CreateMutexW(None, false, w!("Local\\PrisDesktopSingleInstance")) } {
        Ok(h) => h,
        Err(err) => {
            eprintln!("Warning: failed to create single-instance mutex: {err}");
            return true;
        }
    };

    // SAFETY: Immediately reading last error set by CreateMutexW on this thread.
    let last_err = unsafe { GetLastError() };
    if last_err == ERROR_ALREADY_EXISTS {
        // SAFETY: Searching for an existing top-level window titled "Pris" to bring it forward.
        if let Ok(hwnd) = unsafe { FindWindowW(None, w!("Pris")) } {
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
        return false;
    }

    // Intentionally leak the mutex handle for the lifetime of the process.
    let _ = handle;
    true
}

#[cfg(not(windows))]
pub fn try_acquire_single_instance() -> bool {
    true
}
