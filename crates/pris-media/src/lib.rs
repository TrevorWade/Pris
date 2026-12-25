pub mod audio;
pub mod buffer;
pub mod encode;
pub mod mux;
pub mod video;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Anti-cheat-safe capture modes supported by Pris.
/// No DLL injection or graphics-API hooking modes exist by design.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum CaptureMode {
    #[default]
    Wgc,
    DxgiDuplication,
    Window,
    Screen,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum BufferBackend {
    #[default]
    Memory,
    Mmap,
    Disk,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NodeStats {
    pub input_fps: f32,
    pub output_fps: f32,
    pub dropped_frames: u64,
    pub queue_depth: usize,
}

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("Pipeline node not implemented yet in Phase 0: {0}")]
    NotImplemented(&'static str),
    #[error("Invalid capture window: {0}")]
    InvalidWindow(String),
    #[error("Media pipeline error: {0}")]
    Other(String),
}

/// Represents a trigger window `[trigger_at_ms - pre_roll_ms, trigger_at_ms + post_roll_ms]`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClipWindow {
    pub trigger_at_ms: u64,
    pub pre_roll_ms: u64,
    pub post_roll_ms: u64,
}

impl ClipWindow {
    pub fn new(trigger_at_ms: u64, pre_roll_ms: u64, post_roll_ms: u64) -> Self {
        Self {
            trigger_at_ms,
            pre_roll_ms,
            post_roll_ms,
        }
    }

    pub fn start_ms(&self) -> u64 {
        self.trigger_at_ms.saturating_sub(self.pre_roll_ms)
    }

    pub fn end_ms(&self) -> u64 {
        self.trigger_at_ms.saturating_add(self.post_roll_ms)
    }

    pub fn duration_ms(&self) -> u64 {
        self.end_ms().saturating_sub(self.start_ms())
    }

    pub fn is_immediate(&self) -> bool {
        self.post_roll_ms == 0
    }
}

pub trait PipelineNode: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn start(&mut self) -> Result<(), MediaError>;
    fn stop(&mut self) -> Result<(), MediaError>;
    fn stats(&self) -> NodeStats;
}

pub trait VideoSource: PipelineNode {
    fn capture_mode(&self) -> CaptureMode;
}

pub trait AudioSource: PipelineNode {}
pub trait VideoProcessor: PipelineNode {}
pub trait AudioMixer: PipelineNode {}
pub trait Encoder: PipelineNode {}

pub trait RingBuffer: PipelineNode {
    fn backend(&self) -> BufferBackend;
    fn capacity_ms(&self) -> u64;
    fn buffered_ms(&self) -> u64;
}

pub trait ClipExporter: Send + Sync {
    fn export(&self, window: ClipWindow, output_path: &str) -> Result<(), MediaError>;
}

pub trait SessionWriter: PipelineNode {
    fn add_bookmark(&mut self, timestamp_ms: u64, label: &str) -> Result<(), MediaError>;
}

/// RAII guard requesting 1 ms multimedia timer resolution on Windows (`timeBeginPeriod(1)`).
/// Prevents `std::thread::sleep(Duration::from_millis(2))` from sleeping ~15.625 ms on Windows.
/// No-op on non-Windows targets.
pub struct HighResTimerGuard {
    #[cfg(windows)]
    period_ms: u32,
}

impl HighResTimerGuard {
    pub fn new(period_ms: u32) -> Self {
        let clamped = period_ms.max(1);
        #[cfg(windows)]
        unsafe {
            windows::Win32::Media::timeBeginPeriod(clamped);
        }
        Self {
            #[cfg(windows)]
            period_ms: clamped,
        }
    }
}

impl Default for HighResTimerGuard {
    fn default() -> Self {
        Self::new(1)
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows::Win32::Media::timeEndPeriod(self.period_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_window_immediate_and_clamped() {
        let w = ClipWindow::new(10_000, 30_000, 0);
        assert_eq!(w.start_ms(), 0);
        assert_eq!(w.end_ms(), 10_000);
        assert_eq!(w.duration_ms(), 10_000);
        assert!(w.is_immediate());
    }

    #[test]
    fn clip_window_with_post_roll() {
        let w = ClipWindow::new(60_000, 15_000, 10_000);
        assert_eq!(w.start_ms(), 45_000);
        assert_eq!(w.end_ms(), 70_000);
        assert_eq!(w.duration_ms(), 25_000);
        assert!(!w.is_immediate());
    }
}
