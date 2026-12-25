use super::{f32_to_i16, AudioFormat, AudioFrame, AudioTrackKind};
use crate::{AudioMixer, MediaError, NodeStats, PipelineNode};
use std::collections::HashMap;

/// Per-track gain, mute, and simple RMS noise gate settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackConfig {
    pub track_id: u8,
    pub kind: AudioTrackKind,
    /// Linear gain multiplier (`1.0` = unity lossless passthrough).
    pub gain: f32,
    pub muted: bool,
    /// Normalized RMS amplitude threshold in `[0.0, 1.0]`. `0.0` disables the gate.
    pub noise_gate_threshold: f32,
}

impl TrackConfig {
    pub fn new(track_id: u8, kind: AudioTrackKind) -> Self {
        Self {
            track_id,
            kind,
            gain: 1.0,
            muted: false,
            noise_gate_threshold: 0.0,
        }
    }

    pub fn with_gain(mut self, gain: f32) -> Self {
        self.gain = gain.max(0.0);
        self
    }

    pub fn with_muted(mut self, muted: bool) -> Self {
        self.muted = muted;
        self
    }

    pub fn with_noise_gate(mut self, threshold: f32) -> Self {
        self.noise_gate_threshold = threshold.clamp(0.0, 1.0);
        self
    }

    fn is_unity_passthrough(&self) -> bool {
        !self.muted && (self.gain - 1.0).abs() < f32::EPSILON && self.noise_gate_threshold <= 0.0
    }
}

/// Multi-track audio processor supporting:
/// - Lossless per-track passthrough for multi-track MP4 containers
/// - Per-track linear gain, mute, and RMS noise gate
/// - Optional stereo/mono mixdown helper for preview or single-track exports
pub struct MultiTrackAudioProcessor {
    id: String,
    name: String,
    configs: HashMap<u8, TrackConfig>,
    running: bool,
    processed_frames: u64,
    stats: NodeStats,
}

impl Default for MultiTrackAudioProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiTrackAudioProcessor {
    pub fn new() -> Self {
        Self {
            id: "audio-mixer-multitrack".to_string(),
            name: "Multi-Track Audio Processor".to_string(),
            configs: HashMap::new(),
            running: false,
            processed_frames: 0,
            stats: NodeStats::default(),
        }
    }

    pub fn set_track_config(&mut self, config: TrackConfig) {
        self.configs.insert(config.track_id, config);
    }

    pub fn track_config(&self, track_id: u8) -> Option<&TrackConfig> {
        self.configs.get(&track_id)
    }

    pub fn remove_track(&mut self, track_id: u8) -> Option<TrackConfig> {
        self.configs.remove(&track_id)
    }

    pub fn set_gain(&mut self, track_id: u8, gain: f32) {
        let entry = self
            .configs
            .entry(track_id)
            .or_insert_with(|| TrackConfig::new(track_id, AudioTrackKind::SystemLoopback));
        entry.gain = gain.max(0.0);
    }

    pub fn set_muted(&mut self, track_id: u8, muted: bool) {
        let entry = self
            .configs
            .entry(track_id)
            .or_insert_with(|| TrackConfig::new(track_id, AudioTrackKind::SystemLoopback));
        entry.muted = muted;
    }

    pub fn set_noise_gate(&mut self, track_id: u8, threshold: f32) {
        let entry = self
            .configs
            .entry(track_id)
            .or_insert_with(|| TrackConfig::new(track_id, AudioTrackKind::SystemLoopback));
        entry.noise_gate_threshold = threshold.clamp(0.0, 1.0);
    }

    /// Processes a single track frame in isolation, preserving `track_id`, `kind`, `format`, and `pts_ms`.
    /// When the track has unity gain, is unmuted, and has no noise gate, samples are passed through bit-exactly.
    pub fn process_frame(&mut self, frame: &AudioFrame) -> AudioFrame {
        self.processed_frames += 1;
        self.stats.queue_depth = 0;

        let Some(cfg) = self.configs.get(&frame.track_id) else {
            return frame.clone();
        };

        if cfg.is_unity_passthrough() {
            return frame.clone();
        }

        let samples_i16 = apply_track_processing(&frame.samples_i16, cfg);
        AudioFrame {
            track_id: frame.track_id,
            kind: frame.kind,
            format: frame.format,
            samples_i16,
            pts_ms: frame.pts_ms,
        }
    }

    /// Processes a batch of frames independently without mixing tracks together,
    /// preserving separate tracks for multi-track MP4 muxing.
    pub fn process_tracks_passthrough(&mut self, frames: &[AudioFrame]) -> Vec<AudioFrame> {
        frames.iter().map(|f| self.process_frame(f)).collect()
    }

    /// Optional helper that mixes multiple track frames down into a single frame
    /// (track_id `0`, `AudioTrackKind::SystemLoopback`) using each track's gain/mute/gate settings.
    pub fn mixdown(
        &self,
        frames: &[AudioFrame],
        output_format: AudioFormat,
    ) -> Option<AudioFrame> {
        if frames.is_empty() || output_format.channels == 0 {
            return None;
        }

        let min_pts = frames.iter().map(|f| f.pts_ms).min().unwrap_or(0);
        let dst_ch = output_format.channels as usize;
        let max_frames = frames.iter().map(AudioFrame::frame_count).max().unwrap_or(0);
        let mut accum = vec![0.0f32; max_frames * dst_ch];

        for frame in frames {
            let processed = match self.configs.get(&frame.track_id) {
                Some(cfg) if cfg.muted => continue,
                Some(cfg) if !cfg.is_unity_passthrough() => {
                    apply_track_processing(&frame.samples_i16, cfg)
                }
                _ => frame.samples_i16.clone(),
            };

            let src_ch = frame.format.channels as usize;
            if src_ch == 0 {
                continue;
            }
            let frame_len = processed.len() / src_ch;
            for f in 0..frame_len {
                for c in 0..dst_ch {
                    let src_sample = if src_ch == dst_ch {
                        processed[f * src_ch + c] as f32 / 32768.0
                    } else if src_ch == 1 {
                        processed[f] as f32 / 32768.0
                    } else if dst_ch == 1 {
                        let mut sum = 0.0f32;
                        for sc in 0..src_ch {
                            sum += processed[f * src_ch + sc] as f32 / 32768.0;
                        }
                        sum / src_ch as f32
                    } else {
                        let sc = c.min(src_ch - 1);
                        processed[f * src_ch + sc] as f32 / 32768.0
                    };
                    accum[f * dst_ch + c] += src_sample;
                }
            }
        }

        let samples_i16 = accum.into_iter().map(f32_to_i16).collect();
        Some(AudioFrame {
            track_id: 0,
            kind: AudioTrackKind::SystemLoopback,
            format: output_format,
            samples_i16,
            pts_ms: min_pts,
        })
    }

    pub fn processed_frames(&self) -> u64 {
        self.processed_frames
    }
}

impl PipelineNode for MultiTrackAudioProcessor {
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
        self.stats.clone()
    }
}

impl AudioMixer for MultiTrackAudioProcessor {}

fn apply_track_processing(samples: &[i16], cfg: &TrackConfig) -> Vec<i16> {
    if cfg.muted || samples.is_empty() {
        return vec![0i16; samples.len()];
    }

    if cfg.noise_gate_threshold > 0.0 && compute_rms(samples) < cfg.noise_gate_threshold {
        return vec![0i16; samples.len()];
    }

    samples
        .iter()
        .map(|&s| {
            let scaled = (s as f32 * cfg.gain).round();
            scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16
        })
        .collect()
}

/// Stateful smooth noise gate for mono or interleaved multi-channel 16-bit PCM audio.
///
/// Uses a ~5 ms attack, ~120 ms hold, and ~80 ms smooth release envelope (linked across
/// all channels of each frame) to suppress low-level background noise without harsh clicks.
#[derive(Debug, Clone)]
pub struct NoiseGate {
    sample_rate: u32,
    channels: u16,
    threshold_linear: f32,
    envelope: f32,
    hold_samples: usize,
    hold_remaining: usize,
}

impl NoiseGate {
    pub fn new(sample_rate: u32, channels: u16, threshold_db: i32) -> Self {
        let sr = sample_rate.max(1);
        let ch = channels.max(1);
        let hold_samples = ((sr as u64 * 120) / 1_000) as usize;
        Self {
            sample_rate: sr,
            channels: ch,
            threshold_linear: db_to_linear(threshold_db),
            envelope: 0.0,
            hold_samples,
            hold_remaining: 0,
        }
    }

    pub fn set_threshold_db(&mut self, threshold_db: i32) {
        self.threshold_linear = db_to_linear(threshold_db);
    }

    pub fn process_i16(&mut self, samples: &[i16]) -> Vec<i16> {
        if samples.is_empty() {
            return Vec::new();
        }
        let ch = self.channels as usize;
        if self.threshold_linear <= 0.0 {
            self.envelope = 1.0;
            self.hold_remaining = self.hold_samples;
            return samples.to_vec();
        }

        // Smooth linear ramp rates per audio frame: ~5ms attack, ~80ms release.
        let sr = self.sample_rate as f32;
        let attack_step = 1.0 / (sr * 0.005).max(1.0);
        let release_step = 1.0 / (sr * 0.080).max(1.0);

        let mut out = Vec::with_capacity(samples.len());
        for frame in samples.chunks(ch) {
            let peak = frame
                .iter()
                .map(|&s| (s as f32 / 32768.0).abs())
                .fold(0.0f32, f32::max);

            let target = if peak >= self.threshold_linear {
                self.hold_remaining = self.hold_samples;
                1.0f32
            } else if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
                1.0f32
            } else {
                0.0f32
            };

            if target > self.envelope {
                self.envelope = (self.envelope + attack_step).min(target);
            } else if target < self.envelope {
                self.envelope = (self.envelope - release_step).max(target);
            }

            let gain = self.envelope;
            for &s in frame {
                let scaled = (s as f32 * gain).round();
                out.push(scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16);
            }
        }
        out
    }

    pub fn apply_noise_gate_i16(
        samples: &[i16],
        sample_rate: u32,
        channels: u16,
        threshold_db: i32,
    ) -> Vec<i16> {
        let mut gate = Self::new(sample_rate, channels, threshold_db);
        gate.process_i16(samples)
    }
}

fn db_to_linear(db: i32) -> f32 {
    if db <= -96 {
        return 0.0;
    }
    10.0_f32.powf((db.min(0) as f32) / 20.0)
}

fn compute_rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = s as f64 / 32768.0;
            v * v
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame(track_id: u8, kind: AudioTrackKind, samples: Vec<i16>, pts_ms: u64) -> AudioFrame {
        AudioFrame {
            track_id,
            kind,
            format: AudioFormat::default(),
            samples_i16: samples,
            pts_ms,
        }
    }

    #[test]
    fn lossless_passthrough_preserves_exact_samples_and_tracks() {
        let mut proc = MultiTrackAudioProcessor::new();
        proc.set_track_config(TrackConfig::new(0, AudioTrackKind::GameProcess));
        proc.set_track_config(TrackConfig::new(1, AudioTrackKind::Microphone));

        let game = make_frame(0, AudioTrackKind::GameProcess, vec![100, -200, 300, -400], 20);
        let mic = make_frame(1, AudioTrackKind::Microphone, vec![500, -600, 700, -800], 20);

        let out = proc.process_tracks_passthrough(&[game.clone(), mic.clone()]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], game);
        assert_eq!(out[1], mic);
    }

    #[test]
    fn gain_and_clamp_applied_per_track() {
        let mut proc = MultiTrackAudioProcessor::new();
        proc.set_track_config(TrackConfig::new(1, AudioTrackKind::Microphone).with_gain(2.0));

        let mic = make_frame(1, AudioTrackKind::Microphone, vec![10_000, -20_000], 0);
        let out = proc.process_frame(&mic);
        assert_eq!(out.samples_i16[0], 20_000);
        assert_eq!(out.samples_i16[1], i16::MIN);
    }

    #[test]
    fn mute_zeros_only_muted_track() {
        let mut proc = MultiTrackAudioProcessor::new();
        proc.set_muted(1, true);

        let game = make_frame(0, AudioTrackKind::GameProcess, vec![1000, -1000], 0);
        let mic = make_frame(1, AudioTrackKind::Microphone, vec![2000, -2000], 0);

        let out = proc.process_tracks_passthrough(&[game.clone(), mic]);
        assert_eq!(out[0].samples_i16, game.samples_i16);
        assert_eq!(out[1].samples_i16, vec![0, 0]);
    }

    #[test]
    fn noise_gate_suppresses_quiet_and_passes_loud_frames() {
        let mut proc = MultiTrackAudioProcessor::new();
        proc.set_track_config(
            TrackConfig::new(1, AudioTrackKind::Microphone).with_noise_gate(0.05),
        );

        let quiet = make_frame(1, AudioTrackKind::Microphone, vec![100, -100, 120, -120], 0);
        let loud = make_frame(1, AudioTrackKind::Microphone, vec![8000, -8000, 8000, -8000], 20);

        assert!(proc.process_frame(&quiet).samples_i16.iter().all(|&s| s == 0));
        assert!(proc.process_frame(&loud).samples_i16.iter().all(|&s| s != 0));
    }

    #[test]
    fn mixdown_sums_active_tracks_and_clamps() {
        let mut proc = MultiTrackAudioProcessor::new();
        proc.set_track_config(TrackConfig::new(0, AudioTrackKind::GameProcess).with_gain(0.5));
        proc.set_track_config(TrackConfig::new(1, AudioTrackKind::Microphone).with_gain(1.0));

        let game = make_frame(0, AudioTrackKind::GameProcess, vec![16_000, 16_000], 40);
        let mic = make_frame(1, AudioTrackKind::Microphone, vec![8_000, -8_000], 20);

        let mixed = proc
            .mixdown(&[game, mic], AudioFormat::default())
            .expect("mixdown should produce frame");
        assert_eq!(mixed.pts_ms, 20);
        assert_eq!(mixed.samples_i16.len(), 2);
        assert!((mixed.samples_i16[0] - 16_000).abs() <= 2);
        assert!(mixed.samples_i16[1].abs() <= 2);
    }

    #[test]
    fn stateful_noise_gate_attenuates_noise_and_passes_tone() {
        let sr = 48_000u32;
        let ch = 2u16;
        let mut samples = Vec::new();

        // 150ms low-level background noise (~-46 dB, amplitude ~160)
        for i in 0..(sr * 150 / 1000) {
            let v = if i % 2 == 0 { 160i16 } else { -160i16 };
            samples.push(v);
            samples.push(-v);
        }
        // 200ms loud speech-level tone (~-12 dB, amplitude ~8000)
        let tone_start = samples.len();
        for i in 0..(sr * 200 / 1000) {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32 / sr as f32);
            let v = (phase.sin() * 8000.0) as i16;
            samples.push(v);
            samples.push(v);
        }
        let tone_end = samples.len();
        // 300ms trailing low-level noise (~120ms hold + ~80ms release + ~100ms closed)
        for i in 0..(sr * 300 / 1000) {
            let v = if i % 2 == 0 { 160i16 } else { -160i16 };
            samples.push(v);
            samples.push(-v);
        }

        let gated = NoiseGate::apply_noise_gate_i16(&samples, sr, ch, -30);
        assert_eq!(gated.len(), samples.len());

        // Initial noise below -30 dB should be attenuated to zero.
        assert!(
            gated[..tone_start].iter().all(|&s| s == 0),
            "initial noise should be silenced"
        );

        // Middle of loud tone (well past 5ms attack) should pass cleanly at unity.
        let mid_start = tone_start + (sr as usize * ch as usize * 30 / 1000);
        let mid_end = tone_end - (sr as usize * ch as usize * 10 / 1000);
        assert_eq!(
            &gated[mid_start..mid_end],
            &samples[mid_start..mid_end],
            "loud tone past attack must pass cleanly"
        );

        // Final 50ms of trailing noise (past 120ms hold + 80ms release) should be silenced.
        let tail_start = gated.len() - (sr as usize * ch as usize * 50 / 1000);
        assert!(
            gated[tail_start..].iter().all(|&s| s == 0),
            "trailing noise past hold+release should be silenced"
        );
    }

    #[test]
    fn stateful_noise_gate_set_threshold_disables_at_floor() {
        let mut gate = NoiseGate::new(48_000, 1, -20);
        let quiet = vec![50i16; 256];
        let closed = gate.process_i16(&quiet);
        assert!(closed.iter().all(|&s| s == 0));

        gate.set_threshold_db(-96);
        let open = gate.process_i16(&quiet);
        assert_eq!(open, quiet);
    }
}
