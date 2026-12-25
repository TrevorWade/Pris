use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use ts_rs::TS;

pub const RUNTIME_FILE_NAME: &str = "daemon.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRuntimeInfo {
    pub pid: u32,
    pub port: u16,
    pub ws_url: String,
    pub token: String,
    pub version: String,
    pub started_at: String,
    #[serde(default)]
    pub media_port: Option<u16>,
    #[serde(default)]
    pub media_base_url: Option<String>,
}

#[derive(Debug, Error)]
pub enum RuntimeInfoError {
    #[error("I/O error accessing runtime info file: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to parse/serialize runtime info JSON: {0}")]
    Json(#[from] serde_json::Error),
}

pub fn default_data_dir() -> PathBuf {
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local_app_data).join("Pris");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".pris");
    }
    std::env::temp_dir().join("Pris")
}

pub fn runtime_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(RUNTIME_FILE_NAME)
}

pub fn write_runtime_info(data_dir: &Path, info: &DaemonRuntimeInfo) -> Result<PathBuf, RuntimeInfoError> {
    fs::create_dir_all(data_dir)?;
    let path = runtime_file_path(data_dir);
    let tmp_path = data_dir.join(format!("{RUNTIME_FILE_NAME}.{}.tmp", info.pid));
    let body = serde_json::to_vec_pretty(info)?;
    fs::write(&tmp_path, body)?;
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    fs::rename(&tmp_path, &path)?;
    Ok(path)
}

pub fn read_runtime_info(data_dir: &Path) -> Result<DaemonRuntimeInfo, RuntimeInfoError> {
    let path = runtime_file_path(data_dir);
    let raw = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

pub fn remove_runtime_info(data_dir: &Path) -> Result<(), RuntimeInfoError> {
    let path = runtime_file_path(data_dir);
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn extract_bearer_token(auth_header: Option<&str>, query_str: Option<&str>) -> Option<String> {
    if let Some(header) = auth_header {
        let trimmed = header.trim();
        if let Some(rest) = trimmed.strip_prefix("Bearer ") {
            let tok = rest.trim();
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("bearer ") {
            let tok = rest.trim();
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }

    if let Some(query) = query_str {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "token" && !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_info_write_read_remove() {
        let dir = tempfile::tempdir().unwrap();
        let info = DaemonRuntimeInfo {
            pid: 1234,
            port: 49200,
            ws_url: "ws://127.0.0.1:49200".to_string(),
            token: "secret-token".to_string(),
            version: "0.1.0".to_string(),
            started_at: "2026-12-21T20:00:00Z".to_string(),
            media_port: Some(49201),
            media_base_url: Some("http://127.0.0.1:49201".to_string()),
        };

        let path = write_runtime_info(dir.path(), &info).unwrap();
        assert!(path.exists());
        let loaded = read_runtime_info(dir.path()).unwrap();
        assert_eq!(loaded, info);
        remove_runtime_info(dir.path()).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn bearer_token_extraction() {
        assert_eq!(
            extract_bearer_token(Some("Bearer abc123"), None).as_deref(),
            Some("abc123")
        );
        assert_eq!(
            extract_bearer_token(None, Some("foo=bar&token=xyz789")).as_deref(),
            Some("xyz789")
        );
        assert_eq!(extract_bearer_token(Some("Basic nope"), Some("a=b")), None);
        assert_eq!(extract_bearer_token(None, None), None);
    }
}
