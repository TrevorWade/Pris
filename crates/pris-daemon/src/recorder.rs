use crate::db::Database;
use crate::os_guards::{
    DiskSpaceProvider, Win32DiskSpaceProvider, LOW_DISK_BLOCK_BYTES, LOW_DISK_WARN_BYTES,
};
use chrono::Utc;
use pris_ipc::{
    BufferBackendKind, CaptureModeKind, ClipRecord, PrisEvent, PrisSettings, RecorderStateKind,
    SaveClipParams,
};
use pris_media::audio::{
    list_active_audio_sessions, list_audio_devices, AudioFormat, AudioTrackKind,
    SyntheticAudioSource, WasapiDeviceSource, WasapiProcessLoopbackSource,
};
use pris_media::buffer::{
    ClipSlice, ClipWindowManager, MemoryRingBuffer, MmapRingBuffer, PacketRingBuffer, PinHandle,
    ReadyClip,
};
use pris_media::encode::{
    extract_sps_pps, AudioCodec, AudioEncoderConfig, EncodedAudioPacket, EncodedVideoPacket,
    MfAudioEncoder, MfVideoEncoder, SyntheticMediaEncoder, VideoCodec, VideoEncoderConfig,
};
use pris_media::mux::mp4_writer::WriteSummary;
use pris_media::video::{
    CaptureTarget, CfrStabilizer, DxgiDupCapture, PixelFormat, SyntheticVideoConfig,
    SyntheticVideoSource, VideoScaler, WgcCapture,
};
use pris_media::{BufferBackend, ClipWindow, HighResTimerGuard, MediaError, NodeStats, PipelineNode, RingBuffer};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

const SYNTH_WIDTH: u32 = 1280;
const SYNTH_HEIGHT: u32 = 720;
const SYNTH_FPS: u32 = 30;
const SYNTH_GOP_FRAMES: u32 = 30;
const AUDIO_SAMPLE_RATE: u32 = 48_000;
const AUDIO_CHANNELS: u16 = 2;
const AAC_FRAME_SAMPLES: u64 = 1_024;
const MIN_BUFFER_CAPACITY_MS: u64 = 15_000;
const MAX_GAME_GAIN_PCT: u32 = 800;
const MAX_MIC_GAIN_PCT: u32 = 400;

/// Scales interleaved 16-bit PCM samples by `gain_pct` percent (100 = unity).
pub fn apply_gain_i16(samples: &[i16], gain_pct: u32) -> Vec<i16> {
    if gain_pct == 100 {
        return samples.to_vec();
    }
    if gain_pct == 0 {
        return vec![0; samples.len()];
    }
    let factor = gain_pct as f32 / 100.0;
    samples
        .iter()
        .map(|&s| (s as f32 * factor).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16)
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceDto {
    pub id: String,
    pub name: String,
    pub is_input: bool,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioProcessSessionDto {
    pub pid: u32,
    pub process_name: String,
    pub display_name: String,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct StartRecorderParams {
    #[serde(default)]
    pub synthetic: Option<bool>,
    #[serde(default)]
    pub clip_folder: Option<String>,
    #[serde(default)]
    pub pre_roll_sec: Option<u32>,
    #[serde(default)]
    pub post_roll_sec: Option<u32>,
    #[serde(default)]
    pub target_hwnd: Option<isize>,
    #[serde(default)]
    pub target_pid: Option<u32>,
    #[serde(default)]
    pub game_id: Option<String>,
    #[serde(default)]
    pub game_name: Option<String>,
    #[serde(default)]
    pub capture_mode_override: Option<CaptureModeKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecorderStatsResponse {
    pub state: RecorderStateKind,
    pub active_game: Option<String>,
    pub capture_fps: f32,
    pub encode_fps: f32,
    pub dropped_frames: u64,
    pub buffered_ms: u64,
    pub capacity_ms: u64,
    pub pending_clips: usize,
    pub encoder_backend: String,
    pub buffer_backend: String,
    pub synthetic: bool,
}

impl Default for RecorderStatsResponse {
    fn default() -> Self {
        Self {
            state: RecorderStateKind::Idle,
            active_game: None,
            capture_fps: 0.0,
            encode_fps: 0.0,
            dropped_frames: 0,
            buffered_ms: 0,
            capacity_ms: 0,
            pending_clips: 0,
            encoder_backend: "none".to_string(),
            buffer_backend: "memory".to_string(),
            synthetic: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StopRecorderResponse {
    pub stopped: bool,
    pub flushed_clips: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SaveClipResponse {
    pub clip_id: String,
    pub status: String,
    pub trigger_at_ms: i64,
    pub pre_roll_ms: i64,
    pub post_roll_ms: i64,
    pub file_path: Option<String>,
    pub clip: Option<ClipRecord>,
}

#[derive(Debug, Error)]
pub enum RecorderError {
    #[error("Recorder is not ready: {0}")]
    NotReady(String),
    #[error("Recorder error: {0}")]
    Failed(String),
    #[error("Invalid parameters: {0}")]
    InvalidParams(String),
}

pub trait RecorderController: Send + Sync {
    fn start(&self, params: StartRecorderParams) -> Result<RecorderStatsResponse, RecorderError>;
    fn stop(&self) -> Result<StopRecorderResponse, RecorderError>;
    fn save_clip(&self, params: SaveClipParams) -> Result<SaveClipResponse, RecorderError>;
    fn stats(&self) -> RecorderStatsResponse;
    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceDto>, RecorderError>;
    fn list_process_sessions(&self) -> Result<Vec<AudioProcessSessionDto>, RecorderError>;

    fn set_track_gain(&self, _track: &str, _gain_pct: u32) -> Result<(), RecorderError> {
        Ok(())
    }

    fn apply_settings(&self, _settings: &PrisSettings) -> Result<bool, RecorderError> {
        Ok(false)
    }

    fn is_recording(&self) -> bool {
        self.stats().state == RecorderStateKind::Recording
    }

    fn set_disk_provider(&self, _provider: Arc<dyn DiskSpaceProvider>) {}
}

/// Fallback no-op controller useful for isolated unit tests.
#[derive(Debug, Default)]
pub struct PlaceholderRecorderController;

impl RecorderController for PlaceholderRecorderController {
    fn start(&self, _params: StartRecorderParams) -> Result<RecorderStatsResponse, RecorderError> {
        Err(RecorderError::NotReady(
            "media pipeline not initialized".to_string(),
        ))
    }

    fn stop(&self) -> Result<StopRecorderResponse, RecorderError> {
        Ok(StopRecorderResponse {
            stopped: true,
            flushed_clips: 0,
        })
    }

    fn save_clip(&self, _params: SaveClipParams) -> Result<SaveClipResponse, RecorderError> {
        Err(RecorderError::NotReady(
            "recorder is not running".to_string(),
        ))
    }

    fn stats(&self) -> RecorderStatsResponse {
        RecorderStatsResponse::default()
    }

    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceDto>, RecorderError> {
        Ok(Vec::new())
    }

    fn list_process_sessions(&self) -> Result<Vec<AudioProcessSessionDto>, RecorderError> {
        Ok(Vec::new())
    }
}

enum PacketBuffer {
    Memory(MemoryRingBuffer),
    Mmap(MmapRingBuffer),
}

impl PacketBuffer {
    fn label(&self) -> &'static str {
        match self {
            PacketBuffer::Memory(_) => "memory",
            PacketBuffer::Mmap(_) => "mmap",
        }
    }
}

impl PipelineNode for PacketBuffer {
    fn id(&self) -> &str {
        match self {
            PacketBuffer::Memory(b) => b.id(),
            PacketBuffer::Mmap(b) => b.id(),
        }
    }

    fn name(&self) -> &str {
        match self {
            PacketBuffer::Memory(b) => b.name(),
            PacketBuffer::Mmap(b) => b.name(),
        }
    }

    fn start(&mut self) -> Result<(), MediaError> {
        match self {
            PacketBuffer::Memory(b) => b.start(),
            PacketBuffer::Mmap(b) => b.start(),
        }
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        match self {
            PacketBuffer::Memory(b) => b.stop(),
            PacketBuffer::Mmap(b) => b.stop(),
        }
    }

    fn stats(&self) -> NodeStats {
        match self {
            PacketBuffer::Memory(b) => b.stats(),
            PacketBuffer::Mmap(b) => b.stats(),
        }
    }
}

impl RingBuffer for PacketBuffer {
    fn backend(&self) -> BufferBackend {
        match self {
            PacketBuffer::Memory(b) => b.backend(),
            PacketBuffer::Mmap(b) => b.backend(),
        }
    }

    fn capacity_ms(&self) -> u64 {
        match self {
            PacketBuffer::Memory(b) => b.capacity_ms(),
            PacketBuffer::Mmap(b) => b.capacity_ms(),
        }
    }

    fn buffered_ms(&self) -> u64 {
        match self {
            PacketBuffer::Memory(b) => b.buffered_ms(),
            PacketBuffer::Mmap(b) => b.buffered_ms(),
        }
    }
}

impl PacketRingBuffer for PacketBuffer {
    fn push_video(&mut self, packet: EncodedVideoPacket) -> Result<(), MediaError> {
        match self {
            PacketBuffer::Memory(b) => b.push_video(packet),
            PacketBuffer::Mmap(b) => b.push_video(packet),
        }
    }

    fn push_audio(&mut self, packet: EncodedAudioPacket) -> Result<(), MediaError> {
        match self {
            PacketBuffer::Memory(b) => b.push_audio(packet),
            PacketBuffer::Mmap(b) => b.push_audio(packet),
        }
    }

    fn register_audio_track(
        &mut self,
        track_id: u8,
        name: &str,
        sample_rate: u32,
        channels: u16,
        codec: AudioCodec,
        audio_specific_config: Vec<u8>,
    ) {
        match self {
            PacketBuffer::Memory(b) => {
                b.register_audio_track(track_id, name, sample_rate, channels, codec, audio_specific_config);
            }
            PacketBuffer::Mmap(b) => {
                b.register_audio_track(track_id, name, sample_rate, channels, codec, audio_specific_config);
            }
        }
    }

    fn set_video_config(&mut self, width: u32, height: u32, sps: Vec<u8>, pps: Vec<u8>) {
        match self {
            PacketBuffer::Memory(b) => b.set_video_config(width, height, sps, pps),
            PacketBuffer::Mmap(b) => b.set_video_config(width, height, sps, pps),
        }
    }

    fn pin(&mut self, start_ms: u64) -> PinHandle {
        match self {
            PacketBuffer::Memory(b) => b.pin(start_ms),
            PacketBuffer::Mmap(b) => b.pin(start_ms),
        }
    }

    fn unpin(&mut self, handle: PinHandle) {
        match self {
            PacketBuffer::Memory(b) => b.unpin(handle),
            PacketBuffer::Mmap(b) => b.unpin(handle),
        }
    }

    fn active_pin_count(&self) -> usize {
        match self {
            PacketBuffer::Memory(b) => b.active_pin_count(),
            PacketBuffer::Mmap(b) => b.active_pin_count(),
        }
    }

    fn min_pinned_start_ms(&self) -> Option<u64> {
        match self {
            PacketBuffer::Memory(b) => b.min_pinned_start_ms(),
            PacketBuffer::Mmap(b) => b.min_pinned_start_ms(),
        }
    }

    fn gop_count(&self) -> usize {
        match self {
            PacketBuffer::Memory(b) => b.gop_count(),
            PacketBuffer::Mmap(b) => b.gop_count(),
        }
    }

    fn video_packet_count(&self) -> usize {
        match self {
            PacketBuffer::Memory(b) => b.video_packet_count(),
            PacketBuffer::Mmap(b) => b.video_packet_count(),
        }
    }

    fn audio_packet_count(&self, track_id: u8) -> usize {
        match self {
            PacketBuffer::Memory(b) => b.audio_packet_count(track_id),
            PacketBuffer::Mmap(b) => b.audio_packet_count(track_id),
        }
    }

    fn audio_track_ids(&self) -> Vec<u8> {
        match self {
            PacketBuffer::Memory(b) => b.audio_track_ids(),
            PacketBuffer::Mmap(b) => b.audio_track_ids(),
        }
    }

    fn earliest_pts_ms(&self) -> Option<u64> {
        match self {
            PacketBuffer::Memory(b) => b.earliest_pts_ms(),
            PacketBuffer::Mmap(b) => b.earliest_pts_ms(),
        }
    }

    fn latest_pts_ms(&self) -> Option<u64> {
        match self {
            PacketBuffer::Memory(b) => b.latest_pts_ms(),
            PacketBuffer::Mmap(b) => b.latest_pts_ms(),
        }
    }

    fn extract_slice(
        &self,
        window: ClipWindow,
        end_override_ms: Option<u64>,
    ) -> Result<ClipSlice, MediaError> {
        match self {
            PacketBuffer::Memory(b) => b.extract_slice(window, end_override_ms),
            PacketBuffer::Mmap(b) => b.extract_slice(window, end_override_ms),
        }
    }
}

struct SharedPipeline {
    buffer: PacketBuffer,
    window_mgr: ClipWindowManager,
    clip_ids: HashMap<u64, String>,
    current_pts_ms: u64,
    session_start: Option<Instant>,
    capture_fps: f32,
    encode_fps: f32,
    dropped_frames: u64,
    encoder_backend: String,
    active_game: Option<String>,
    synthetic: bool,
}

impl SharedPipeline {
    fn stats(&self) -> RecorderStatsResponse {
        RecorderStatsResponse {
            state: RecorderStateKind::Recording,
            active_game: self.active_game.clone(),
            capture_fps: self.capture_fps,
            encode_fps: self.encode_fps,
            dropped_frames: self.dropped_frames,
            buffered_ms: self.buffer.buffered_ms(),
            capacity_ms: self.buffer.capacity_ms(),
            pending_clips: self.window_mgr.pending_count(),
            encoder_backend: self.encoder_backend.clone(),
            buffer_backend: self.buffer.label().to_string(),
            synthetic: self.synthetic,
        }
    }
}

struct ExportContext {
    db: Arc<Database>,
    events_tx: broadcast::Sender<PrisEvent>,
    data_dir: PathBuf,
    synthetic: bool,
    fps: u32,
    width: u32,
    height: u32,
    game_id: Option<String>,
    game_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RestartConfig {
    capture_mode: CaptureModeKind,
    buffer_backend: BufferBackendKind,
    video_fps: u32,
    video_bitrate_kbps: u32,
    audio_output_device_id: Option<String>,
    audio_input_device_id: Option<String>,
    capture_game_audio_only: bool,
}

impl From<&PrisSettings> for RestartConfig {
    fn from(s: &PrisSettings) -> Self {
        Self {
            capture_mode: s.capture_mode,
            buffer_backend: s.buffer_backend,
            video_fps: s.video_fps,
            video_bitrate_kbps: s.video_bitrate_kbps,
            audio_output_device_id: s.audio_output_device_id.clone(),
            audio_input_device_id: s.audio_input_device_id.clone(),
            capture_game_audio_only: s.capture_game_audio_only,
        }
    }
}

struct PendingExportTask {
    handle: JoinHandle<Result<ClipRecord, String>>,
}

struct ActiveSession {
    clip_folder: PathBuf,
    default_pre_roll_sec: u32,
    default_post_roll_sec: u32,
    synthetic: bool,
    fps: u32,
    width: u32,
    height: u32,
    game_id: Option<String>,
    game_name: Option<String>,
    start_params: StartRecorderParams,
    restart_config: RestartConfig,
    running: Arc<AtomicBool>,
    pending_count: Arc<AtomicUsize>,
    pipeline: Arc<Mutex<SharedPipeline>>,
    exports: Arc<Mutex<Vec<PendingExportTask>>>,
    loop_handle: Option<JoinHandle<()>>,
    audio_handle: Option<JoinHandle<()>>,
}

pub struct MediaRecorderController {
    db: Arc<Database>,
    events_tx: broadcast::Sender<PrisEvent>,
    default_synthetic: bool,
    default_data_dir: PathBuf,
    game_gain_pct: Arc<AtomicU32>,
    mic_gain_pct: Arc<AtomicU32>,
    mic_noise_gate_enabled: Arc<AtomicBool>,
    mic_noise_gate_threshold_db: Arc<AtomicI32>,
    clip_cooldown_ms: Arc<AtomicU32>,
    last_clip_trigger: Mutex<Option<Instant>>,
    disk_provider: Mutex<Arc<dyn DiskSpaceProvider>>,
    session: Mutex<Option<ActiveSession>>,
}

impl MediaRecorderController {
    pub fn new(
        db: Arc<Database>,
        events_tx: broadcast::Sender<PrisEvent>,
        default_synthetic: bool,
        default_data_dir: PathBuf,
    ) -> Self {
        let initial_settings = db.load_or_init_settings().ok();
        let game_gain = initial_settings
            .as_ref()
            .map(|s| s.game_audio_gain_pct.clamp(0, MAX_GAME_GAIN_PCT))
            .unwrap_or(100);
        let mic_gain = initial_settings
            .as_ref()
            .map(|s| s.mic_audio_gain_pct.clamp(0, MAX_MIC_GAIN_PCT))
            .unwrap_or(100);
        let noise_gate_enabled = initial_settings
            .as_ref()
            .map(|s| s.mic_noise_gate_enabled)
            .unwrap_or(false);
        let noise_gate_threshold_db = initial_settings
            .as_ref()
            .map(|s| s.mic_noise_gate_threshold_db)
            .unwrap_or(-42);
        let cooldown = initial_settings
            .as_ref()
            .map(|s| s.clip_cooldown_ms)
            .unwrap_or(1_500);
        Self {
            db,
            events_tx,
            default_synthetic,
            default_data_dir,
            game_gain_pct: Arc::new(AtomicU32::new(game_gain)),
            mic_gain_pct: Arc::new(AtomicU32::new(mic_gain)),
            mic_noise_gate_enabled: Arc::new(AtomicBool::new(noise_gate_enabled)),
            mic_noise_gate_threshold_db: Arc::new(AtomicI32::new(noise_gate_threshold_db)),
            clip_cooldown_ms: Arc::new(AtomicU32::new(cooldown)),
            last_clip_trigger: Mutex::new(None),
            disk_provider: Mutex::new(Arc::new(Win32DiskSpaceProvider)),
            session: Mutex::new(None),
        }
    }

    pub fn game_gain_pct(&self) -> u32 {
        self.game_gain_pct.load(Ordering::Relaxed)
    }

    pub fn mic_gain_pct(&self) -> u32 {
        self.mic_gain_pct.load(Ordering::Relaxed)
    }

    pub fn mic_noise_gate_enabled(&self) -> bool {
        self.mic_noise_gate_enabled.load(Ordering::Relaxed)
    }

    pub fn mic_noise_gate_threshold_db(&self) -> i32 {
        self.mic_noise_gate_threshold_db.load(Ordering::Relaxed)
    }

    pub fn clip_cooldown_ms(&self) -> u32 {
        self.clip_cooldown_ms.load(Ordering::Relaxed)
    }

    fn get_disk_provider(&self) -> Arc<dyn DiskSpaceProvider> {
        self.disk_provider
            .lock()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(Win32DiskSpaceProvider))
    }

    fn build_buffer(
        &self,
        backend: BufferBackendKind,
        capacity_ms: u64,
    ) -> Result<PacketBuffer, RecorderError> {
        let cap = capacity_ms.max(MIN_BUFFER_CAPACITY_MS);
        match backend {
            BufferBackendKind::Memory => {
                let mut buf = MemoryRingBuffer::new(cap);
                if let Err(err) = buf.start() {
                    warn!("MemoryRingBuffer failed to start: {err}");
                }
                Ok(PacketBuffer::Memory(buf))
            }
            BufferBackendKind::Mmap | BufferBackendKind::Disk => {
                let ring_path = self.default_data_dir.join("ring_buffer.bin");
                let mut buf = MmapRingBuffer::with_path(&ring_path, cap, 8 * 1024 * 1024)
                    .map_err(|e| RecorderError::Failed(format!("failed to init mmap ring buffer: {e}")))?;
                if let Err(err) = buf.start() {
                    warn!("MmapRingBuffer failed to start ({}): {err}", ring_path.display());
                }
                Ok(PacketBuffer::Mmap(buf))
            }
        }
    }

    fn export_ctx(&self, session: &ActiveSession) -> ExportContext {
        ExportContext {
            db: Arc::clone(&self.db),
            events_tx: self.events_tx.clone(),
            data_dir: self.default_data_dir.clone(),
            synthetic: session.synthetic,
            fps: session.fps,
            width: session.width,
            height: session.height,
            game_id: session.game_id.clone(),
            game_name: session.game_name.clone(),
        }
    }
}

impl RecorderController for MediaRecorderController {
    fn set_track_gain(&self, track: &str, gain_pct: u32) -> Result<(), RecorderError> {
        match track.to_ascii_lowercase().as_str() {
            "game" | "loopback" | "system" => {
                let clamped = gain_pct.clamp(0, MAX_GAME_GAIN_PCT);
                self.game_gain_pct.store(clamped, Ordering::Relaxed);
                info!(track = "game", gain_pct = clamped, "Updated live audio gain");
                Ok(())
            }
            "mic" | "microphone" => {
                let clamped = gain_pct.clamp(0, MAX_MIC_GAIN_PCT);
                self.mic_gain_pct.store(clamped, Ordering::Relaxed);
                info!(track = "mic", gain_pct = clamped, "Updated live audio gain");
                Ok(())
            }
            other => Err(RecorderError::InvalidParams(format!(
                "Unknown audio track '{other}' (expected 'game' or 'mic')"
            ))),
        }
    }

    fn apply_settings(&self, settings: &PrisSettings) -> Result<bool, RecorderError> {
        self.game_gain_pct.store(
            settings.game_audio_gain_pct.clamp(0, MAX_GAME_GAIN_PCT),
            Ordering::Relaxed,
        );
        self.mic_gain_pct.store(
            settings.mic_audio_gain_pct.clamp(0, MAX_MIC_GAIN_PCT),
            Ordering::Relaxed,
        );
        self.mic_noise_gate_enabled
            .store(settings.mic_noise_gate_enabled, Ordering::Relaxed);
        self.mic_noise_gate_threshold_db
            .store(settings.mic_noise_gate_threshold_db, Ordering::Relaxed);
        self.clip_cooldown_ms
            .store(settings.clip_cooldown_ms, Ordering::Relaxed);

        let new_restart_cfg = RestartConfig::from(settings);
        let required_capacity_ms = (u64::from(settings.clip_window.pre_roll_sec)
            + u64::from(settings.clip_window.post_roll_sec)
            + 15)
            .saturating_mul(1_000);
        let restart_params = {
            let mut guard = self
                .session
                .lock()
                .map_err(|_| RecorderError::Failed("recorder mutex poisoned".to_string()))?;
            let Some(session) = guard.as_mut() else {
                return Ok(false);
            };
            let current_capacity_ms = session
                .pipeline
                .lock()
                .map(|p| p.buffer.capacity_ms())
                .unwrap_or(0);
            let old_capture_mode = session.restart_config.capture_mode;
            let needs_capacity_resize = required_capacity_ms > current_capacity_ms;
            // Always hot-update clip window without restarting video unless the ring buffer needs to grow.
            session.default_pre_roll_sec = settings.clip_window.pre_roll_sec;
            session.default_post_roll_sec = settings.clip_window.post_roll_sec;
            if session.restart_config != new_restart_cfg || needs_capacity_resize {
                let mut params = session.start_params.clone();
                if old_capture_mode != new_restart_cfg.capture_mode {
                    params.capture_mode_override = None;
                }
                Some(params)
            } else {
                None
            }
        };

        if let Some(params) = restart_params {
            info!("Restart-requiring recorder settings changed; restarting active session");
            let _ = self.stop()?;
            let _ = self.start(params)?;
            return Ok(true);
        }

        Ok(false)
    }

    fn set_disk_provider(&self, provider: Arc<dyn DiskSpaceProvider>) {
        if let Ok(mut guard) = self.disk_provider.lock() {
            *guard = provider;
        }
    }

    fn start(&self, params: StartRecorderParams) -> Result<RecorderStatsResponse, RecorderError> {
        let mut session_guard = self
            .session
            .lock()
            .map_err(|_| RecorderError::Failed("recorder mutex poisoned".to_string()))?;

        if let Some(existing) = session_guard.as_ref() {
            let p = existing
                .pipeline
                .lock()
                .map_err(|_| RecorderError::Failed("active recorder pipeline mutex poisoned".into()))?;
            return Ok(p.stats());
        }

        let settings = self
            .db
            .load_or_init_settings()
            .map_err(|e| RecorderError::Failed(format!("failed to load settings: {e}")))?;

        self.game_gain_pct.store(
            settings.game_audio_gain_pct.clamp(0, MAX_GAME_GAIN_PCT),
            Ordering::Relaxed,
        );
        self.mic_gain_pct.store(
            settings.mic_audio_gain_pct.clamp(0, MAX_MIC_GAIN_PCT),
            Ordering::Relaxed,
        );
        self.mic_noise_gate_enabled
            .store(settings.mic_noise_gate_enabled, Ordering::Relaxed);
        self.mic_noise_gate_threshold_db
            .store(settings.mic_noise_gate_threshold_db, Ordering::Relaxed);
        self.clip_cooldown_ms
            .store(settings.clip_cooldown_ms, Ordering::Relaxed);

        let restart_config = RestartConfig::from(&settings);
        let synthetic = params.synthetic.unwrap_or(self.default_synthetic);
        let game_id = params.game_id.clone();
        let game_name = params.game_name.clone();
        let default_pre_roll_sec = params
            .pre_roll_sec
            .unwrap_or(settings.clip_window.pre_roll_sec);
        let default_post_roll_sec = params
            .post_roll_sec
            .unwrap_or(settings.clip_window.post_roll_sec);

        let clip_folder = params
            .clip_folder
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if settings.clip_folder.trim().is_empty() {
                    self.default_data_dir.join("clips")
                } else {
                    PathBuf::from(&settings.clip_folder)
                }
            });
        std::fs::create_dir_all(&clip_folder)
            .map_err(|e| RecorderError::Failed(format!("failed to create clip folder {}: {e}", clip_folder.display())))?;

        let capacity_ms = (u64::from(default_pre_roll_sec) + u64::from(default_post_roll_sec) + 15)
            .saturating_mul(1_000);
        let mut buffer = self.build_buffer(settings.buffer_backend, capacity_ms)?;

        let running = Arc::new(AtomicBool::new(true));
        let pending_count = Arc::new(AtomicUsize::new(0));
        let exports: Arc<Mutex<Vec<PendingExportTask>>> = Arc::new(Mutex::new(Vec::new()));

        let (pipeline, loop_handle, audio_handle, fps, width, height) = if synthetic {
            let mut enc = SyntheticMediaEncoder::new(
                SYNTH_WIDTH,
                SYNTH_HEIGHT,
                SYNTH_FPS,
                SYNTH_GOP_FRAMES,
            );
            if let Err(err) = enc.start() {
                warn!("SyntheticMediaEncoder failed to start: {err}");
            }

            buffer.set_video_config(
                enc.width(),
                enc.height(),
                enc.sps().to_vec(),
                enc.pps().to_vec(),
            );
            buffer.register_audio_track(
                1,
                "Game Audio",
                enc.sample_rate(),
                enc.channels(),
                AudioCodec::Aac,
                enc.audio_specific_config().to_vec(),
            );
            buffer.register_audio_track(
                2,
                "Microphone",
                enc.sample_rate(),
                enc.channels(),
                AudioCodec::Aac,
                enc.audio_specific_config().to_vec(),
            );

            let mut synth_video = SyntheticVideoSource::new(SyntheticVideoConfig {
                width: 320,
                height: 180,
                fps: SYNTH_FPS,
                format: PixelFormat::Nv12,
                ..SyntheticVideoConfig::default()
            });
            if let Err(err) = synth_video.start() {
                warn!("SyntheticVideoSource failed to start: {err}");
            }

            let mut synth_game_audio = SyntheticAudioSource::new(1, 440.0)
                .with_kind(AudioTrackKind::GameProcess)
                .with_format(AudioFormat::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS));
            let mut synth_mic_audio = SyntheticAudioSource::new(2, 880.0)
                .with_kind(AudioTrackKind::Microphone)
                .with_format(AudioFormat::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS));
            if let Err(err) = synth_game_audio.start() {
                warn!("Synthetic game audio source failed to start: {err}");
            }
            if let Err(err) = synth_mic_audio.start() {
                warn!("Synthetic mic audio source failed to start: {err}");
            }

            let mut cfr = CfrStabilizer::new(SYNTH_FPS)
                .map_err(|e| RecorderError::Failed(format!("CfrStabilizer init failed: {e}")))?;

            // Seed frame 0 keyframe + matching audio immediately so instant postRoll=0 clips always work.
            let first_v = enc.encode_video_frame(0, 0);
            if let Err(err) = buffer.push_video(first_v) {
                warn!("Ring buffer push_video failed on synthetic frame 0: {err}");
            }
            let first_end_ms = 1_000 / u64::from(SYNTH_FPS);
            let mut audio_idx = 0u64;
            while (audio_idx * AAC_FRAME_SAMPLES * 1_000) / u64::from(AUDIO_SAMPLE_RATE) < first_end_ms
            {
                let a_pts = (audio_idx * AAC_FRAME_SAMPLES * 1_000) / u64::from(AUDIO_SAMPLE_RATE);
                if let Err(err) = buffer.push_audio(enc.encode_audio_frame(1, audio_idx, a_pts)) {
                    warn!("Ring buffer push_audio failed on synthetic track 1: {err}");
                }
                if let Err(err) = buffer.push_audio(enc.encode_audio_frame(2, audio_idx, a_pts)) {
                    warn!("Ring buffer push_audio failed on synthetic track 2: {err}");
                }
                audio_idx += 1;
            }

            let active_game_label = game_name
                .clone()
                .unwrap_or_else(|| "Synthetic Test".to_string());
            let pipeline = Arc::new(Mutex::new(SharedPipeline {
                buffer,
                window_mgr: ClipWindowManager::new(),
                clip_ids: HashMap::new(),
                current_pts_ms: first_end_ms,
                session_start: Some(Instant::now()),
                capture_fps: SYNTH_FPS as f32,
                encode_fps: SYNTH_FPS as f32,
                dropped_frames: 0,
                encoder_backend: "synthetic".to_string(),
                active_game: Some(active_game_label),
                synthetic: true,
            }));

            let ctx = ExportContext {
                db: Arc::clone(&self.db),
                events_tx: self.events_tx.clone(),
                data_dir: self.default_data_dir.clone(),
                synthetic: true,
                fps: SYNTH_FPS,
                width: SYNTH_WIDTH,
                height: SYNTH_HEIGHT,
                game_id: game_id.clone(),
                game_name: game_name.clone(),
            };

            let run_flag = Arc::clone(&running);
            let pending_ref = Arc::clone(&pending_count);
            let pipe_ref = Arc::clone(&pipeline);
            let exports_ref = Arc::clone(&exports);
            let events_tx = self.events_tx.clone();

            let handle = thread::Builder::new()
                .name("pris-synth-recorder".to_string())
                .spawn(move || {
                    let start = Instant::now();
                    let mut video_idx = 1u64;
                    let mut a_idx = audio_idx;
                    let mut last_stats_emit = Instant::now();
                    let frame_period = Duration::from_millis(1_000 / u64::from(SYNTH_FPS));

                    while run_flag.load(Ordering::Relaxed) {
                        let target_pts = start.elapsed().as_millis() as u64;
                        let mut extracted = Vec::new();
                        let mut stats_event = None;

                        {
                            if let Ok(mut st) = pipe_ref.lock() {
                                // Emit synchronized video + multi-track audio up to target_pts.
                                let mut pushed_any = false;
                                let mut steps = 0usize;
                                while ((video_idx * 1_000) / u64::from(SYNTH_FPS)) <= target_pts
                                    && steps < 6
                                {
                                    let v_pts = (video_idx * 1_000) / u64::from(SYNTH_FPS);
                                    if let Ok(Some(raw_frame)) = synth_video.next_frame() {
                                        let _ = cfr.ingest(raw_frame);
                                    }
                                    let _ = synth_game_audio.next_frame();
                                    let _ = synth_mic_audio.next_frame();

                                    let vp = enc.encode_video_frame(video_idx, v_pts);
                                    if let Err(err) = st.buffer.push_video(vp) {
                                        warn!("Ring buffer push_video failed: {err}");
                                    }
                                    video_idx += 1;

                                    let next_v_pts = (video_idx * 1_000) / u64::from(SYNTH_FPS);
                                    while (a_idx * AAC_FRAME_SAMPLES * 1_000)
                                        / u64::from(AUDIO_SAMPLE_RATE)
                                        < next_v_pts
                                    {
                                        let a_pts = (a_idx * AAC_FRAME_SAMPLES * 1_000)
                                            / u64::from(AUDIO_SAMPLE_RATE);
                                        if let Err(err) = st
                                            .buffer
                                            .push_audio(enc.encode_audio_frame(1, a_idx, a_pts))
                                        {
                                            warn!("Ring buffer push_audio failed (track 1): {err}");
                                        }
                                        if let Err(err) = st
                                            .buffer
                                            .push_audio(enc.encode_audio_frame(2, a_idx, a_pts))
                                        {
                                            warn!("Ring buffer push_audio failed (track 2): {err}");
                                        }
                                        a_idx += 1;
                                    }

                                    st.current_pts_ms = next_v_pts;
                                    pushed_any = true;
                                    steps += 1;
                                }

                                if pushed_any {
                                    let pts_now = st.current_pts_ms;
                                    let SharedPipeline {
                                        ref mut window_mgr,
                                        ref mut buffer,
                                        ref mut clip_ids,
                                        ..
                                    } = *st;
                                    match window_mgr.poll_and_extract(buffer, pts_now) {
                                        Ok(ready_list) => {
                                            for (ready, slice) in ready_list {
                                                let clip_id = clip_ids
                                                    .remove(&ready.id)
                                                    .unwrap_or_else(new_clip_id);
                                                extracted.push((clip_id, ready, slice));
                                            }
                                            pending_ref
                                                .store(window_mgr.pending_count(), Ordering::Release);
                                        }
                                        Err(err) => {
                                            warn!("Synthetic poll_and_extract failed at {pts_now}ms: {err}");
                                        }
                                    }
                                }

                                st.dropped_frames = cfr.cfr_stats().dropped_frames;
                                if last_stats_emit.elapsed() >= Duration::from_secs(1) {
                                    last_stats_emit = Instant::now();
                                    stats_event = Some(PrisEvent::PipelineStats {
                                        capture_fps: st.capture_fps,
                                        encode_fps: st.encode_fps,
                                        dropped_frames: st.dropped_frames,
                                    });
                                }
                            }
                        }

                        if let Some(ev) = stats_event {
                            let _ = events_tx.send(ev);
                        }

                        for (clip_id, ready, slice) in extracted {
                            spawn_export_task(&ctx, &exports_ref, clip_id, ready, slice);
                        }

                        prune_finished_exports(&exports_ref);
                        thread::sleep(frame_period.min(Duration::from_millis(15)));
                    }

                    let _ = synth_video.stop();
                    let _ = synth_game_audio.stop();
                    let _ = synth_mic_audio.stop();
                    let _ = enc.stop();
                })
                .map_err(|e| RecorderError::Failed(format!("failed to spawn synthetic loop: {e}")))?;

            (pipeline, handle, None, SYNTH_FPS, SYNTH_WIDTH, SYNTH_HEIGHT)
        } else {
            let started = self.start_live_pipeline(
                &settings,
                &params,
                buffer,
                &running,
                &pending_count,
                &exports,
            )?;
            (
                started.pipeline,
                started.loop_handle,
                started.audio_handle,
                started.fps,
                started.width,
                started.height,
            )
        };

        let initial_stats = pipeline
            .lock()
            .map(|p| p.stats())
            .unwrap_or_else(|_| {
                warn!("Pipeline mutex poisoned while reading initial stats");
                RecorderStatsResponse::default()
            });

        *session_guard = Some(ActiveSession {
            clip_folder,
            default_pre_roll_sec,
            default_post_roll_sec,
            synthetic,
            fps,
            width,
            height,
            game_id,
            game_name,
            start_params: params,
            restart_config,
            running,
            pending_count,
            pipeline,
            exports,
            loop_handle: Some(loop_handle),
            audio_handle,
        });

        let _ = self.events_tx.send(PrisEvent::StateChanged {
            state: RecorderStateKind::Recording,
            active_game: initial_stats.active_game.clone(),
        });

        info!(
            synthetic = synthetic,
            encoder = %initial_stats.encoder_backend,
            buffer = %initial_stats.buffer_backend,
            "Recorder started"
        );
        Ok(initial_stats)
    }

    fn stop(&self) -> Result<StopRecorderResponse, RecorderError> {
        let mut session_opt = {
            let mut guard = self
                .session
                .lock()
                .map_err(|_| RecorderError::Failed("recorder mutex poisoned".to_string()))?;
            guard.take()
        };

        let Some(ref mut session) = session_opt else {
            return Ok(StopRecorderResponse {
                stopped: true,
                flushed_clips: 0,
            });
        };

        session.running.store(false, Ordering::SeqCst);
        if let Some(handle) = session.loop_handle.take() {
            if let Err(payload) = handle.join() {
                warn!(?payload, "Recorder loop thread panicked during stop");
            }
        }
        if let Some(handle) = session.audio_handle.take() {
            if let Err(payload) = handle.join() {
                warn!(?payload, "Recorder audio thread panicked during stop");
            }
        }

        let flushed_slices = {
            let mut st = session
                .pipeline
                .lock()
                .map_err(|_| RecorderError::Failed("pipeline mutex poisoned".to_string()))?;
            let end_ms = st.current_pts_ms;
            let SharedPipeline {
                ref mut window_mgr,
                ref mut buffer,
                ref mut clip_ids,
                ..
            } = *st;
            let res = match window_mgr.flush_all(buffer, end_ms) {
                Ok(list) => list
                    .into_iter()
                    .map(|(ready, slice)| {
                        let clip_id = clip_ids.remove(&ready.id).unwrap_or_else(new_clip_id);
                        (clip_id, ready, slice)
                    })
                    .collect::<Vec<_>>(),
                Err(err) => {
                    warn!("Failed to early-flush pending clips on stop: {err}");
                    Vec::new()
                }
            };
            session.pending_count.store(0, Ordering::Release);
            res
        };

        let flushed_clips = flushed_slices.len();
        let ctx = self.export_ctx(session);
        for (clip_id, ready, slice) in flushed_slices {
            spawn_export_task(&ctx, &session.exports, clip_id, ready, slice);
        }

        // Wait for all in-flight MP4 exports (including flushed clips) to finish writing & inserting into SQLite.
        let pending_tasks = {
            let mut guard = session
                .exports
                .lock()
                .map_err(|_| RecorderError::Failed("export list mutex poisoned".to_string()))?;
            std::mem::take(&mut *guard)
        };
        for task in pending_tasks {
            match task.handle.join() {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => warn!("Export task failed during stop: {err}"),
                Err(payload) => warn!(?payload, "Export task panicked during stop"),
            }
        }

        let _ = self.events_tx.send(PrisEvent::StateChanged {
            state: RecorderStateKind::Idle,
            active_game: None,
        });
        info!(flushed_clips, "Recorder stopped");

        Ok(StopRecorderResponse {
            stopped: true,
            flushed_clips,
        })
    }

    fn save_clip(&self, params: SaveClipParams) -> Result<SaveClipResponse, RecorderError> {
        let disk = self.get_disk_provider();
        let (clip_id, out_path, trigger_window, immediate_pair, export_ctx) = {
            let guard = self
                .session
                .lock()
                .map_err(|_| RecorderError::Failed("recorder mutex poisoned".to_string()))?;
            let session = guard.as_ref().ok_or_else(|| {
                RecorderError::NotReady("recorder is not running".to_string())
            })?;

            // Disk space guard before triggering clip window.
            if let Some(avail) = disk.available_bytes(&session.clip_folder) {
                let path_str = session.clip_folder.to_string_lossy().to_string();
                if avail < LOW_DISK_BLOCK_BYTES {
                    let _ = self.events_tx.send(PrisEvent::DiskLow {
                        available_bytes: avail,
                        path: path_str,
                    });
                    return Err(RecorderError::NotReady(format!(
                        "Insufficient disk space ({avail} bytes available)"
                    )));
                }
                if avail < LOW_DISK_WARN_BYTES {
                    let _ = self.events_tx.send(PrisEvent::DiskLow {
                        available_bytes: avail,
                        path: path_str,
                    });
                }
            }

            // Enforce clip cooldown for live sessions (bypassed for synthetic tests).
            if !session.synthetic {
                let cooldown_ms = self.clip_cooldown_ms.load(Ordering::Relaxed);
                if cooldown_ms > 0 {
                    let cooldown = Duration::from_millis(u64::from(cooldown_ms));
                    let mut last_guard = self
                        .last_clip_trigger
                        .lock()
                        .map_err(|_| RecorderError::Failed("cooldown mutex poisoned".to_string()))?;
                    let now = Instant::now();
                    if let Some(prev) = *last_guard {
                        if now.duration_since(prev) < cooldown {
                            return Err(RecorderError::NotReady(
                                "Clip cooldown active".to_string(),
                            ));
                        }
                    }
                    *last_guard = Some(now);
                }
            }

            let pre_roll_sec = params.pre_roll_sec.unwrap_or(session.default_pre_roll_sec);
            let post_roll_sec = params.post_roll_sec.unwrap_or(session.default_post_roll_sec);
            let pre_roll_ms = u64::from(pre_roll_sec).saturating_mul(1_000);
            let post_roll_ms = u64::from(post_roll_sec).saturating_mul(1_000);

            let clip_id = new_clip_id();
            let out_path = session.clip_folder.join(format!("{clip_id}.mp4"));
            let out_path_str = out_path.to_string_lossy().to_string();

            let mut st = session
                .pipeline
                .lock()
                .map_err(|_| RecorderError::Failed("pipeline mutex poisoned".to_string()))?;
            if let Some(started_at) = st.session_start {
                st.current_pts_ms = st.current_pts_ms.max(started_at.elapsed().as_millis() as u64);
            }
            let trigger_at_ms = st.current_pts_ms;
            let window = ClipWindow::new(trigger_at_ms, pre_roll_ms, post_roll_ms);

            let SharedPipeline {
                ref mut window_mgr,
                ref mut buffer,
                ref mut clip_ids,
                ..
            } = *st;

            let (win_id, immediate) = window_mgr
                .trigger(
                    buffer,
                    window,
                    out_path_str.clone(),
                    params.label.clone(),
                    trigger_at_ms,
                )
                .map_err(|e| RecorderError::Failed(format!("failed to trigger clip window: {e}")))?;

            if immediate.is_none() {
                clip_ids.insert(win_id, clip_id.clone());
                session
                    .pending_count
                    .store(window_mgr.pending_count(), Ordering::Release);
            }

            (clip_id, out_path_str, window, immediate, self.export_ctx(session))
        };

        // Always emit ClipPending first (both immediate and delayed)
        let _ = self.events_tx.send(PrisEvent::ClipPending {
            clip_id: clip_id.clone(),
            remaining_ms: trigger_window.post_roll_ms,
            pre_roll_ms: trigger_window.pre_roll_ms,
            post_roll_ms: trigger_window.post_roll_ms,
        });

        if let Some((ready, slice)) = immediate_pair {
            let record = run_export_and_persist(&export_ctx, clip_id.clone(), ready, slice)
                .map_err(|err| {
                    warn!(clip_id = %clip_id, "Immediate save_clip export failed: {err}");
                    RecorderError::Failed(err)
                })?;
            return Ok(SaveClipResponse {
                clip_id,
                status: "saved".to_string(),
                trigger_at_ms: trigger_window.trigger_at_ms as i64,
                pre_roll_ms: trigger_window.pre_roll_ms as i64,
                post_roll_ms: trigger_window.post_roll_ms as i64,
                file_path: Some(out_path),
                clip: Some(record),
            });
        }

        Ok(SaveClipResponse {
            clip_id,
            status: "pending".to_string(),
            trigger_at_ms: trigger_window.trigger_at_ms as i64,
            pre_roll_ms: trigger_window.pre_roll_ms as i64,
            post_roll_ms: trigger_window.post_roll_ms as i64,
            file_path: Some(out_path),
            clip: None,
        })
    }

    fn stats(&self) -> RecorderStatsResponse {
        let guard = match self.session.lock() {
            Ok(g) => g,
            Err(_) => return RecorderStatsResponse::default(),
        };
        match guard.as_ref() {
            Some(session) => session
                .pipeline
                .lock()
                .map(|p| p.stats())
                .unwrap_or_default(),
            None => RecorderStatsResponse::default(),
        }
    }

    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceDto>, RecorderError> {
        match list_audio_devices() {
            Ok(devs) => Ok(devs
                .into_iter()
                .map(|d| AudioDeviceDto {
                    id: d.id,
                    name: d.name,
                    is_input: d.is_input,
                    is_default: d.is_default,
                })
                .collect()),
            Err(err) => {
                debug!("WASAPI device enumeration unavailable: {err}");
                Ok(Vec::new())
            }
        }
    }

    fn list_process_sessions(&self) -> Result<Vec<AudioProcessSessionDto>, RecorderError> {
        match list_active_audio_sessions() {
            Ok(sessions) => Ok(sessions
                .into_iter()
                .map(|s| AudioProcessSessionDto {
                    pid: s.pid,
                    process_name: s.process_name,
                    display_name: s.display_name,
                    active: s.active,
                })
                .collect()),
            Err(err) => {
                debug!("WASAPI audio session enumeration unavailable: {err}");
                Ok(Vec::new())
            }
        }
    }
}

struct StartedPipeline {
    pipeline: Arc<Mutex<SharedPipeline>>,
    loop_handle: JoinHandle<()>,
    audio_handle: Option<JoinHandle<()>>,
    fps: u32,
    width: u32,
    height: u32,
}

fn choose_target_resolution(src_size: Option<(u32, u32)>) -> (u32, u32) {
    let Some((src_w, src_h)) = src_size else {
        return (1280, 720);
    };
    if src_w >= 1920 && src_h >= 1080 {
        (1920, 1080)
    } else {
        ((src_w & !1).max(320), (src_h & !1).max(180))
    }
}

struct LiveInitInfo {
    session_start: Instant,
    width: u32,
    height: u32,
    capture_mode_label: &'static str,
    src_size: Option<(u32, u32)>,
    scaler_path_label: &'static str,
    encoder_backend_label: String,
}

impl MediaRecorderController {
    fn start_live_pipeline(
        &self,
        settings: &pris_ipc::PrisSettings,
        params: &StartRecorderParams,
        buffer: PacketBuffer,
        running: &Arc<AtomicBool>,
        pending_count: &Arc<AtomicUsize>,
        exports: &Arc<Mutex<Vec<PendingExportTask>>>,
    ) -> Result<StartedPipeline, RecorderError> {
        let fps = settings.video_fps.max(15);
        let capture_mode = params.capture_mode_override.unwrap_or(settings.capture_mode);
        let target_hwnd = params.target_hwnd;
        let target_pid = params.target_pid;
        let capture_game_audio_only = settings.capture_game_audio_only;
        let audio_output_device_id = settings.audio_output_device_id.clone();
        let audio_input_device_id = settings.audio_input_device_id.clone();
        let active_game_label = params
            .game_name
            .clone()
            .unwrap_or_else(|| "Desktop".to_string());
        let bitrate_bps = settings.video_bitrate_kbps.saturating_mul(1_000);

        let pipeline = Arc::new(Mutex::new(SharedPipeline {
            buffer,
            window_mgr: ClipWindowManager::new(),
            clip_ids: HashMap::new(),
            current_pts_ms: 0,
            session_start: None,
            capture_fps: 0.0,
            encode_fps: 0.0,
            dropped_frames: 0,
            encoder_backend: "initializing".to_string(),
            active_game: Some(active_game_label),
            synthetic: false,
        }));

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<LiveInitInfo, RecorderError>>(1);

        let ctx = ExportContext {
            db: Arc::clone(&self.db),
            events_tx: self.events_tx.clone(),
            data_dir: self.default_data_dir.clone(),
            synthetic: false,
            fps,
            width: 1280,
            height: 720,
            game_id: params.game_id.clone(),
            game_name: params.game_name.clone(),
        };

        let run_flag = Arc::clone(running);
        let pending_ref = Arc::clone(pending_count);
        let pipe_ref = Arc::clone(&pipeline);
        let exports_ref = Arc::clone(exports);
        let events_tx = self.events_tx.clone();

        let loop_handle = thread::Builder::new()
            .name("pris-live-recorder".to_string())
            .spawn(move || {
                // Request 1 ms timer resolution on Windows so short sleeps stay responsive.
                let _timer_guard = HighResTimerGuard::default();

                enum LiveVideoSource {
                    Wgc(WgcCapture),
                    Dxgi(DxgiDupCapture),
                }

                impl LiveVideoSource {
                    fn mode_label(&self) -> &'static str {
                        match self {
                            Self::Wgc(_) => "WGC",
                            Self::Dxgi(_) => "DXGI Desktop Duplication",
                        }
                    }
                    fn content_size(&self) -> Option<(u32, u32)> {
                        match self {
                            Self::Wgc(s) => s.content_size(),
                            Self::Dxgi(s) => s.content_size(),
                        }
                    }
                    fn next_frame(
                        &mut self,
                    ) -> Result<Option<pris_media::video::VideoFrame>, MediaError> {
                        match self {
                            Self::Wgc(s) => s.next_frame(),
                            Self::Dxgi(s) => s.next_frame(),
                        }
                    }
                    fn stop(&mut self) {
                        match self {
                            Self::Wgc(s) => {
                                if let Err(err) = s.stop() {
                                    warn!("WGC capture stop error: {err}");
                                }
                            }
                            Self::Dxgi(s) => {
                                if let Err(err) = s.stop() {
                                    warn!("DXGI capture stop error: {err}");
                                }
                            }
                        }
                    }
                }

                // Initialize COM/WinRT capture, scaler, and encoder on THIS exact thread.
                let mut video_src = match capture_mode {
                    pris_ipc::CaptureModeKind::DxgiDuplication => {
                        let mut dxgi = DxgiDupCapture::new(CaptureTarget::PrimaryMonitor);
                        if let Err(err) = dxgi.start() {
                            let _ = ready_tx.send(Err(RecorderError::Failed(format!(
                                "DXGI capture failed: {err}"
                            ))));
                            return;
                        }
                        LiveVideoSource::Dxgi(dxgi)
                    }
                    _ => {
                        let window_attempt = target_hwnd.and_then(|hwnd| {
                            let mut wgc = WgcCapture::new(CaptureTarget::WindowHandle(hwnd));
                            match wgc.start() {
                                Ok(()) => Some(LiveVideoSource::Wgc(wgc)),
                                Err(err) => {
                                    warn!(
                                        hwnd,
                                        "WGC window capture failed to start ({err}); falling back to PrimaryMonitor"
                                    );
                                    None
                                }
                            }
                        });
                        if let Some(src) = window_attempt {
                            src
                        } else {
                            let mut wgc = WgcCapture::new(CaptureTarget::PrimaryMonitor);
                            match wgc.start() {
                                Ok(()) => LiveVideoSource::Wgc(wgc),
                                Err(wgc_err) => {
                                    warn!(
                                        "WGC capture failed to start ({wgc_err}); falling back to DXGI Desktop Duplication"
                                    );
                                    let mut dxgi = DxgiDupCapture::new(CaptureTarget::PrimaryMonitor);
                                    if let Err(dxgi_err) = dxgi.start() {
                                        let _ = ready_tx.send(Err(RecorderError::Failed(format!(
                                            "WGC ({wgc_err}) and DXGI ({dxgi_err}) capture both failed"
                                        ))));
                                        return;
                                    }
                                    LiveVideoSource::Dxgi(dxgi)
                                }
                            }
                        }
                    }
                };

                let src_size = video_src.content_size();
                let (width, height) = choose_target_resolution(src_size);

                let mut scaler = VideoScaler::new(width, height, PixelFormat::Nv12);
                if let Err(err) = scaler.start() {
                    warn!("VideoScaler D3D11 start failed ({err}); falling back to CPU");
                }
                let scaler_path_label = if scaler.using_gpu() {
                    "GPU D3D11"
                } else {
                    warn!("VideoScaler is using CPU fallback path (D3D11 VideoProcessor unavailable)");
                    "CPU"
                };

                let frame_dur_ms = (1_000 / fps).max(1);
                let mut cfr = match CfrStabilizer::new(fps) {
                    Ok(c) => c
                        .with_max_gap_frames(2)
                        .with_advance_grace_ms(u64::from(frame_dur_ms)),
                    Err(err) => {
                        video_src.stop();
                        if let Err(stop_err) = scaler.stop() {
                            warn!("VideoScaler stop error during init rollback: {stop_err}");
                        }
                        let _ = ready_tx.send(Err(RecorderError::Failed(format!(
                            "CfrStabilizer init failed: {err}"
                        ))));
                        return;
                    }
                };

                let mut video_encoder = MfVideoEncoder::new(VideoEncoderConfig {
                    width,
                    height,
                    fps,
                    bitrate_bps,
                    keyframe_interval_frames: fps,
                    codec: VideoCodec::H264,
                    prefer_hardware: true,
                });
                if let Err(err) = video_encoder.start() {
                    video_src.stop();
                    if let Err(stop_err) = scaler.stop() {
                        warn!("VideoScaler stop error during init rollback: {stop_err}");
                    }
                    let _ = ready_tx.send(Err(RecorderError::Failed(format!(
                        "Media Foundation video encoder failed to start: {err}"
                    ))));
                    return;
                }

                let encoder_backend_label = video_encoder
                    .selected_encoder()
                    .map(|i| format!("{:?} ({})", i.backend, i.friendly_name))
                    .unwrap_or_else(|| "mf".to_string());

                // Anchor session_start right after hardware init succeeds so initial PTS starts near 0.
                let session_start = Instant::now();
                match pipe_ref.lock() {
                    Ok(mut st) => {
                        st.session_start = Some(session_start);
                        st.encoder_backend = encoder_backend_label.clone();
                    }
                    Err(_) => {
                        video_src.stop();
                        let _ = scaler.stop();
                        let _ = video_encoder.stop();
                        let _ = ready_tx.send(Err(RecorderError::Failed(
                            "pipeline mutex poisoned during live init".to_string(),
                        )));
                        return;
                    }
                }

                let init_info = LiveInitInfo {
                    session_start,
                    width,
                    height,
                    capture_mode_label: video_src.mode_label(),
                    src_size,
                    scaler_path_label,
                    encoder_backend_label,
                };
                if ready_tx.send(Ok(init_info)).is_err() {
                    video_src.stop();
                    let _ = scaler.stop();
                    let _ = video_encoder.stop();
                    return;
                }

                let ctx = ExportContext {
                    width,
                    height,
                    ..ctx
                };

                let mut sps_pps_set = false;
                let mut last_stats_emit = Instant::now();
                let mut last_health_log = Instant::now();
                let mut captured_in_window: u64 = 0;
                let mut encoded_in_window: u64 = 0;
                let mut capture_errors: u64 = 0;
                let mut scaler_errors: u64 = 0;
                let mut encode_errors: u64 = 0;
                let mut capture_fps_cached: f32 = 0.0;
                let mut encode_fps_cached: f32 = 0.0;
                let mut prev_dropped_frames: u64 = 0;
                let mut high_drop_streak: u32 = 0;
                let mut last_overload_emit: Option<Instant> = None;

                while run_flag.load(Ordering::Relaxed) {
                    let now_ms = session_start.elapsed().as_millis() as u64;
                    let mut video_packets = Vec::new();

                    let paced_frames = match video_src.next_frame() {
                        Ok(Some(mut raw)) => {
                            captured_in_window += 1;
                            raw.pts_ms = session_start.elapsed().as_millis() as u64;
                            match scaler.process(&raw) {
                                Ok(nv12) => cfr.ingest(nv12),
                                Err(err) => {
                                    scaler_errors += 1;
                                    if scaler_errors <= 5 || scaler_errors.is_multiple_of(60) {
                                        warn!(scaler_errors, "VideoScaler failed on live frame: {err}");
                                    }
                                    cfr.advance_to(now_ms)
                                }
                            }
                        }
                        Ok(None) => cfr.advance_to(now_ms),
                        Err(err) => {
                            capture_errors += 1;
                            if capture_errors <= 5 || capture_errors.is_multiple_of(60) {
                                warn!(capture_errors, "Video capture error: {err}");
                            }
                            cfr.advance_to(now_ms)
                        }
                    };

                    for nv12 in paced_frames {
                        match video_encoder.encode_nv12(&nv12.data, nv12.pts_ms, frame_dur_ms) {
                            Ok(pkts) => {
                                encoded_in_window += pkts.len() as u64;
                                video_packets.extend(pkts);
                            }
                            Err(err) => {
                                encode_errors += 1;
                                if encode_errors <= 5 || encode_errors.is_multiple_of(60) {
                                    warn!(
                                        encode_errors,
                                        pts_ms = nv12.pts_ms,
                                        "video_encoder.encode_nv12 failed: {err}"
                                    );
                                }
                            }
                        }
                    }

                    let has_pending = pending_ref.load(Ordering::Acquire) > 0;
                    let need_stats = last_stats_emit.elapsed() >= Duration::from_secs(1);
                    let need_health = last_health_log.elapsed() >= Duration::from_secs(5);
                    let need_lock =
                        !video_packets.is_empty() || has_pending || need_stats || need_health;

                    let mut extracted = Vec::new();
                    let mut stats_event = None;
                    let mut overload_event = None;

                    if need_lock {
                        let cfr_stats = cfr.cfr_stats();
                        match pipe_ref.lock() {
                            Ok(mut st) => {
                                for vp in video_packets {
                                    if !sps_pps_set && vp.is_keyframe {
                                        let (sps, pps) = extract_sps_pps(&vp.data);
                                        match (sps, pps) {
                                            (Some(sps), Some(pps)) => {
                                                st.buffer.set_video_config(width, height, sps, pps);
                                                sps_pps_set = true;
                                            }
                                            _ => {
                                                warn!(
                                                    pts_ms = vp.pts_ms,
                                                    bytes = vp.data.len(),
                                                    "Live H.264 keyframe missing SPS/PPS NAL units"
                                                );
                                            }
                                        }
                                    }
                                    st.current_pts_ms =
                                        st.current_pts_ms.max(vp.pts_ms + vp.duration_ms as u64);
                                    if let Err(err) = st.buffer.push_video(vp) {
                                        warn!("Ring buffer push_video failed: {err}");
                                    }
                                }
                                st.current_pts_ms = st.current_pts_ms.max(now_ms);
                                st.dropped_frames = cfr_stats.dropped_frames;

                                if has_pending {
                                    let pts_now = st.current_pts_ms;
                                    let SharedPipeline {
                                        ref mut window_mgr,
                                        ref mut buffer,
                                        ref mut clip_ids,
                                        ..
                                    } = *st;
                                    match window_mgr.poll_and_extract(buffer, pts_now) {
                                        Ok(ready_list) => {
                                            for (ready, slice) in ready_list {
                                                let clip_id = clip_ids
                                                    .remove(&ready.id)
                                                    .unwrap_or_else(new_clip_id);
                                                extracted.push((clip_id, ready, slice));
                                            }
                                            pending_ref
                                                .store(window_mgr.pending_count(), Ordering::Release);
                                        }
                                        Err(err) => {
                                            warn!("Live poll_and_extract failed at {pts_now}ms: {err}");
                                        }
                                    }
                                }

                                if need_stats {
                                    let stats_elapsed = last_stats_emit.elapsed();
                                    let secs = stats_elapsed.as_secs_f32().max(0.001);
                                    capture_fps_cached = captured_in_window as f32 / secs;
                                    encode_fps_cached = encoded_in_window as f32 / secs;
                                    st.capture_fps = capture_fps_cached;
                                    st.encode_fps = encode_fps_cached;
                                    captured_in_window = 0;
                                    encoded_in_window = 0;
                                    last_stats_emit = Instant::now();
                                    stats_event = Some(PrisEvent::PipelineStats {
                                        capture_fps: st.capture_fps,
                                        encode_fps: st.encode_fps,
                                        dropped_frames: st.dropped_frames,
                                    });

                                    let dropped_delta =
                                        st.dropped_frames.saturating_sub(prev_dropped_frames);
                                    prev_dropped_frames = st.dropped_frames;
                                    if dropped_delta >= 15 {
                                        high_drop_streak = high_drop_streak.saturating_add(1);
                                    } else {
                                        high_drop_streak = 0;
                                    }
                                    if high_drop_streak >= 3
                                        && last_overload_emit
                                            .map(|t| t.elapsed() >= Duration::from_secs(30))
                                            .unwrap_or(true)
                                    {
                                        high_drop_streak = 0;
                                        last_overload_emit = Some(Instant::now());
                                        overload_event = Some(PrisEvent::GpuOverload {
                                            dropped_frames: st.dropped_frames,
                                            downgraded_preset: Some("reduced-bitrate".to_string()),
                                        });
                                    }
                                }

                                if need_health {
                                    last_health_log = Instant::now();
                                    info!(
                                        capture_fps = format_args!("{capture_fps_cached:.1}"),
                                        encode_fps = format_args!("{encode_fps_cached:.1}"),
                                        dropped_frames = cfr_stats.dropped_frames,
                                        duplicate_frames = cfr_stats.duplicate_frames,
                                        encode_errors,
                                        buffered_ms = st.buffer.buffered_ms(),
                                        gops = st.buffer.gop_count(),
                                        "Live recorder health summary"
                                    );
                                }
                            }
                            Err(_) => {
                                warn!("Live pipeline mutex poisoned in recorder loop");
                            }
                        }
                    }

                    if let Some(ev) = stats_event {
                        let _ = events_tx.send(ev);
                    }
                    if let Some(ev) = overload_event {
                        warn!("GPU/encoder overload detected; emitting GpuOverload event");
                        let _ = events_tx.send(ev);
                    }
                    for (clip_id, ready, slice) in extracted {
                        spawn_export_task(&ctx, &exports_ref, clip_id, ready, slice);
                    }
                    if need_stats || has_pending {
                        prune_finished_exports(&exports_ref);
                    }
                    thread::sleep(Duration::from_millis(2));
                }

                // Flush any remaining encoded frames cleanly before tearing down video nodes.
                match video_encoder.flush() {
                    Ok(flushed) => {
                        if !flushed.is_empty() {
                            match pipe_ref.lock() {
                                Ok(mut st) => {
                                    for vp in flushed {
                                        if !sps_pps_set && vp.is_keyframe {
                                            let (sps, pps) = extract_sps_pps(&vp.data);
                                            match (sps, pps) {
                                                (Some(sps), Some(pps)) => {
                                                    st.buffer
                                                        .set_video_config(width, height, sps, pps);
                                                    sps_pps_set = true;
                                                }
                                                _ => {
                                                    warn!(
                                                        pts_ms = vp.pts_ms,
                                                        bytes = vp.data.len(),
                                                        "Flushed H.264 keyframe missing SPS/PPS NAL units"
                                                    );
                                                }
                                            }
                                        }
                                        st.current_pts_ms = st
                                            .current_pts_ms
                                            .max(vp.pts_ms + vp.duration_ms as u64);
                                        if let Err(err) = st.buffer.push_video(vp) {
                                            warn!("Ring buffer push_video failed during flush: {err}");
                                        }
                                    }
                                }
                                Err(_) => {
                                    warn!("Live pipeline mutex poisoned while flushing video packets");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!("video_encoder.flush failed: {err}");
                    }
                }

                video_src.stop();
                if let Err(err) = scaler.stop() {
                    warn!("VideoScaler stop error: {err}");
                }
                if let Err(err) = video_encoder.stop() {
                    warn!("MfVideoEncoder stop error: {err}");
                }
            })
            .map_err(|e| RecorderError::Failed(format!("failed to spawn live loop: {e}")))?;

        let init_info = match ready_rx.recv() {
            Ok(Ok(info)) => info,
            Ok(Err(err)) => {
                running.store(false, Ordering::SeqCst);
                if let Err(payload) = loop_handle.join() {
                    warn!(?payload, "pris-live-recorder panicked during failed init");
                }
                return Err(err);
            }
            Err(_) => {
                running.store(false, Ordering::SeqCst);
                if let Err(payload) = loop_handle.join() {
                    warn!(?payload, "pris-live-recorder panicked before signaling init");
                }
                return Err(RecorderError::Failed(
                    "live recorder thread exited before completing initialization".to_string(),
                ));
            }
        };

        // Start audio capture and MF audio encoders strictly inside the pris-live-audio thread
        // so COM/MF init, encode, and teardown share identical thread affinity.
        // Track IDs: 1 = Mixed Audio (default-enabled when both loopback + mic are active),
        //            2 = System Loopback, 3 = Microphone.
        const MIX_CHUNK_SAMPLES: usize = (AAC_FRAME_SAMPLES as usize) * (AUDIO_CHANNELS as usize);
        const MAX_MIX_STALL_SAMPLES: usize = MIX_CHUNK_SAMPLES * 8;

        struct AudioInitInfo {
            has_mixed: bool,
            mixed_asc: Vec<u8>,
            has_loopback: bool,
            used_proc_loopback: bool,
            loopback_asc: Vec<u8>,
            has_mic: bool,
            mic_asc: Vec<u8>,
        }

        let audio_run_flag = Arc::clone(running);
        let audio_pipe_ref = Arc::clone(&pipeline);
        let audio_session_start = init_info.session_start;
        let audio_game_gain = Arc::clone(&self.game_gain_pct);
        let audio_mic_gain = Arc::clone(&self.mic_gain_pct);
        let audio_noise_gate_enabled = Arc::clone(&self.mic_noise_gate_enabled);
        let audio_noise_gate_threshold_db = Arc::clone(&self.mic_noise_gate_threshold_db);
        let (audio_init_tx, audio_init_rx) = std::sync::mpsc::sync_channel::<AudioInitInfo>(1);

        let audio_thread = match thread::Builder::new()
            .name("pris-live-audio".to_string())
            .spawn(move || {
                enum LoopbackCapture {
                    Process(WasapiProcessLoopbackSource),
                    Device(WasapiDeviceSource),
                }

                impl LoopbackCapture {
                    fn drain_frames(&self) -> Vec<pris_media::audio::AudioFrame> {
                        match self {
                            Self::Process(s) => s.drain_frames(),
                            Self::Device(s) => s.drain_frames(),
                        }
                    }
                    fn stop(&mut self) -> Result<(), MediaError> {
                        match self {
                            Self::Process(s) => s.stop(),
                            Self::Device(s) => s.stop(),
                        }
                    }
                }

                let audio_fmt = AudioFormat::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS);
                let mut loopback_enc = MfAudioEncoder::new(AudioEncoderConfig::default());
                let (mut loopback_opt, used_proc_loopback) = if capture_game_audio_only {
                    if let Some(pid) = target_pid {
                        let mut proc_src = WasapiProcessLoopbackSource::new(2, pid, audio_fmt)
                            .with_clock(audio_session_start);
                        match proc_src.start() {
                            Ok(()) => (Some(LoopbackCapture::Process(proc_src)), true),
                            Err(err) => {
                                warn!(
                                    pid,
                                    "WASAPI process loopback failed to start ({err}); falling back to system loopback"
                                );
                                let mut dev_src = WasapiDeviceSource::new_system_loopback(
                                    2,
                                    audio_output_device_id.clone(),
                                    audio_fmt,
                                )
                                .with_clock(audio_session_start);
                                match dev_src.start() {
                                    Ok(()) => (Some(LoopbackCapture::Device(dev_src)), false),
                                    Err(dev_err) => {
                                        warn!("WASAPI system loopback failed to start: {dev_err}");
                                        (None, false)
                                    }
                                }
                            }
                        }
                    } else {
                        let mut dev_src = WasapiDeviceSource::new_system_loopback(
                            2,
                            audio_output_device_id.clone(),
                            audio_fmt,
                        )
                        .with_clock(audio_session_start);
                        match dev_src.start() {
                            Ok(()) => (Some(LoopbackCapture::Device(dev_src)), false),
                            Err(err) => {
                                warn!("WASAPI system loopback failed to start: {err}");
                                (None, false)
                            }
                        }
                    }
                } else {
                    let mut dev_src = WasapiDeviceSource::new_system_loopback(
                        2,
                        audio_output_device_id.clone(),
                        audio_fmt,
                    )
                    .with_clock(audio_session_start);
                    match dev_src.start() {
                        Ok(()) => (Some(LoopbackCapture::Device(dev_src)), false),
                        Err(err) => {
                            warn!("WASAPI system loopback failed to start: {err}");
                            (None, false)
                        }
                    }
                };

                let has_loopback = if loopback_opt.is_some() {
                    match loopback_enc.start() {
                        Ok(()) => true,
                        Err(err) => {
                            warn!("MF loopback audio encoder failed to start: {err}");
                            if let Some(ref mut src) = loopback_opt {
                                let _ = src.stop();
                            }
                            loopback_opt = None;
                            false
                        }
                    }
                } else {
                    false
                };

                let mut mic = WasapiDeviceSource::new_microphone(
                    3,
                    audio_input_device_id.clone(),
                    audio_fmt,
                )
                .with_clock(audio_session_start);
                let mut mic_enc = MfAudioEncoder::new(AudioEncoderConfig::default());
                let has_mic = match mic.start() {
                    Ok(()) => match mic_enc.start() {
                        Ok(()) => true,
                        Err(err) => {
                            warn!("MF microphone audio encoder failed to start: {err}");
                            let _ = mic.stop();
                            false
                        }
                    },
                    Err(err) => {
                        warn!("WASAPI microphone failed to start: {err}");
                        false
                    }
                };

                let mut mix_enc = MfAudioEncoder::new(AudioEncoderConfig::default());
                let has_mixed = if has_loopback && has_mic {
                    match mix_enc.start() {
                        Ok(()) => true,
                        Err(err) => {
                            warn!("MF mixed audio encoder failed to start: {err}");
                            false
                        }
                    }
                } else {
                    false
                };

                let _ = audio_init_tx.send(AudioInitInfo {
                    has_mixed,
                    mixed_asc: if has_mixed {
                        mix_enc.audio_specific_config().to_vec()
                    } else {
                        Vec::new()
                    },
                    has_loopback,
                    used_proc_loopback,
                    loopback_asc: if has_loopback {
                        loopback_enc.audio_specific_config().to_vec()
                    } else {
                        Vec::new()
                    },
                    has_mic,
                    mic_asc: if has_mic {
                        mic_enc.audio_specific_config().to_vec()
                    } else {
                        Vec::new()
                    },
                });

                if !has_loopback && !has_mic {
                    return;
                }

                let mut last_audio_health = Instant::now();
                let mut loopback_peak: i32 = 0;
                let mut mic_peak: i32 = 0;
                let mut mix_loopback_q: VecDeque<i16> = VecDeque::new();
                let mut mix_mic_q: VecDeque<i16> = VecDeque::new();
                let mut mix_samples_emitted: u64 = 0;
                let mut mic_noise_gate = pris_media::audio::mixer::NoiseGate::new(
                    AUDIO_SAMPLE_RATE,
                    AUDIO_CHANNELS,
                    audio_noise_gate_threshold_db.load(Ordering::Relaxed),
                );

                while audio_run_flag.load(Ordering::Relaxed) {
                    let mut audio_packets = Vec::new();
                    let cur_game_gain = audio_game_gain.load(Ordering::Relaxed);
                    let cur_mic_gain = audio_mic_gain.load(Ordering::Relaxed);
                    let cur_noise_gate_enabled = audio_noise_gate_enabled.load(Ordering::Relaxed);
                    let cur_noise_gate_threshold_db =
                        audio_noise_gate_threshold_db.load(Ordering::Relaxed);
                    if has_loopback {
                        if let Some(ref loopback) = loopback_opt {
                            for frame in loopback.drain_frames() {
                                let gained = apply_gain_i16(&frame.samples_i16, cur_game_gain);
                                for &s in &gained {
                                    loopback_peak = loopback_peak.max((s as i32).abs());
                                }
                                if has_mixed {
                                    mix_loopback_q.extend(&gained);
                                }
                                match loopback_enc.encode_pcm_i16(2, &gained, frame.pts_ms) {
                                    Ok(pkts) => audio_packets.extend(pkts),
                                    Err(err) => {
                                        warn!("Loopback encode_pcm_i16 failed: {err}");
                                    }
                                }
                            }
                        }
                    }
                    if has_mic {
                        for frame in mic.drain_frames() {
                            let gated_owned;
                            let mic_samples: &[i16] = if cur_noise_gate_enabled {
                                mic_noise_gate.set_threshold_db(cur_noise_gate_threshold_db);
                                gated_owned = mic_noise_gate.process_i16(&frame.samples_i16);
                                &gated_owned
                            } else {
                                &frame.samples_i16
                            };
                            let gained = apply_gain_i16(mic_samples, cur_mic_gain);
                            for &s in &gained {
                                mic_peak = mic_peak.max((s as i32).abs());
                            }
                            if has_mixed {
                                mix_mic_q.extend(&gained);
                            }
                            match mic_enc.encode_pcm_i16(3, &gained, frame.pts_ms) {
                                Ok(pkts) => audio_packets.extend(pkts),
                                Err(err) => {
                                    warn!("Microphone encode_pcm_i16 failed: {err}");
                                }
                            }
                        }
                    }
                    if has_mixed {
                        let mut mixed = Vec::with_capacity(MIX_CHUNK_SAMPLES);
                        loop {
                            let both_ready = mix_loopback_q.len() >= MIX_CHUNK_SAMPLES
                                && mix_mic_q.len() >= MIX_CHUNK_SAMPLES;
                            let loopback_stalled = mix_loopback_q.len() >= MAX_MIX_STALL_SAMPLES;
                            let mic_stalled = mix_mic_q.len() >= MAX_MIX_STALL_SAMPLES;
                            if !both_ready && !loopback_stalled && !mic_stalled {
                                break;
                            }
                            mixed.clear();
                            for _ in 0..MIX_CHUNK_SAMPLES {
                                let a = mix_loopback_q.pop_front().unwrap_or(0) as i32;
                                let b = mix_mic_q.pop_front().unwrap_or(0) as i32;
                                mixed.push((a + b).clamp(i16::MIN as i32, i16::MAX as i32) as i16);
                            }
                            let mix_pts_ms =
                                (mix_samples_emitted * 1_000) / u64::from(AUDIO_SAMPLE_RATE);
                            match mix_enc.encode_pcm_i16(1, &mixed, mix_pts_ms) {
                                Ok(pkts) => audio_packets.extend(pkts),
                                Err(err) => {
                                    warn!("Mixed audio encode_pcm_i16 failed: {err}");
                                }
                            }
                            mix_samples_emitted += AAC_FRAME_SAMPLES;
                        }
                    }
                    if !audio_packets.is_empty() {
                        match audio_pipe_ref.lock() {
                            Ok(mut st) => {
                                for ap in audio_packets {
                                    if let Err(err) = st.buffer.push_audio(ap) {
                                        warn!("Ring buffer push_audio failed: {err}");
                                    }
                                }
                            }
                            Err(_) => {
                                warn!("Live pipeline mutex poisoned in audio thread");
                            }
                        }
                    }
                    if last_audio_health.elapsed() >= Duration::from_secs(5) {
                        info!(loopback_peak, mic_peak, "Audio capture health");
                        loopback_peak = 0;
                        mic_peak = 0;
                        last_audio_health = Instant::now();
                    }
                    thread::sleep(Duration::from_millis(10));
                }

                if has_mixed {
                    let rem = mix_loopback_q.len().max(mix_mic_q.len());
                    if rem > 0 {
                        let padded = rem.div_ceil(AUDIO_CHANNELS as usize) * AUDIO_CHANNELS as usize;
                        let mut tail = Vec::with_capacity(padded);
                        for _ in 0..padded {
                            let a = mix_loopback_q.pop_front().unwrap_or(0) as i32;
                            let b = mix_mic_q.pop_front().unwrap_or(0) as i32;
                            tail.push((a + b).clamp(i16::MIN as i32, i16::MAX as i32) as i16);
                        }
                        let mix_pts_ms =
                            (mix_samples_emitted * 1_000) / u64::from(AUDIO_SAMPLE_RATE);
                        if let Ok(pkts) = mix_enc.encode_pcm_i16(1, &tail, mix_pts_ms) {
                            if !pkts.is_empty() {
                                if let Ok(mut st) = audio_pipe_ref.lock() {
                                    for ap in pkts {
                                        if let Err(err) = st.buffer.push_audio(ap) {
                                            warn!("Ring buffer push_audio failed during mixed tail: {err}");
                                        }
                                    }
                                }
                            }
                        }
                    }
                    match mix_enc.flush(1) {
                        Ok(pkts) => {
                            if !pkts.is_empty() {
                                match audio_pipe_ref.lock() {
                                    Ok(mut st) => {
                                        for ap in pkts {
                                            if let Err(err) = st.buffer.push_audio(ap) {
                                                warn!("Ring buffer push_audio failed during mixed flush: {err}");
                                            }
                                        }
                                    }
                                    Err(_) => warn!("Live pipeline mutex poisoned during mixed flush"),
                                }
                            }
                        }
                        Err(err) => warn!("Mixed audio encoder flush failed: {err}"),
                    }
                    if let Err(err) = mix_enc.stop() {
                        warn!("MF mixed audio encoder stop error: {err}");
                    }
                }
                if has_loopback {
                    match loopback_enc.flush(2) {
                        Ok(pkts) => {
                            if !pkts.is_empty() {
                                match audio_pipe_ref.lock() {
                                    Ok(mut st) => {
                                        for ap in pkts {
                                            if let Err(err) = st.buffer.push_audio(ap) {
                                                warn!("Ring buffer push_audio failed during loopback flush: {err}");
                                            }
                                        }
                                    }
                                    Err(_) => warn!("Live pipeline mutex poisoned during loopback flush"),
                                }
                            }
                        }
                        Err(err) => warn!("Loopback encoder flush failed: {err}"),
                    }
                    if let Some(ref mut loopback) = loopback_opt {
                        if let Err(err) = loopback.stop() {
                            let kind = if used_proc_loopback {
                                "process loopback"
                            } else {
                                "system loopback"
                            };
                            warn!("WASAPI {kind} stop error: {err}");
                        }
                    }
                    if let Err(err) = loopback_enc.stop() {
                        warn!("MF loopback encoder stop error: {err}");
                    }
                }
                if has_mic {
                    match mic_enc.flush(3) {
                        Ok(pkts) => {
                            if !pkts.is_empty() {
                                match audio_pipe_ref.lock() {
                                    Ok(mut st) => {
                                        for ap in pkts {
                                            if let Err(err) = st.buffer.push_audio(ap) {
                                                warn!("Ring buffer push_audio failed during mic flush: {err}");
                                            }
                                        }
                                    }
                                    Err(_) => warn!("Live pipeline mutex poisoned during mic flush"),
                                }
                            }
                        }
                        Err(err) => warn!("Microphone encoder flush failed: {err}"),
                    }
                    if let Err(err) = mic.stop() {
                        warn!("WASAPI microphone stop error: {err}");
                    }
                    if let Err(err) = mic_enc.stop() {
                        warn!("MF microphone encoder stop error: {err}");
                    }
                }
            }) {
            Ok(h) => Some(h),
            Err(err) => {
                running.store(false, Ordering::SeqCst);
                if let Err(payload) = loop_handle.join() {
                    warn!(?payload, "pris-live-recorder panicked during audio spawn rollback");
                }
                return Err(RecorderError::Failed(format!(
                    "failed to spawn live audio thread: {err}"
                )));
            }
        };

        let audio_init = match audio_init_rx.recv() {
            Ok(info) => info,
            Err(_) => {
                warn!("pris-live-audio exited before completing initialization");
                AudioInitInfo {
                    has_mixed: false,
                    mixed_asc: Vec::new(),
                    has_loopback: false,
                    used_proc_loopback: false,
                    loopback_asc: Vec::new(),
                    has_mic: false,
                    mic_asc: Vec::new(),
                }
            }
        };

        let mut active_tracks: Vec<&'static str> = Vec::new();
        if audio_init.has_mixed || audio_init.has_loopback || audio_init.has_mic {
            match pipeline.lock() {
                Ok(mut st) => {
                    if audio_init.has_mixed {
                        st.buffer.register_audio_track(
                            1,
                            "Mixed Audio",
                            AUDIO_SAMPLE_RATE,
                            AUDIO_CHANNELS,
                            AudioCodec::Aac,
                            audio_init.mixed_asc,
                        );
                        active_tracks.push("Mixed Audio (track 1, default)");
                    }
                    if audio_init.has_loopback {
                        let track_label = if audio_init.used_proc_loopback {
                            "Game Audio"
                        } else {
                            "System Loopback"
                        };
                        st.buffer.register_audio_track(
                            2,
                            track_label,
                            AUDIO_SAMPLE_RATE,
                            AUDIO_CHANNELS,
                            AudioCodec::Aac,
                            audio_init.loopback_asc,
                        );
                        active_tracks.push(if audio_init.used_proc_loopback {
                            "Game Audio (track 2, process loopback)"
                        } else {
                            "System Loopback (track 2)"
                        });
                    }
                    if audio_init.has_mic {
                        st.buffer.register_audio_track(
                            3,
                            "Microphone",
                            AUDIO_SAMPLE_RATE,
                            AUDIO_CHANNELS,
                            AudioCodec::Aac,
                            audio_init.mic_asc,
                        );
                        active_tracks.push("Microphone (track 3)");
                    }
                }
                Err(_) => {
                    warn!("Live pipeline mutex poisoned while registering audio tracks");
                }
            }
        }

        info!(
            capture_mode = init_info.capture_mode_label,
            source_resolution = ?init_info.src_size,
            target_width = init_info.width,
            target_height = init_info.height,
            target_fps = fps,
            scaler_path = init_info.scaler_path_label,
            encoder = %init_info.encoder_backend_label,
            audio_tracks = ?active_tracks,
            "Live recording pipeline initialized"
        );

        let audio_handle = if audio_init.has_loopback || audio_init.has_mic {
            audio_thread
        } else {
            if let Some(h) = audio_thread {
                let _ = h.join();
            }
            None
        };

        Ok(StartedPipeline {
            pipeline,
            loop_handle,
            audio_handle,
            fps,
            width: init_info.width,
            height: init_info.height,
        })
    }
}

impl Drop for MediaRecorderController {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub(crate) fn new_clip_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut rand_bytes = [0u8; 4];
    rand::rngs::OsRng.fill_bytes(&mut rand_bytes);
    let suffix = u32::from_be_bytes(rand_bytes);
    format!("clip-{ms}-{suffix:08x}")
}

fn build_clip_record(
    ctx: &ExportContext,
    clip_id: String,
    ready: &ReadyClip,
    slice: &ClipSlice,
    summary: &WriteSummary,
) -> ClipRecord {
    let title = ready.label.clone().unwrap_or_else(|| {
        if let Some(ref name) = ctx.game_name {
            if !name.trim().is_empty() {
                return format!("{} — {}", name, Utc::now().format("%Y-%m-%d %H:%M"));
            }
        }
        format!("Clip {clip_id}")
    });
    let audio_tracks_meta: Vec<serde_json::Value> = slice
        .audio_tracks
        .iter()
        .map(|t| {
            serde_json::json!({
                "trackId": t.track_id,
                "name": t.name,
                "sampleRate": t.sample_rate,
                "channels": t.channels,
                "codec": "aac",
                "packetCount": t.packets.len(),
            })
        })
        .collect();
    let audio_tracks_json =
        serde_json::to_string(&audio_tracks_meta).unwrap_or_else(|_| "[]".to_string());
    let size_bytes = std::fs::metadata(Path::new(&summary.output_path))
        .map(|m| m.len() as i64)
        .unwrap_or(summary.bytes_written as i64);

    ClipRecord {
        id: clip_id,
        title,
        file_path: summary.output_path.clone(),
        game_id: ctx.game_id.clone(),
        session_id: None,
        duration_ms: summary.duration_ms as i64,
        trigger_at_ms: ready.window.trigger_at_ms as i64,
        pre_roll_ms: ready.window.pre_roll_ms as i64,
        post_roll_ms: ready.window.post_roll_ms as i64,
        created_at: Utc::now().to_rfc3339(),
        width: if slice.width > 0 { slice.width } else { ctx.width },
        height: if slice.height > 0 { slice.height } else { ctx.height },
        fps: ctx.fps,
        codec: "h264".to_string(),
        size_bytes,
        thumbnail_path: None,
        storyboard_path: None,
        audio_tracks_json,
        deleted_at: None,
    }
}

fn run_export_and_persist(
    ctx: &ExportContext,
    clip_id: String,
    ready: ReadyClip,
    slice: ClipSlice,
) -> Result<ClipRecord, String> {
    let summary = pris_media::mux::write_mp4(&slice, &ready.output_path)
        .map_err(|e| format!("MP4 export failed: {e}"))?;

    let record = build_clip_record(ctx, clip_id, &ready, &slice, &summary);
    ctx.db
        .insert_clip(&record)
        .map_err(|e| format!("failed to insert clip record into SQLite: {e}"))?;

    let _ = ctx.events_tx.send(PrisEvent::ClipSaved {
        clip_id: record.id.clone(),
        title: record.title.clone(),
        file_path: record.file_path.clone(),
        duration_ms: summary.duration_ms,
    });

    info!(
        clip_id = %record.id,
        path = %record.file_path,
        duration_ms = summary.duration_ms,
        audio_tracks = summary.audio_tracks,
        "Clip saved"
    );

    // Best-effort detached thumbnail generation so new clips display thumbnails immediately.
    let thumb_db = Arc::clone(&ctx.db);
    let thumb_clip_id = record.id.clone();
    let thumb_mp4 = PathBuf::from(&record.file_path);
    let thumb_out = ctx
        .data_dir
        .join("cache")
        .join("thumbs")
        .join(format!("{}-v2.jpg", record.id));
    if let Err(err) = thread::Builder::new()
        .name("pris-thumb-gen".to_string())
        .spawn(move || {
            if let Some(parent) = thumb_out.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match pris_media::mux::thumbnail::generate_thumbnail_jpeg(
                &thumb_mp4,
                &thumb_out,
                None,
                480,
            ) {
                Ok(saved_path) => {
                    let saved_str = saved_path.to_string_lossy().to_string();
                    if let Err(db_err) =
                        thumb_db.update_clip_media_paths(&thumb_clip_id, Some(&saved_str), None)
                    {
                        debug!(
                            clip_id = %thumb_clip_id,
                            "Failed to store generated thumbnail path: {db_err}"
                        );
                    }
                }
                Err(err) => {
                    debug!(
                        clip_id = %thumb_clip_id,
                        "Best-effort thumbnail generation skipped/failed: {err}"
                    );
                }
            }
        })
    {
        debug!("Failed to spawn thumbnail generation thread: {err}");
    }

    Ok(record)
}

fn spawn_export_task(
    ctx: &ExportContext,
    exports: &Arc<Mutex<Vec<PendingExportTask>>>,
    clip_id: String,
    ready: ReadyClip,
    slice: ClipSlice,
) {
    let ctx_clone = ExportContext {
        db: Arc::clone(&ctx.db),
        events_tx: ctx.events_tx.clone(),
        data_dir: ctx.data_dir.clone(),
        synthetic: ctx.synthetic,
        fps: ctx.fps,
        width: ctx.width,
        height: ctx.height,
        game_id: ctx.game_id.clone(),
        game_name: ctx.game_name.clone(),
    };
    let handle = thread::Builder::new()
        .name("pris-clip-persist".to_string())
        .spawn(move || run_export_and_persist(&ctx_clone, clip_id, ready, slice));

    match handle {
        Ok(h) => match exports.lock() {
            Ok(mut guard) => {
                guard.push(PendingExportTask { handle: h });
            }
            Err(_) => {
                warn!("Exports list mutex poisoned while tracking spawned clip export task");
            }
        },
        Err(err) => warn!("Failed to spawn clip export persistence thread: {err}"),
    }
}

fn prune_finished_exports(exports: &Arc<Mutex<Vec<PendingExportTask>>>) {
    let finished = {
        let mut guard = match exports.lock() {
            Ok(g) => g,
            Err(_) => {
                warn!("Exports list mutex poisoned while pruning finished export tasks");
                return;
            }
        };
        let mut done = Vec::new();
        let mut keep = Vec::new();
        for task in guard.drain(..) {
            if task.handle.is_finished() {
                done.push(task);
            } else {
                keep.push(task);
            }
        }
        *guard = keep;
        done
    };
    for task in finished {
        match task.handle.join() {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => warn!("Async clip export failed: {err}"),
            Err(payload) => warn!(?payload, "Async clip export thread panicked"),
        }
    }
}
