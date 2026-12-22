use pris_ipc::{default_data_dir, read_runtime_info, DaemonRuntimeInfo};

#[tauri::command]
fn get_daemon_runtime_info() -> Option<DaemonRuntimeInfo> {
    read_runtime_info(&default_data_dir()).ok()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![get_daemon_runtime_info])
        .run(tauri::generate_context!())
        .expect("error while running Pris desktop application");
}
