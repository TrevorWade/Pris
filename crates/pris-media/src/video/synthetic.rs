//! Deterministic synthetic video frame generator for headless automated tests.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{CaptureMode, MediaError, NodeStats, PipelineNode, VideoSource};

use super::processor::bgra_to_nv12;
use super::{PixelFormat, VideoFrame, VideoFrameCapture};

/// Configuration for [`SyntheticVideoSource`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyntheticVideoConfig {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub format: PixelFormat,
    pub start_pts_ms: u64,
    /// Optional hard limit on generated frames. `None` generates indefinitely.
    pub max_frames: Option<u64>,
}

impl Default for SyntheticVideoConfig {
    fn default() -> Self {
        Self {
            id: "video-synthetic".to_string(),
            name: "Synthetic Video Source".to_string(),
            width: 320,
            height: 180,
            fps: 30,
            format: PixelFormat::Bgra8,
            start_pts_ms: 0,
            max_frames: None,
        }
    }
}

/// Generates deterministic moving BGRA8 or NV12 test frames at configurable
/// resolution and FPS with zero GPU or display dependency.
pub struct SyntheticVideoSource {
    config: SyntheticVideoConfig,
    running: bool,
    frame_index: u64,
    stats: NodeStats,
}

impl SyntheticVideoSource {
    pub fn new(config: SyntheticVideoConfig) -> Self {
        Self {
            config,
            running: false,
            frame_index: 0,
            stats: NodeStats::default(),
        }
    }

    /// Convenience constructor with default ID/name and unlimited frames.
    pub fn with_params(width: u32, height: u32, fps: u32, format: PixelFormat) -> Self {
        Self::new(SyntheticVideoConfig {
            width,
            height,
            fps,
            format,
            ..SyntheticVideoConfig::default()
        })
    }

    pub fn config(&self) -> &SyntheticVideoConfig {
        &self.config
    }

    pub fn frame_index(&self) -> u64 {
        self.frame_index
    }

    pub fn reset(&mut self) {
        self.frame_index = 0;
        self.stats = NodeStats::default();
    }

    /// Generates a deterministic single frame for `(frame_index, pts_ms)`.
    pub fn generate_frame(
        width: u32,
        height: u32,
        format: PixelFormat,
        frame_index: u64,
        pts_ms: u64,
    ) -> Result<VideoFrame, MediaError> {
        if width == 0 || height == 0 {
            return Err(MediaError::Other(
                "SyntheticVideoSource dimensions must be non-zero".to_string(),
            ));
        }
        if format == PixelFormat::Nv12 && (!width.is_multiple_of(2) || !height.is_multiple_of(2)) {
            return Err(MediaError::Other(
                "SyntheticVideoSource NV12 requires even width and height".to_string(),
            ));
        }

        let bgra_stride = width as usize * 4;
        let mut bgra = vec![0u8; bgra_stride * height as usize];

        let shift_x = (frame_index.wrapping_mul(7) % width as u64) as u32;
        let shift_y = (frame_index.wrapping_mul(3) % height as u64) as u32;
        let bar_x = (frame_index.wrapping_mul(11) % width as u64) as u32;
        let bar_width = (width / 12).max(2);

        for y in 0..height {
            let row = &mut bgra[y as usize * bgra_stride..(y as usize + 1) * bgra_stride];
            let sy = y.wrapping_add(shift_y) % height;
            let checker_y = ((y / 16) + (frame_index as u32 / 8)) & 1;

            for x in 0..width {
                let sx = x.wrapping_add(shift_x) % width;
                let dist_bar = x.wrapping_sub(bar_x) % width;

                let (r, g, b) = if dist_bar < bar_width {
                    // High-contrast moving vertical bar for visual & diff verification.
                    (250u8, 220u8, 40u8)
                } else {
                    let base_r = ((sx.wrapping_mul(255)) / width) as u8;
                    let base_g = ((sy.wrapping_mul(255)) / height) as u8;
                    let checker = (((x / 16) & 1) ^ checker_y) == 0;
                    let base_b = if checker {
                        ((frame_index.wrapping_mul(29)) & 0xFF) as u8
                    } else {
                        255u8.wrapping_sub(((frame_index.wrapping_mul(29)) & 0xFF) as u8)
                    };
                    (base_r, base_g, base_b)
                };

                let px = x as usize * 4;
                row[px] = b;
                row[px + 1] = g;
                row[px + 2] = r;
                row[px + 3] = 255;
            }
        }

        match format {
            PixelFormat::Bgra8 => Ok(VideoFrame {
                width,
                height,
                stride: bgra_stride,
                format: PixelFormat::Bgra8,
                data: bgra,
                pts_ms,
                is_duplicate: false,
            }),
            PixelFormat::Nv12 => {
                let nv12 = bgra_to_nv12(&bgra, width, height, bgra_stride)?;
                Ok(VideoFrame {
                    width,
                    height,
                    stride: width as usize,
                    format: PixelFormat::Nv12,
                    data: nv12,
                    pts_ms,
                    is_duplicate: false,
                })
            }
        }
    }

    /// Generates the next frame without sleeping. Returns `Ok(None)` when stopped
    /// or `max_frames` has been reached.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if !self.running {
            return Ok(None);
        }
        if let Some(limit) = self.config.max_frames {
            if self.frame_index >= limit {
                return Ok(None);
            }
        }

        let fps = self.config.fps.max(1) as u64;
        let pts_ms = self
            .config
            .start_pts_ms
            .saturating_add((self.frame_index.saturating_mul(1000)) / fps);

        let frame = Self::generate_frame(
            self.config.width,
            self.config.height,
            self.config.format,
            self.frame_index,
            pts_ms,
        )?;

        self.frame_index = self.frame_index.saturating_add(1);
        self.stats.input_fps = self.config.fps as f32;
        self.stats.output_fps = self.config.fps as f32;
        Ok(Some(frame))
    }

    #[allow(dead_code)]
    pub(crate) fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

impl PipelineNode for SyntheticVideoSource {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn name(&self) -> &str {
        &self.config.name
    }

    fn start(&mut self) -> Result<(), MediaError> {
        if self.config.width == 0 || self.config.height == 0 {
            return Err(MediaError::Other(
                "SyntheticVideoSource width and height must be non-zero".to_string(),
            ));
        }
        if self.config.fps == 0 {
            return Err(MediaError::Other(
                "SyntheticVideoSource fps must be greater than zero".to_string(),
            ));
        }
        if self.config.format == PixelFormat::Nv12
            && (!self.config.width.is_multiple_of(2) || !self.config.height.is_multiple_of(2))
        {
            return Err(MediaError::Other(
                "SyntheticVideoSource NV12 requires even width and height".to_string(),
            ));
        }

        self.running = true;
        self.stats.input_fps = self.config.fps as f32;
        self.stats.output_fps = self.config.fps as f32;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.running = false;
        Ok(())
    }

    fn stats(&self) -> NodeStats {
        self.stats.clone()
    }
}

impl VideoSource for SyntheticVideoSource {
    fn capture_mode(&self) -> CaptureMode {
        CaptureMode::Screen
    }
}

impl VideoFrameCapture for SyntheticVideoSource {
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        SyntheticVideoSource::next_frame(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_deterministic_bgra_frames() {
        let cfg = SyntheticVideoConfig {
            width: 64,
            height: 36,
            fps: 30,
            format: PixelFormat::Bgra8,
            start_pts_ms: 1000,
            max_frames: Some(3),
            ..SyntheticVideoConfig::default()
        };

        let mut a = SyntheticVideoSource::new(cfg.clone());
        let mut b = SyntheticVideoSource::new(cfg);
        a.start().unwrap();
        b.start().unwrap();

        let a0 = a.next_frame().unwrap().unwrap();
        let b0 = b.next_frame().unwrap().unwrap();
        let a1 = a.next_frame().unwrap().unwrap();
        let a2 = a.next_frame().unwrap().unwrap();
        assert!(a.next_frame().unwrap().is_none());

        assert_eq!(a0, b0);
        assert_ne!(a0.data, a1.data);
        assert!(a0.is_valid());
        assert_eq!(a0.pts_ms, 1000);
        assert_eq!(a1.pts_ms, 1033);
        assert_eq!(a2.pts_ms, 1066);
        assert!(!a0.is_duplicate);
    }

    #[test]
    fn generates_valid_nv12_frames() {
        let mut src = SyntheticVideoSource::with_params(64, 36, 60, PixelFormat::Nv12);
        src.start().unwrap();
        let f = src.next_frame().unwrap().unwrap();
        assert_eq!(f.format, PixelFormat::Nv12);
        assert_eq!(f.stride, 64);
        assert_eq!(f.data.len(), 64 * 36 * 3 / 2);
        assert!(f.is_valid());
    }

    #[test]
    fn rejects_odd_nv12_and_zero_fps() {
        let mut odd = SyntheticVideoSource::with_params(63, 36, 30, PixelFormat::Nv12);
        assert!(odd.start().is_err());

        let mut zero_fps = SyntheticVideoSource::with_params(64, 36, 0, PixelFormat::Bgra8);
        assert!(zero_fps.start().is_err());
    }
}
