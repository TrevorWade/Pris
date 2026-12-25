use super::{f32_to_i16, AudioFormat, AudioFrame, AudioTrackKind};
use crate::{AudioSource, MediaError, NodeStats, PipelineNode};
use std::f64::consts::TAU;

/// Deterministic PCM sine-wave audio source for headless automated tests and replay benchmarks.
pub struct SyntheticAudioSource {
    id: String,
    name: String,
    track_id: u8,
    kind: AudioTrackKind,
    format: AudioFormat,
    frequency_hz: f64,
    amplitude: f32,
    frame_duration_ms: u64,
    max_frames: Option<u64>,
    sample_index: u64,
    frames_generated: u64,
    running: bool,
}

impl SyntheticAudioSource {
    pub fn new(track_id: u8, frequency_hz: f64) -> Self {
        Self {
            id: format!("synthetic-audio-{track_id}"),
            name: format!("Synthetic Audio ({frequency_hz:.1} Hz, track {track_id})"),
            track_id,
            kind: AudioTrackKind::GameProcess,
            format: AudioFormat::default(),
            frequency_hz,
            amplitude: 0.25,
            frame_duration_ms: 20,
            max_frames: None,
            sample_index: 0,
            frames_generated: 0,
            running: false,
        }
    }

    pub fn with_kind(mut self, kind: AudioTrackKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn with_format(mut self, format: AudioFormat) -> Self {
        self.format = format;
        self
    }

    pub fn with_amplitude(mut self, amplitude: f32) -> Self {
        self.amplitude = amplitude.clamp(0.0, 1.0);
        self
    }

    pub fn with_frame_duration_ms(mut self, duration_ms: u64) -> Self {
        self.frame_duration_ms = duration_ms.max(1);
        self
    }

    pub fn with_max_frames(mut self, max_frames: u64) -> Self {
        self.max_frames = Some(max_frames);
        self
    }

    pub fn track_id(&self) -> u8 {
        self.track_id
    }

    pub fn kind(&self) -> AudioTrackKind {
        self.kind
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn frequency_hz(&self) -> f64 {
        self.frequency_hz
    }

    pub fn frames_generated(&self) -> u64 {
        self.frames_generated
    }

    pub fn reset(&mut self) {
        self.sample_index = 0;
        self.frames_generated = 0;
    }

    /// Generates the next deterministic sine-wave frame with continuous phase across frames.
    pub fn next_frame(&mut self) -> Option<AudioFrame> {
        if let Some(limit) = self.max_frames {
            if self.frames_generated >= limit {
                return None;
            }
        }

        let frames_per_chunk =
            ((self.format.sample_rate as u64 * self.frame_duration_ms) / 1000).max(1);
        let channels = self.format.channels.max(1) as usize;
        let mut samples_i16 = Vec::with_capacity(frames_per_chunk as usize * channels);

        let sr = self.format.sample_rate.max(1) as f64;
        for _ in 0..frames_per_chunk {
            let phase = TAU * self.frequency_hz * (self.sample_index as f64 / sr);
            let val = f32_to_i16(phase.sin() as f32 * self.amplitude);
            for _ in 0..channels {
                samples_i16.push(val);
            }
            self.sample_index += 1;
        }

        let pts_ms = self.frames_generated * self.frame_duration_ms;
        self.frames_generated += 1;

        Some(AudioFrame {
            track_id: self.track_id,
            kind: self.kind,
            format: self.format,
            samples_i16,
            pts_ms,
        })
    }

    /// Convenience helper generating frames covering `duration_ms`.
    pub fn generate_duration_ms(&mut self, duration_ms: u64) -> Vec<AudioFrame> {
        let count = duration_ms.div_ceil(self.frame_duration_ms);
        let mut out = Vec::with_capacity(count as usize);
        for _ in 0..count {
            match self.next_frame() {
                Some(frame) => out.push(frame),
                None => break,
            }
        }
        out
    }
}

impl PipelineNode for SyntheticAudioSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<(), MediaError> {
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.running = false;
        Ok(())
    }

    fn stats(&self) -> NodeStats {
        let fps = 1000.0 / self.frame_duration_ms.max(1) as f32;
        NodeStats {
            input_fps: if self.running { fps } else { 0.0 },
            output_fps: if self.running { fps } else { 0.0 },
            dropped_frames: 0,
            queue_depth: 0,
        }
    }
}

impl AudioSource for SyntheticAudioSource {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_sine_generation_and_continuity() {
        let mut a = SyntheticAudioSource::new(0, 440.0).with_amplitude(0.5);
        let mut b = SyntheticAudioSource::new(0, 440.0).with_amplitude(0.5);

        let frames_a = a.generate_duration_ms(100);
        let frames_b = b.generate_duration_ms(100);
        assert_eq!(frames_a.len(), 5);
        assert_eq!(frames_a, frames_b);

        for (i, frame) in frames_a.iter().enumerate() {
            assert_eq!(frame.track_id, 0);
            assert_eq!(frame.pts_ms, i as u64 * 20);
            assert_eq!(frame.samples_i16.len(), 960 * 2);
            // Left and right channels match.
            for ch in frame.samples_i16.as_chunks::<2>().0 {
                assert_eq!(ch[0], ch[1]);
            }
        }
    }

    #[test]
    fn frequency_matches_zero_crossings() {
        let mut src = SyntheticAudioSource::new(1, 1000.0)
            .with_kind(AudioTrackKind::Microphone)
            .with_amplitude(0.8);
        let frames = src.generate_duration_ms(1000);
        assert_eq!(frames.len(), 50);

        let mono: Vec<i16> = frames
            .iter()
            .flat_map(|f| f.samples_i16.as_chunks::<2>().0.iter().map(|c| c[0]))
            .collect();
        let rising_crossings = mono.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
        assert!(
            (999..=1001).contains(&rising_crossings),
            "expected ~1000 Hz, got {rising_crossings} rising crossings"
        );
    }

    #[test]
    fn max_frames_and_reset_work() {
        let mut src = SyntheticAudioSource::new(2, 500.0).with_max_frames(2);
        assert!(src.next_frame().is_some());
        assert!(src.next_frame().is_some());
        assert!(src.next_frame().is_none());

        src.reset();
        let f = src.next_frame().expect("reset should allow regeneration");
        assert_eq!(f.pts_ms, 0);
    }
}
