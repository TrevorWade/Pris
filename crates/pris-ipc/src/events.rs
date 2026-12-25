use crate::methods::RecorderStateKind;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[serde(tag = "type", content = "payload", rename_all = "camelCase")]
pub enum PrisEvent {
    StateChanged {
        state: RecorderStateKind,
        active_game: Option<String>,
    },
    ClipPending {
        clip_id: String,
        remaining_ms: u64,
        pre_roll_ms: u64,
        post_roll_ms: u64,
    },
    ClipSaved {
        clip_id: String,
        title: String,
        file_path: String,
        duration_ms: u64,
    },
    BookmarkAdded {
        bookmark_id: String,
        timestamp_ms: i64,
        label: String,
    },
    SharePublished {
        share_id: String,
        clip_id: String,
        public_url: String,
    },
    ShareRevoked {
        share_id: String,
        slug: String,
    },
    MicMuteChanged {
        muted: bool,
    },
    DiskLow {
        available_bytes: u64,
        path: String,
    },
    GpuOverload {
        dropped_frames: u64,
        downgraded_preset: Option<String>,
    },
    TargetDetected {
        game_id: String,
        name: String,
        pid: u32,
    },
    TargetBlocked {
        pid: u32,
        name: String,
        reason: String,
    },
    PipelineStats {
        capture_fps: f32,
        encode_fps: f32,
        dropped_frames: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::methods::*;
    use crate::runtime::DaemonRuntimeInfo;
    use std::path::PathBuf;

    #[test]
    fn event_tagged_serialization() {
        let ev = PrisEvent::ClipPending {
            clip_id: "clip-1".to_string(),
            remaining_ms: 5000,
            pre_roll_ms: 15000,
            post_roll_ms: 10000,
        };
        let raw = serde_json::to_string(&ev).unwrap();
        assert!(raw.contains("\"type\":\"clipPending\""));
        let decoded: PrisEvent = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, ev);
    }

    #[test]
    fn export_ts_bindings() {
        let out_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("apps")
            .join("desktop")
            .join("src")
            .join("ipc")
            .join("generated");
        std::fs::create_dir_all(&out_dir).unwrap();

        DaemonRuntimeInfo::export_all_to(&out_dir).unwrap();
        RecorderStateKind::export_all_to(&out_dir).unwrap();
        CaptureModeKind::export_all_to(&out_dir).unwrap();
        BufferBackendKind::export_all_to(&out_dir).unwrap();
        ShareProviderKind::export_all_to(&out_dir).unwrap();
        ClipWindowConfig::export_all_to(&out_dir).unwrap();
        DaemonVersionResponse::export_all_to(&out_dir).unwrap();
        DaemonStatusResponse::export_all_to(&out_dir).unwrap();
        DaemonHealthResponse::export_all_to(&out_dir).unwrap();
        SaveClipParams::export_all_to(&out_dir).unwrap();
        PrisSettings::export_all_to(&out_dir).unwrap();
        ClipRecord::export_all_to(&out_dir).unwrap();
        BookmarkRecord::export_all_to(&out_dir).unwrap();
        ShareRecord::export_all_to(&out_dir).unwrap();
        GameOverrideConfig::export_all_to(&out_dir).unwrap();
        GameSummary::export_all_to(&out_dir).unwrap();
        UpdateClipParams::export_all_to(&out_dir).unwrap();
        AudioTrackEdit::export_all_to(&out_dir).unwrap();
        TrimSegment::export_all_to(&out_dir).unwrap();
        TrimClipParams::export_all_to(&out_dir).unwrap();
        GenerateThumbnailParams::export_all_to(&out_dir).unwrap();
        GenerateStoryboardParams::export_all_to(&out_dir).unwrap();
        PrisEvent::export_all_to(&out_dir).unwrap();
    }
}
