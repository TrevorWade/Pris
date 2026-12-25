use pris_ipc::default_data_dir;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub hotkey: Option<String>,
    pub synthetic: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 0,
            data_dir: default_data_dir(),
            hotkey: None,
            synthetic: false,
        }
    }
}

impl DaemonConfig {
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("pris.db")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
}
