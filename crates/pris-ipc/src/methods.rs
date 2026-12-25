use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, TS)]
#[serde(rename_all = "camelCase")]
pub enum RecorderStateKind {
    #[default]
    Idle,
    SelectTarget,
    AttemptRecording,
    Recording,
    Cooldown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, TS)]
#[serde(rename_all = "camelCase")]
pub enum CaptureModeKind {
    #[default]
    Wgc,
    DxgiDuplication,
    Window,
    Screen,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, TS)]
#[serde(rename_all = "camelCase")]
pub enum BufferBackendKind {
    #[default]
    Memory,
    Mmap,
    Disk,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, TS)]
#[serde(rename_all = "camelCase")]
pub enum ShareProviderKind {
    #[default]
    S3Static,
    LocalTunnel,
    DiscordClipboard,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct ClipWindowConfig {
    pub pre_roll_sec: u32,
    pub post_roll_sec: u32,
}

impl Default for ClipWindowConfig {
    fn default() -> Self {
        Self {
            pre_roll_sec: 30,
            post_roll_sec: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct DaemonVersionResponse {
    pub version: String,
    pub protocol_version: u32,
    pub platform: String,
    pub arch: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusResponse {
    pub state: RecorderStateKind,
    pub active_game: Option<String>,
    pub uptime_sec: u64,
    pub fps: f32,
    pub dropped_frames: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct DaemonHealthResponse {
    pub ok: bool,
    pub db_ready: bool,
    pub schema_version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default, TS)]
#[serde(rename_all = "camelCase")]
pub struct SaveClipParams {
    pub pre_roll_sec: Option<u32>,
    pub post_roll_sec: Option<u32>,
    pub label: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_clip_hotkey() -> String {
    "F8".to_string()
}

fn default_gain_pct() -> u32 {
    100
}

fn default_clip_cooldown_ms() -> u32 {
    1_500
}

fn default_noise_gate_threshold_db() -> i32 {
    -42
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct PrisSettings {
    pub capture_mode: CaptureModeKind,
    pub buffer_backend: BufferBackendKind,
    pub clip_window: ClipWindowConfig,
    pub clip_folder: String,
    pub share_provider: ShareProviderKind,
    pub video_fps: u32,
    pub video_bitrate_kbps: u32,
    #[serde(default = "default_true")]
    pub auto_record_games: bool,
    #[serde(default)]
    pub launch_on_startup: bool,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default = "default_clip_hotkey")]
    pub clip_hotkey: String,
    #[serde(default)]
    pub desktop_fallback: bool,
    #[serde(default)]
    pub audio_output_device_id: Option<String>,
    #[serde(default)]
    pub audio_input_device_id: Option<String>,
    #[serde(default = "default_true")]
    pub capture_game_audio_only: bool,
    #[serde(default = "default_gain_pct")]
    pub game_audio_gain_pct: u32,
    #[serde(default = "default_gain_pct")]
    pub mic_audio_gain_pct: u32,
    #[serde(default = "default_clip_cooldown_ms")]
    pub clip_cooldown_ms: u32,
    #[serde(default)]
    pub mic_noise_gate_enabled: bool,
    #[serde(default = "default_noise_gate_threshold_db")]
    pub mic_noise_gate_threshold_db: i32,
}

impl Default for PrisSettings {
    fn default() -> Self {
        let clip_folder = std::env::var_os("USERPROFILE")
            .map(|p| format!("{}\\Videos\\Pris", p.to_string_lossy()))
            .unwrap_or_else(|| "Videos\\Pris".to_string());
        Self {
            capture_mode: CaptureModeKind::Wgc,
            buffer_backend: BufferBackendKind::Memory,
            clip_window: ClipWindowConfig::default(),
            clip_folder,
            share_provider: ShareProviderKind::S3Static,
            video_fps: 60,
            video_bitrate_kbps: 20_000,
            auto_record_games: true,
            launch_on_startup: false,
            minimize_to_tray: true,
            clip_hotkey: default_clip_hotkey(),
            desktop_fallback: false,
            audio_output_device_id: None,
            audio_input_device_id: None,
            capture_game_audio_only: true,
            game_audio_gain_pct: default_gain_pct(),
            mic_audio_gain_pct: default_gain_pct(),
            clip_cooldown_ms: default_clip_cooldown_ms(),
            mic_noise_gate_enabled: false,
            mic_noise_gate_threshold_db: default_noise_gate_threshold_db(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct ClipRecord {
    pub id: String,
    pub title: String,
    pub file_path: String,
    pub game_id: Option<String>,
    pub session_id: Option<String>,
    pub duration_ms: i64,
    pub trigger_at_ms: i64,
    pub pre_roll_ms: i64,
    pub post_roll_ms: i64,
    pub created_at: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub size_bytes: i64,
    pub thumbnail_path: Option<String>,
    pub storyboard_path: Option<String>,
    pub audio_tracks_json: String,
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct BookmarkRecord {
    pub id: String,
    pub session_id: Option<String>,
    pub clip_id: Option<String>,
    pub timestamp_ms: i64,
    pub label: String,
    pub source: String,
    pub metadata_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct ShareRecord {
    pub id: String,
    pub clip_id: String,
    pub slug: String,
    pub provider: ShareProviderKind,
    pub public_url: String,
    pub share_file_path: Option<String>,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct GameOverrideConfig {
    #[serde(default)]
    pub pre_roll_sec: Option<u32>,
    #[serde(default)]
    pub post_roll_sec: Option<u32>,
    #[serde(default)]
    pub capture_mode: Option<CaptureModeKind>,
    #[serde(default)]
    pub auto_record: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct GameSummary {
    pub id: String,
    pub name: String,
    pub clip_count: u32,
    pub overrides: GameOverrideConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct UpdateClipParams {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub game_id: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackEdit {
    pub track_id: u8,
    pub gain_pct: u32,
    pub muted: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct TrimSegment {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct TrimClipParams {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default)]
    pub segments: Option<Vec<TrimSegment>>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub audio_edits: Option<Vec<AudioTrackEdit>>,
    #[serde(default)]
    pub apply_mic_noise_gate: Option<bool>,
    #[serde(default)]
    pub mic_noise_gate_threshold_db: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct GenerateThumbnailParams {
    pub id: String,
    #[serde(default)]
    pub timestamp_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct GenerateStoryboardParams {
    pub id: String,
    #[serde(default)]
    pub columns: Option<u32>,
    #[serde(default)]
    pub thumb_width: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase1_settings_json_deserializes_with_phase2_defaults() {
        let raw = r#"{
            "captureMode": "wgc",
            "bufferBackend": "memory",
            "clipWindow": { "preRollSec": 30, "postRollSec": 0 },
            "clipFolder": "C:\\Videos\\Pris",
            "shareProvider": "s3Static",
            "videoFps": 60,
            "videoBitrateKbps": 20000
        }"#;
        let parsed: PrisSettings = serde_json::from_str(raw).unwrap();
        assert!(parsed.auto_record_games);
        assert!(!parsed.launch_on_startup);
        assert!(parsed.minimize_to_tray);
        assert_eq!(parsed.clip_hotkey, "F8");
        assert!(!parsed.desktop_fallback);
        assert_eq!(parsed.audio_output_device_id, None);
        assert_eq!(parsed.audio_input_device_id, None);
        assert!(parsed.capture_game_audio_only);
        assert_eq!(parsed.game_audio_gain_pct, 100);
        assert_eq!(parsed.mic_audio_gain_pct, 100);
        assert_eq!(parsed.clip_cooldown_ms, 1_500);
        assert!(!parsed.mic_noise_gate_enabled);
        assert_eq!(parsed.mic_noise_gate_threshold_db, -42);
    }
}
