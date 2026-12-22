use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OverlayError {
    #[error("Overlay error: {0}")]
    Other(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "payload", rename_all = "camelCase")]
pub enum OverlayCommand {
    SetVisible(bool),
    ShowClipPending {
        clip_id: String,
        remaining_ms: u64,
    },
    ShowClipSaved {
        clip_id: String,
        title: String,
    },
    ShowDiskLow {
        available_bytes: u64,
    },
    UpdateStatusPill {
        recording: bool,
        active_game: Option<String>,
        fps: u32,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OverlayState {
    pub visible: bool,
    pub recording: bool,
    pub active_game: Option<String>,
    pub fps: u32,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            visible: true,
            recording: false,
            active_game: None,
            fps: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_command_roundtrip() {
        let cmd = OverlayCommand::ShowClipPending {
            clip_id: "c1".to_string(),
            remaining_ms: 4000,
        };
        let raw = serde_json::to_string(&cmd).unwrap();
        let parsed: OverlayCommand = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, cmd);
    }
}
