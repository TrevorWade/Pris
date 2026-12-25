use std::collections::{BTreeMap, VecDeque};

use crate::buffer::{AudioTrack, ClipSlice, PacketRingBuffer, PinHandle, VideoStreamConfig};
use crate::encode::{
    build_aac_audio_specific_config, extract_sps_pps, AudioCodec, EncodedAudioPacket,
    EncodedVideoPacket,
};
use crate::{BufferBackend, ClipWindow, MediaError, NodeStats, PipelineNode, RingBuffer};

#[derive(Debug, Clone)]
struct MemoryGop {
    start_ms: u64,
    end_ms: u64,
    bytes: usize,
    packets: Vec<EncodedVideoPacket>,
}

#[derive(Debug, Clone)]
struct AudioTrackBuffer {
    name: String,
    sample_rate: u32,
    channels: u16,
    codec: AudioCodec,
    audio_specific_config: Vec<u8>,
    packets: VecDeque<EncodedAudioPacket>,
    bytes: usize,
}

impl AudioTrackBuffer {
    fn from_first_packet(packet: &EncodedAudioPacket) -> Self {
        let asc = if packet.codec == AudioCodec::Aac {
            build_aac_audio_specific_config(packet.sample_rate, packet.channels)
        } else {
            Vec::new()
        };
        Self {
            name: format!("Audio Track {}", packet.track_id),
            sample_rate: packet.sample_rate,
            channels: packet.channels,
            codec: packet.codec,
            audio_specific_config: asc,
            packets: VecDeque::new(),
            bytes: 0,
        }
    }
}

/// In-memory GOP-aligned ring buffer storing H.264/HEVC video packets and
/// independent multi-track audio streams with read-cursor pinning.
pub struct MemoryRingBuffer {
    id: String,
    capacity_ms: u64,
    max_bytes: usize,
    running: bool,
    video_config: VideoStreamConfig,
    gops: VecDeque<MemoryGop>,
    audio_tracks: BTreeMap<u8, AudioTrackBuffer>,
    pins: BTreeMap<u64, u64>,
    next_pin_id: u64,
    dropped_gops: u64,
    total_bytes: usize,
}

impl MemoryRingBuffer {
    pub fn new(capacity_ms: u64) -> Self {
        Self::with_limits(capacity_ms, 256 * 1024 * 1024)
    }

    pub fn with_limits(capacity_ms: u64, max_bytes: usize) -> Self {
        Self {
            id: "memory-ring-buffer".to_string(),
            capacity_ms: capacity_ms.max(1),
            max_bytes: max_bytes.max(1024),
            running: false,
            video_config: VideoStreamConfig::default(),
            gops: VecDeque::new(),
            audio_tracks: BTreeMap::new(),
            pins: BTreeMap::new(),
            next_pin_id: 1,
            dropped_gops: 0,
            total_bytes: 0,
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn dropped_gops(&self) -> u64 {
        self.dropped_gops
    }

    fn evict_if_needed(&mut self) {
        let min_pin = self.min_pinned_start_ms();

        while let Some(oldest) = self.gops.front() {
            let Some(newest) = self.gops.back() else {
                break;
            };
            let span_ms = newest.end_ms.saturating_sub(oldest.start_ms);
            let over_time = span_ms > self.capacity_ms;
            let over_bytes = self.total_bytes > self.max_bytes;

            if (!over_time && !over_bytes) || self.gops.len() <= 1 {
                break;
            }

            // Never evict the GOP covering or following any active pin's start timestamp.
            if let Some(pin_start) = min_pin {
                // Keep gops[0] if gops[1] starts strictly after pin_start, because
                // gops[0] holds the keyframe at or before pin_start.
                if self.gops[1].start_ms > pin_start {
                    break;
                }
            }

            if let Some(evicted) = self.gops.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
                self.dropped_gops += 1;
            }
        }

        // Trim audio packets older than the earliest retained video GOP (and older than any pin).
        if let Some(earliest_video_ms) = self.gops.front().map(|g| g.start_ms) {
            let trim_cutoff = match min_pin {
                Some(pin_start) => earliest_video_ms.min(pin_start),
                None => earliest_video_ms,
            };
            for track in self.audio_tracks.values_mut() {
                while let Some(front) = track.packets.front() {
                    if front.pts_ms < trim_cutoff {
                        if let Some(removed) = track.packets.pop_front() {
                            track.bytes = track.bytes.saturating_sub(removed.data.len());
                            self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }
}

impl PipelineNode for MemoryRingBuffer {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        "Memory GOP Ring Buffer"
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
        NodeStats {
            input_fps: 0.0,
            output_fps: 0.0,
            dropped_frames: self.dropped_gops,
            queue_depth: self.video_packet_count(),
        }
    }
}

impl RingBuffer for MemoryRingBuffer {
    fn backend(&self) -> BufferBackend {
        BufferBackend::Memory
    }

    fn capacity_ms(&self) -> u64 {
        self.capacity_ms
    }

    fn buffered_ms(&self) -> u64 {
        match (self.gops.front(), self.gops.back()) {
            (Some(first), Some(last)) => last.end_ms.saturating_sub(first.start_ms),
            _ => 0,
        }
    }
}

impl PacketRingBuffer for MemoryRingBuffer {
    fn push_video(&mut self, packet: EncodedVideoPacket) -> Result<(), MediaError> {
        if packet.is_keyframe && (self.video_config.sps.is_none() || self.video_config.pps.is_none())
        {
            let (sps, pps) = extract_sps_pps(&packet.data);
            if sps.is_some() {
                self.video_config.sps = sps;
            }
            if pps.is_some() {
                self.video_config.pps = pps;
            }
        }

        let pkt_bytes = packet.data.len();
        let pkt_end = packet.pts_ms.saturating_add(packet.duration_ms as u64);

        if packet.is_keyframe {
            self.gops.push_back(MemoryGop {
                start_ms: packet.pts_ms,
                end_ms: pkt_end,
                bytes: pkt_bytes,
                packets: vec![packet],
            });
            self.total_bytes += pkt_bytes;
        } else if let Some(last_gop) = self.gops.back_mut() {
            last_gop.end_ms = last_gop.end_ms.max(pkt_end);
            last_gop.bytes += pkt_bytes;
            last_gop.packets.push(packet);
            self.total_bytes += pkt_bytes;
        } else {
            // Drop leading non-keyframe packets so the buffer always starts on a clean IDR GOP.
            return Ok(());
        }

        self.evict_if_needed();
        Ok(())
    }

    fn push_audio(&mut self, packet: EncodedAudioPacket) -> Result<(), MediaError> {
        let pkt_bytes = packet.data.len();
        let entry = self
            .audio_tracks
            .entry(packet.track_id)
            .or_insert_with(|| AudioTrackBuffer::from_first_packet(&packet));
        entry.bytes += pkt_bytes;
        entry.packets.push_back(packet);
        self.total_bytes += pkt_bytes;
        self.evict_if_needed();
        Ok(())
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
        let asc = if audio_specific_config.is_empty() && codec == AudioCodec::Aac {
            build_aac_audio_specific_config(sample_rate, channels)
        } else {
            audio_specific_config
        };
        let entry = self
            .audio_tracks
            .entry(track_id)
            .or_insert_with(|| AudioTrackBuffer {
                name: name.to_string(),
                sample_rate,
                channels,
                codec,
                audio_specific_config: asc.clone(),
                packets: VecDeque::new(),
                bytes: 0,
            });
        entry.name = name.to_string();
        entry.sample_rate = sample_rate;
        entry.channels = channels;
        entry.codec = codec;
        entry.audio_specific_config = asc;
    }

    fn set_video_config(&mut self, width: u32, height: u32, sps: Vec<u8>, pps: Vec<u8>) {
        self.video_config = VideoStreamConfig {
            width,
            height,
            sps: Some(sps),
            pps: Some(pps),
        };
    }

    fn pin(&mut self, start_ms: u64) -> PinHandle {
        let id = self.next_pin_id;
        self.next_pin_id += 1;
        self.pins.insert(id, start_ms);
        PinHandle(id)
    }

    fn unpin(&mut self, handle: PinHandle) {
        self.pins.remove(&handle.0);
        self.evict_if_needed();
    }

    fn active_pin_count(&self) -> usize {
        self.pins.len()
    }

    fn min_pinned_start_ms(&self) -> Option<u64> {
        self.pins.values().copied().min()
    }

    fn gop_count(&self) -> usize {
        self.gops.len()
    }

    fn video_packet_count(&self) -> usize {
        self.gops.iter().map(|g| g.packets.len()).sum()
    }

    fn audio_packet_count(&self, track_id: u8) -> usize {
        self.audio_tracks
            .get(&track_id)
            .map(|t| t.packets.len())
            .unwrap_or(0)
    }

    fn audio_track_ids(&self) -> Vec<u8> {
        self.audio_tracks.keys().copied().collect()
    }

    fn earliest_pts_ms(&self) -> Option<u64> {
        self.gops.front().map(|g| g.start_ms)
    }

    fn latest_pts_ms(&self) -> Option<u64> {
        self.gops.back().map(|g| g.end_ms)
    }

    fn extract_slice(
        &self,
        window: ClipWindow,
        end_override_ms: Option<u64>,
    ) -> Result<ClipSlice, MediaError> {
        if self.gops.is_empty() {
            return Err(MediaError::InvalidWindow(
                "Ring buffer contains no video GOPs".to_string(),
            ));
        }

        let target_start = window.start_ms();
        let target_end = end_override_ms.unwrap_or_else(|| window.end_ms());
        if target_end < target_start {
            return Err(MediaError::InvalidWindow(format!(
                "end_ms ({target_end}) < start_ms ({target_start})"
            )));
        }

        // Find the last GOP whose start_ms <= target_start (fallback to index 0).
        let start_gop_idx = self
            .gops
            .iter()
            .rposition(|g| g.start_ms <= target_start)
            .unwrap_or(0);

        let actual_start_ms = self.gops[start_gop_idx].start_ms;
        let mut video_packets = Vec::new();
        let mut sps = self.video_config.sps.clone();
        let mut pps = self.video_config.pps.clone();

        for gop in self.gops.iter().skip(start_gop_idx) {
            if gop.start_ms > target_end {
                break;
            }
            for pkt in &gop.packets {
                if pkt.pts_ms > target_end && !video_packets.is_empty() {
                    break;
                }
                if pkt.is_keyframe && (sps.is_none() || pps.is_none()) {
                    let (found_sps, found_pps) = extract_sps_pps(&pkt.data);
                    if sps.is_none() {
                        sps = found_sps;
                    }
                    if pps.is_none() {
                        pps = found_pps;
                    }
                }
                let mut rebased = pkt.clone();
                rebased.pts_ms = pkt.pts_ms.saturating_sub(actual_start_ms);
                rebased.dts_ms = pkt.dts_ms.saturating_sub(actual_start_ms);
                video_packets.push(rebased);
            }
        }

        if video_packets.is_empty() {
            return Err(MediaError::InvalidWindow(format!(
                "No video packets available in [{actual_start_ms}, {target_end}]"
            )));
        }

        let actual_end_ms = actual_start_ms
            + video_packets
                .iter()
                .map(|p| p.pts_ms.saturating_add(p.duration_ms as u64))
                .max()
                .unwrap_or(0);

        let mut audio_tracks = Vec::new();
        for (&track_id, track_buf) in &self.audio_tracks {
            let mut track = AudioTrack::new(
                track_id,
                &track_buf.name,
                track_buf.sample_rate,
                track_buf.channels,
                track_buf.codec,
                track_buf.audio_specific_config.clone(),
            );
            for pkt in &track_buf.packets {
                if pkt.pts_ms >= actual_start_ms && pkt.pts_ms < actual_end_ms {
                    let mut rebased = pkt.clone();
                    rebased.pts_ms = pkt.pts_ms.saturating_sub(actual_start_ms);
                    track.packets.push(rebased);
                }
            }
            if !track.packets.is_empty() {
                audio_tracks.push(track);
            }
        }

        Ok(ClipSlice {
            window,
            actual_start_ms,
            actual_end_ms,
            width: self.video_config.width,
            height: self.video_config.height,
            sps,
            pps,
            video_packets,
            audio_tracks,
        })
    }
}
