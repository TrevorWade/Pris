use pris_ipc::{default_data_dir, read_runtime_info, remove_runtime_info, DaemonRuntimeInfo};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use tauri::Manager;

mod startup;
mod tray;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static SPAWN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn probe_running_daemon(data_dir: &Path) -> Option<DaemonRuntimeInfo> {
    let info = read_runtime_info(data_dir).ok()?;
    let addr = SocketAddr::from(([127, 0, 0, 1], info.port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok()?;
    Some(info)
}

fn daemon_binary_candidates() -> Vec<PathBuf> {
    let bin_name = if cfg!(windows) {
        "pris-daemon.exe"
    } else {
        "pris-daemon"
    };
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join(bin_name));
        }
    }
    out
}

#[tauri::command]
fn get_daemon_runtime_info() -> Option<DaemonRuntimeInfo> {
    read_runtime_info(&default_data_dir()).ok()
}

fn ensure_daemon_running_blocking() -> Result<DaemonRuntimeInfo, String> {
    let _guard = SPAWN_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let data_dir = default_data_dir();
    if let Some(info) = probe_running_daemon(&data_dir) {
        return Ok(info);
    }

    // Clear stale daemon.json if the referenced port is no longer listening.
    if read_runtime_info(&data_dir).is_ok() {
        let _ = remove_runtime_info(&data_dir);
    }

    let candidates = daemon_binary_candidates();
    let bin_path = candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| {
            let searched = candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "pris-daemon executable not found ({searched}). Run `cargo build -p pris-daemon` and retry."
            )
        })?;

    let mut cmd = Command::new(&bin_path);
    cmd.arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn {}: {e}", bin_path.display()))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(info) = probe_running_daemon(&data_dir) {
            return Ok(info);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "terminated by signal".to_string());
                return Err(format!(
                    "pris-daemon ({}) exited early with exit code {code}. Check logs in %LOCALAPPDATA%\\Pris\\logs for details.",
                    bin_path.display()
                ));
            }
            Ok(None) => {}
            Err(err) => {
                return Err(format!(
                    "Failed to check pris-daemon ({}) status: {err}. Check logs in %LOCALAPPDATA%\\Pris\\logs.",
                    bin_path.display()
                ));
            }
        }
        thread::sleep(Duration::from_millis(100));
    }

    Err(format!(
        "Timed out waiting for pris-daemon ({}) to become ready within 5s. Check logs in %LOCALAPPDATA%\\Pris\\logs.",
        bin_path.display()
    ))
}

#[tauri::command]
async fn ensure_daemon_running() -> Result<DaemonRuntimeInfo, String> {
    tauri::async_runtime::spawn_blocking(ensure_daemon_running_blocking)
        .await
        .map_err(|e| format!("Failed to run daemon launcher task: {e}"))?
}

#[tauri::command]
fn open_clip_folder(path: String) -> Result<(), String> {
    let trimmed = path.trim();
    let dir = if trimmed.is_empty() {
        std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Videos").join("Pris"))
            .unwrap_or_else(|| PathBuf::from("Videos").join("Pris"))
    } else {
        PathBuf::from(trimmed)
    };

    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create clips folder {}: {e}", dir.display()))?;

    #[cfg(windows)]
    {
        Command::new("explorer.exe")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("Failed to open {}: {e}", dir.display()))?;
    }

    #[cfg(not(windows))]
    {
        let _ = dir;
    }

    Ok(())
}

#[tauri::command]
fn get_launch_on_startup() -> Result<bool, String> {
    startup::is_launch_on_startup_enabled()
}

#[tauri::command]
fn set_launch_on_startup(enabled: bool) -> Result<(), String> {
    startup::set_launch_on_startup(enabled)
}

#[tauri::command]
fn set_minimize_to_tray(enabled: bool) {
    tray::set_minimize_to_tray(enabled);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if !tray::try_acquire_single_instance() {
        return;
    }

    let start_minimized = std::env::args().any(|a| a == "--minimized");

    tauri::Builder::default()
        .setup(move |app| {
            if let Err(err) = tray::setup_tray(app.handle()) {
                eprintln!("Warning: failed to initialize system tray: {err}");
            }
            if start_minimized {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if !tray::is_quitting() && tray::should_minimize_to_tray() {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_daemon_runtime_info,
            ensure_daemon_running,
            open_clip_folder,
            get_launch_on_startup,
            set_launch_on_startup,
            set_minimize_to_tray
        ])
        .run(tauri::generate_context!())
        .expect("error while running Pris desktop application");
}
