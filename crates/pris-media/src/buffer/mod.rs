use crate::encode::{
    build_aac_audio_specific_config, AudioCodec, EncodedAudioPacket, EncodedVideoPacket,
};
use crate::{ClipWindow, MediaError, RingBuffer};

pub mod memory;
pub mod mmap;
pub mod window;

pub use memory::MemoryRingBuffer;
pub use mmap::MmapRingBuffer;
pub use window::{ClipWindowManager, PendingClip, ReadyClip};

/// Handle representing an active read-cursor pin in a ring buffer.
/// While held, no GOP whose end extends to or past the pinned start timestamp
/// (and specifically the keyframe GOP covering `pinned_start_ms`) may be evicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PinHandle(pub u64);

/// Logical audio track metadata and packets stored in a ring buffer or extracted clip slice.
#[derive(Debug, Clone)]
pub struct AudioTrack {
    pub track_id: u8,
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub codec: AudioCodec,
    pub audio_specific_config: Vec<u8>,
    pub packets: Vec<EncodedAudioPacket>,
}

impl AudioTrack {
    pub fn new(
        track_id: u8,
        name: impl Into<String>,
        sample_rate: u32,
        channels: u16,
        codec: AudioCodec,
        audio_specific_config: Vec<u8>,
    ) -> Self {
        let asc = if audio_specific_config.is_empty() && codec == AudioCodec::Aac {
            build_aac_audio_specific_config(sample_rate, channels)
        } else {
            audio_specific_config
        };
        Self {
            track_id,
            name: name.into(),
            sample_rate,
            channels,
            codec,
            audio_specific_config: asc,
            packets: Vec::new(),
        }
    }
}

/// Extracted GOP-aligned video + multi-track audio slice ready for MP4 muxing.
/// All packet timestamps inside `ClipSlice` are rebased so the clip starts at `0 ms`.
#[derive(Debug, Clone)]
pub struct ClipSlice {
    pub window: ClipWindow,
    pub actual_start_ms: u64,
    pub actual_end_ms: u64,
    pub width: u32,
    pub height: u32,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub video_packets: Vec<EncodedVideoPacket>,
    pub audio_tracks: Vec<AudioTrack>,
}

impl ClipSlice {
    pub fn video_duration_ms(&self) -> u64 {
        let Some(last) = self.video_packets.last() else {
            return 0;
        };
        last.pts_ms.saturating_add(last.duration_ms as u64)
    }
}

/// Stream metadata shared by both `MemoryRingBuffer` and `MmapRingBuffer`.
#[derive(Debug, Clone)]
pub(crate) struct VideoStreamConfig {
    pub width: u32,
    pub height: u32,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl Default for VideoStreamConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            sps: None,
            pps: None,
        }
    }
}

/// Common interface implemented by GOP-aligned multi-track packet ring buffers.
pub trait PacketRingBuffer: RingBuffer {
    fn push_video(&mut self, packet: EncodedVideoPacket) -> Result<(), MediaError>;
    fn push_audio(&mut self, packet: EncodedAudioPacket) -> Result<(), MediaError>;

    fn register_audio_track(
        &mut self,
        track_id: u8,
        name: &str,
        sample_rate: u32,
        channels: u16,
        codec: AudioCodec,
        audio_specific_config: Vec<u8>,
    );

    fn set_video_config(&mut self, width: u32, height: u32, sps: Vec<u8>, pps: Vec<u8>);

    fn pin(&mut self, start_ms: u64) -> PinHandle;
    fn unpin(&mut self, handle: PinHandle);
    fn active_pin_count(&self) -> usize;
    fn min_pinned_start_ms(&self) -> Option<u64>;

    fn gop_count(&self) -> usize;
    fn video_packet_count(&self) -> usize;
    fn audio_packet_count(&self, track_id: u8) -> usize;
    fn audio_track_ids(&self) -> Vec<u8>;
    fn earliest_pts_ms(&self) -> Option<u64>;
    fn latest_pts_ms(&self) -> Option<u64>;

    /// Extract a GOP-aligned clip slice covering `[window.start_ms(), end_ms]`.
    /// When `end_override_ms` is `Some(t)`, it overrides `window.end_ms()` (used for early flush on stop).
    fn extract_slice(
        &self,
        window: ClipWindow,
        end_override_ms: Option<u64>,
    ) -> Result<ClipSlice, MediaError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::SyntheticMediaEncoder;

    fn feed_sequence(buf: &mut impl PacketRingBuffer, duration_ms: u64, fps: u32, gop_size: u32) {
        let mut enc = SyntheticMediaEncoder::new(640, 360, fps, gop_size);
        buf.set_video_config(
            enc.width(),
            enc.height(),
            enc.sps().to_vec(),
            enc.pps().to_vec(),
        );
        buf.register_audio_track(
            1,
            "Game Audio",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        buf.register_audio_track(
            2,
            "Microphone",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        let (video, audio) = enc.generate_sequence(duration_ms, &[1, 2]);
        for v in video {
            buf.push_video(v).unwrap();
        }
        for a in audio {
            buf.push_audio(a).unwrap();
        }
    }

    fn verify_wrap_and_gop_alignment(buf: &mut impl PacketRingBuffer) {
        // Leading non-keyframe should be dropped cleanly.
        let mut enc = SyntheticMediaEncoder::new(640, 360, 30, 30);
        let p_frame = enc.encode_video_frame(1, 33);
        assert!(!p_frame.is_keyframe);
        buf.push_video(p_frame).unwrap();
        assert_eq!(buf.gop_count(), 0);

        // Push 10 seconds at 30 fps, 1s GOP (30 frames) into a 4s capacity buffer.
        feed_sequence(buf, 10_000, 30, 30);

        assert!(buf.buffered_ms() <= 4_500, "buffered_ms={}", buf.buffered_ms());
        assert!(buf.earliest_pts_ms().unwrap() >= 5_000);
        assert_eq!(buf.audio_track_ids(), vec![1, 2]);

        let slice = buf
            .extract_slice(ClipWindow::new(8_500, 2_000, 0), None)
            .unwrap();
        assert!(slice.video_packets[0].is_keyframe);
        assert_eq!(slice.video_packets[0].pts_ms, 0);
        assert_eq!(slice.audio_tracks.len(), 2);
    }

    #[test]
    fn memory_ring_buffer_wrap_and_gop_alignment() {
        let mut buf = MemoryRingBuffer::new(4_000);
        verify_wrap_and_gop_alignment(&mut buf);
    }

    #[test]
    fn mmap_ring_buffer_wrap_and_gop_alignment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ring.bin");
        // Small arena forces circular wrap-around during ingestion.
        let mut buf = MmapRingBuffer::with_path(&path, 4_000, 64 * 1024).unwrap();
        verify_wrap_and_gop_alignment(&mut buf);
    }

    #[test]
    fn immediate_delayed_overlapping_and_early_flush() {
        let mut buf = MemoryRingBuffer::new(4_000);
        let mut mgr = ClipWindowManager::new();
        let mut enc = SyntheticMediaEncoder::new(640, 360, 30, 30);
        buf.set_video_config(
            enc.width(),
            enc.height(),
            enc.sps().to_vec(),
            enc.pps().to_vec(),
        );
        buf.register_audio_track(
            1,
            "Game",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );

        let mut push_range = |buf: &mut MemoryRingBuffer, start_sec: u64, end_sec: u64| {
            for s in start_sec..end_sec {
                for f in 0..30 {
                    let frame_idx = s * 30 + f;
                    let pts_ms = (frame_idx * 1_000) / 30;
                    buf.push_video(enc.encode_video_frame(frame_idx, pts_ms))
                        .unwrap();
                }
                let start_a = (s * 48_000) / 1_024;
                let end_a = ((s + 1) * 48_000) / 1_024;
                for j in start_a..end_a {
                    let pts_ms = (j * 1_024 * 1_000) / 48_000;
                    buf.push_audio(enc.encode_audio_frame(1, j, pts_ms))
                        .unwrap();
                }
            }
        };

        // Feed [0, 5s)
        push_range(&mut buf, 0, 5);

        // 1. Immediate export (post_roll == 0)
        let (_, immediate) = mgr
            .trigger(&mut buf, ClipWindow::new(5_000, 2_000, 0), "imm.mp4", None, 5_000)
            .unwrap();
        let (imm_ready, imm_slice) = immediate.expect("post_roll=0 must resolve immediately");
        assert!(!imm_ready.early_flushed);
        assert!(imm_slice.video_packets[0].is_keyframe);
        assert!(
            imm_slice.video_duration_ms() >= 1_900 && imm_slice.video_duration_ms() <= 3_100,
            "imm duration={}",
            imm_slice.video_duration_ms()
        );
        assert_eq!(buf.active_pin_count(), 0);

        // 2. Overlapping delayed triggers while recording continues past ring capacity!
        let (id_a, pending_a) = mgr
            .trigger(
                &mut buf,
                ClipWindow::new(5_000, 3_000, 3_000),
                "a.mp4",
                Some("Trigger A".into()),
                5_000,
            )
            .unwrap();
        assert!(pending_a.is_none());

        // Advance to 6s and trigger overlapping B
        push_range(&mut buf, 5, 6);
        let (id_b, pending_b) = mgr
            .trigger(
                &mut buf,
                ClipWindow::new(6_000, 2_000, 5_000),
                "b.mp4",
                Some("Trigger B".into()),
                6_000,
            )
            .unwrap();
        assert!(pending_b.is_none());
        assert_eq!(mgr.pending_count(), 2);
        assert_eq!(buf.active_pin_count(), 2);

        // Advance to 8s: A completes [2s, 8s] (6s even though buffer capacity is only 4s!)
        push_range(&mut buf, 6, 8);
        assert!(buf.earliest_pts_ms().unwrap() <= 2_000, "pin must protect GOP at 2s");

        let ready = mgr.poll_and_extract(&mut buf, 8_000).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0.id, id_a);
        assert!(!ready[0].0.early_flushed);
        let dur_a = ready[0].1.video_duration_ms();
        assert!((5_000..=7_100).contains(&dur_a), "dur_a={dur_a}");
        assert_eq!(mgr.pending_count(), 1);
        assert_eq!(buf.active_pin_count(), 1);

        // 3. Advance to 9s and early-flush remaining trigger B (wanted end=11s, stops at 9s)
        push_range(&mut buf, 8, 9);
        let flushed = mgr.flush_all(&mut buf, 9_000).unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].0.id, id_b);
        assert!(flushed[0].0.early_flushed);
        let dur_b = flushed[0].1.video_duration_ms();
        assert!((4_000..=6_100).contains(&dur_b), "dur_b={dur_b}");
        assert_eq!(mgr.pending_count(), 0);
        assert_eq!(buf.active_pin_count(), 0);
    }

    #[test]
    fn mmap_pin_survives_arena_growth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grow_ring.bin");
        let mut buf = MmapRingBuffer::with_path(&path, 4_000, 64 * 1024).unwrap();
        let mut mgr = ClipWindowManager::new();
        let mut enc = SyntheticMediaEncoder::new(640, 360, 30, 30);
        buf.set_video_config(
            enc.width(),
            enc.height(),
            enc.sps().to_vec(),
            enc.pps().to_vec(),
        );

        for s in 0..3 {
            for f in 0..30 {
                let idx = s * 30 + f;
                buf.push_video(enc.encode_video_frame(idx, (idx * 1_000) / 30))
                    .unwrap();
            }
        }
        mgr.trigger(
            &mut buf,
            ClipWindow::new(3_000, 3_000, 4_000),
            "pin.mp4",
            None,
            3_000,
        )
        .unwrap();

        for s in 3..7 {
            for f in 0..30 {
                let idx = s * 30 + f;
                buf.push_video(enc.encode_video_frame(idx, (idx * 1_000) / 30))
                    .unwrap();
            }
        }

        let ready = mgr.poll_and_extract(&mut buf, 7_000).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].1.actual_start_ms, 0);
        assert!(ready[0].1.video_duration_ms() >= 6_900);
    }
}

