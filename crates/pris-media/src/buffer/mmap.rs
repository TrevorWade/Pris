use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use memmap2::MmapMut;

use crate::buffer::{AudioTrack, ClipSlice, PacketRingBuffer, PinHandle, VideoStreamConfig};
use crate::encode::{
    build_aac_audio_specific_config, extract_sps_pps, AudioCodec, EncodedAudioPacket,
    EncodedVideoPacket, VideoCodec,
};
use crate::{BufferBackend, ClipWindow, MediaError, NodeStats, PipelineNode, RingBuffer};

static NEXT_MMAP_FILE_ID: AtomicU64 = AtomicU64::new(1);

const DEFAULT_ARENA_BYTES: usize = 32 * 1024 * 1024; // 32 MiB circular mmap arena

#[derive(Debug, Clone, Copy)]
struct ArenaSlice {
    offset: usize,
    len: usize,
}

#[derive(Debug, Clone)]
struct MmapVideoRef {
    slice: ArenaSlice,
    pts_ms: u64,
    dts_ms: u64,
    duration_ms: u32,
    is_keyframe: bool,
    codec: VideoCodec,
}

#[derive(Debug, Clone)]
struct MmapGop {
    start_ms: u64,
    end_ms: u64,
    packets: Vec<MmapVideoRef>,
}

#[derive(Debug, Clone)]
struct MmapAudioRef {
    slice: ArenaSlice,
    track_id: u8,
    pts_ms: u64,
    duration_ms: u32,
    sample_rate: u32,
    channels: u16,
    codec: AudioCodec,
}

#[derive(Debug, Clone)]
struct MmapAudioTrack {
    name: String,
    sample_rate: u32,
    channels: u16,
    codec: AudioCodec,
    audio_specific_config: Vec<u8>,
    packets: VecDeque<MmapAudioRef>,
}

/// Memory-mapped GOP-aligned ring buffer backed by a `memmap2::MmapMut` file.
/// Packet payloads live in the mapped file arena while lightweight index records
/// stay in memory, enabling large pre-roll buffers with low heap pressure.
pub struct MmapRingBuffer {
    id: String,
    capacity_ms: u64,
    arena_capacity: usize,
    write_cursor: usize,
    file_path: PathBuf,
    delete_on_drop: bool,
    _file: Option<File>,
    mmap: Option<MmapMut>,
    running: bool,
    video_config: VideoStreamConfig,
    gops: VecDeque<MmapGop>,
    audio_tracks: BTreeMap<u8, MmapAudioTrack>,
    pins: BTreeMap<u64, u64>,
    next_pin_id: u64,
    dropped_gops: u64,
}

impl MmapRingBuffer {
    /// Create a new memory-mapped ring buffer backed by an automatically managed
    /// temporary file deleted on drop.
    pub fn new(capacity_ms: u64) -> Result<Self, MediaError> {
        Self::with_arena_size(capacity_ms, DEFAULT_ARENA_BYTES)
    }

    /// Create a new memory-mapped ring buffer with a custom arena size in bytes.
    pub fn with_arena_size(capacity_ms: u64, arena_bytes: usize) -> Result<Self, MediaError> {
        let unique_id = NEXT_MMAP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "pris-ringbuf-{}-{ts}-{unique_id}.bin",
            std::process::id()
        ));
        let mut buf = Self::with_path(path, capacity_ms, arena_bytes)?;
        buf.delete_on_drop = true;
        Ok(buf)
    }

    /// Create a memory-mapped ring buffer at an explicit file path (not deleted on drop).
    pub fn with_path(
        path: impl Into<PathBuf>,
        capacity_ms: u64,
        arena_bytes: usize,
    ) -> Result<Self, MediaError> {
        let file_path = path.into();
        if let Some(parent) = file_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    MediaError::Other(format!("Failed to create mmap directory: {e}"))
                })?;
            }
        }
        let safe_size = arena_bytes.max(64 * 1024);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&file_path)
            .map_err(|e| MediaError::Other(format!("Failed to open mmap backing file: {e}")))?;
        file.set_len(safe_size as u64)
            .map_err(|e| MediaError::Other(format!("Failed to size mmap backing file: {e}")))?;

        // SAFETY: The backing file is exclusively owned by this MmapRingBuffer instance
        // and resized only through grow_arena when no references escape.
        let mmap = unsafe { MmapMut::map_mut(&file) }
            .map_err(|e| MediaError::Other(format!("Failed to mmap backing file: {e}")))?;

        Ok(Self {
            id: "mmap-ring-buffer".to_string(),
            capacity_ms: capacity_ms.max(1),
            arena_capacity: safe_size,
            write_cursor: 0,
            file_path,
            delete_on_drop: false,
            _file: Some(file),
            mmap: Some(mmap),
            running: false,
            video_config: VideoStreamConfig::default(),
            gops: VecDeque::new(),
            audio_tracks: BTreeMap::new(),
            pins: BTreeMap::new(),
            next_pin_id: 1,
            dropped_gops: 0,
        })
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub fn arena_capacity(&self) -> usize {
        self.arena_capacity
    }

    pub fn dropped_gops(&self) -> u64 {
        self.dropped_gops
    }

    fn oldest_live_offset(&self) -> Option<usize> {
        let mut oldest: Option<usize> = self
            .gops
            .front()
            .and_then(|g| g.packets.first().map(|p| p.slice.offset));
        for track in self.audio_tracks.values() {
            if let Some(front) = track.packets.front() {
                oldest = Some(match oldest {
                    Some(cur) => cur.min(front.slice.offset),
                    None => front.slice.offset,
                });
            }
        }
        oldest
    }

    fn slice_overlaps_range(offset: usize, len: usize, start: usize, end: usize) -> bool {
        let s_end = offset.saturating_add(len);
        offset < end && start < s_end
    }

    fn write_collides_with_live_data(&self, start: usize, len: usize) -> bool {
        let end = start.saturating_add(len);
        for gop in &self.gops {
            for pkt in &gop.packets {
                if Self::slice_overlaps_range(pkt.slice.offset, pkt.slice.len, start, end) {
                    return true;
                }
            }
        }
        for track in self.audio_tracks.values() {
            for pkt in &track.packets {
                if Self::slice_overlaps_range(pkt.slice.offset, pkt.slice.len, start, end) {
                    return true;
                }
            }
        }
        false
    }

    /// Evict oldest unpinned GOPs whose storage overlaps `[start, start + len)`.
    /// Returns `true` if space is free, or `false` if a pinned GOP blocks eviction.
    fn try_evict_overlapping(&mut self, start: usize, len: usize) -> bool {
        let end = start.saturating_add(len);
        let min_pin = self.min_pinned_start_ms();

        loop {
            let gop_collides = self.gops.front().is_some_and(|g| {
                g.packets
                    .iter()
                    .any(|p| Self::slice_overlaps_range(p.slice.offset, p.slice.len, start, end))
            });
            if !gop_collides {
                break;
            }
            if self.gops.len() <= 1 {
                // Keep the only active GOP and trigger grow_and_compact() without dropping audio.
                return false;
            }
            if let Some(pin_start) = min_pin {
                if self.gops[1].start_ms > pin_start {
                    return false;
                }
            }
            if self.gops.pop_front().is_some() {
                self.dropped_gops += 1;
            }
        }

        // Pre-check all tracks against earliest_video_ms.min(pin_start) before popping any audio
        // so we never evict audio belonging to a pinned or active GOP before triggering growth.
        if let Some(pin_start) = min_pin {
            let trim_cutoff = self
                .gops
                .front()
                .map(|g| g.start_ms.min(pin_start))
                .unwrap_or(pin_start);
            for track in self.audio_tracks.values() {
                if track.packets.iter().any(|p| {
                    p.pts_ms >= trim_cutoff
                        && Self::slice_overlaps_range(p.slice.offset, p.slice.len, start, end)
                }) {
                    return false;
                }
            }
        }

        // Trim unpinned overlapping audio packets now that all checks passed.
        for track in self.audio_tracks.values_mut() {
            while let Some(front) = track.packets.front() {
                if Self::slice_overlaps_range(front.slice.offset, front.slice.len, start, end) {
                    track.packets.pop_front();
                } else {
                    break;
                }
            }
        }

        !self.write_collides_with_live_data(start, len)
    }

    /// Compact all live packet payloads linearly into a freshly grown mmap arena.
    fn grow_and_compact(&mut self, needed_extra: usize) -> Result<(), MediaError> {
        let new_cap = (self.arena_capacity * 2).max(self.arena_capacity + needed_extra + 64 * 1024);
        let mut new_bytes = Vec::with_capacity(self.arena_capacity.min(new_cap));

        let old_mmap = self.mmap.as_ref().unwrap();
        let mut new_gops = VecDeque::with_capacity(self.gops.len());
        for gop in &self.gops {
            let mut new_packets = Vec::with_capacity(gop.packets.len());
            for pkt in &gop.packets {
                let offset = new_bytes.len();
                let data = &old_mmap[pkt.slice.offset..pkt.slice.offset + pkt.slice.len];
                new_bytes.extend_from_slice(data);
                new_packets.push(MmapVideoRef {
                    slice: ArenaSlice {
                        offset,
                        len: pkt.slice.len,
                    },
                    ..pkt.clone()
                });
            }
            new_gops.push_back(MmapGop {
                start_ms: gop.start_ms,
                end_ms: gop.end_ms,
                packets: new_packets,
            });
        }

        let mut new_tracks = BTreeMap::new();
        for (&track_id, track) in &self.audio_tracks {
            let mut new_packets = VecDeque::with_capacity(track.packets.len());
            for pkt in &track.packets {
                let offset = new_bytes.len();
                let data = &old_mmap[pkt.slice.offset..pkt.slice.offset + pkt.slice.len];
                new_bytes.extend_from_slice(data);
                new_packets.push_back(MmapAudioRef {
                    slice: ArenaSlice {
                        offset,
                        len: pkt.slice.len,
                    },
                    ..pkt.clone()
                });
            }
            new_tracks.insert(
                track_id,
                MmapAudioTrack {
                    name: track.name.clone(),
                    sample_rate: track.sample_rate,
                    channels: track.channels,
                    codec: track.codec,
                    audio_specific_config: track.audio_specific_config.clone(),
                    packets: new_packets,
                },
            );
        }

        let final_cap = new_cap.max(new_bytes.len() + needed_extra + 64 * 1024);
        let _ = old_mmap.flush();
        let file = self._file.as_ref().unwrap();
        file.set_len(final_cap as u64)
            .map_err(|e| MediaError::Other(format!("Failed to grow mmap backing file: {e}")))?;
        let mut new_mmap = unsafe { MmapMut::map_mut(file) }
            .map_err(|e| MediaError::Other(format!("Failed to remap grown mmap file: {e}")))?;
        new_mmap[..new_bytes.len()].copy_from_slice(&new_bytes);

        self.write_cursor = new_bytes.len();
        self.arena_capacity = final_cap;
        self.mmap = Some(new_mmap);
        self.gops = new_gops;
        self.audio_tracks = new_tracks;
        Ok(())
    }

    fn write_payload(&mut self, data: &[u8]) -> Result<ArenaSlice, MediaError> {
        let len = data.len();
        if len == 0 {
            return Ok(ArenaSlice { offset: 0, len: 0 });
        }

        if len > self.arena_capacity {
            self.grow_and_compact(len)?;
        }

        let mut offset = self.write_cursor;
        if offset + len > self.arena_capacity {
            // Wrap around to the start of the circular arena.
            offset = 0;
        }

        if self.write_collides_with_live_data(offset, len)
            && !self.try_evict_overlapping(offset, len)
        {
            self.grow_and_compact(len)?;
            offset = self.write_cursor;
        }

        self.mmap.as_mut().unwrap()[offset..offset + len].copy_from_slice(data);
        self.write_cursor = offset + len;
        let _ = self.oldest_live_offset();
        Ok(ArenaSlice { offset, len })
    }

    fn read_payload(&self, slice: ArenaSlice) -> Vec<u8> {
        if slice.len == 0 {
            return Vec::new();
        }
        self.mmap.as_ref().unwrap()[slice.offset..slice.offset + slice.len].to_vec()
    }

    fn evict_time_window(&mut self) {
        let min_pin = self.min_pinned_start_ms();

        while let Some(oldest) = self.gops.front() {
            let Some(newest) = self.gops.back() else {
                break;
            };
            let span_ms = newest.end_ms.saturating_sub(oldest.start_ms);
            if span_ms <= self.capacity_ms || self.gops.len() <= 1 {
                break;
            }
            if let Some(pin_start) = min_pin {
                if self.gops[1].start_ms > pin_start {
                    break;
                }
            }
            if self.gops.pop_front().is_some() {
                self.dropped_gops += 1;
            }
        }

        if let Some(earliest_video_ms) = self.gops.front().map(|g| g.start_ms) {
            let trim_cutoff = match min_pin {
                Some(pin_start) => earliest_video_ms.min(pin_start),
                None => earliest_video_ms,
            };
            for track in self.audio_tracks.values_mut() {
                while let Some(front) = track.packets.front() {
                    if front.pts_ms < trim_cutoff {
                        track.packets.pop_front();
                    } else {
                        break;
                    }
                }
            }
        }
    }
}

impl Drop for MmapRingBuffer {
    fn drop(&mut self) {
        // Explicitly unmap and close the file handle before removing on Windows.
        self.mmap.take();
        self._file.take();
        if self.delete_on_drop {
            let _ = fs::remove_file(&self.file_path);
        }
    }
}

impl PipelineNode for MmapRingBuffer {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        "Memory-Mapped GOP Ring Buffer"
    }

    fn start(&mut self) -> Result<(), MediaError> {
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.running = false;
        if let Some(mmap) = &self.mmap {
            let _ = mmap.flush();
        }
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

impl RingBuffer for MmapRingBuffer {
    fn backend(&self) -> BufferBackend {
        BufferBackend::Mmap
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

impl PacketRingBuffer for MmapRingBuffer {
    fn push_video(&mut self, packet: EncodedVideoPacket) -> Result<(), MediaError> {
        if !packet.is_keyframe && self.gops.is_empty() {
            return Ok(());
        }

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

        let slice = self.write_payload(&packet.data)?;
        let pkt_end = packet.pts_ms.saturating_add(packet.duration_ms as u64);
        let pkt_ref = MmapVideoRef {
            slice,
            pts_ms: packet.pts_ms,
            dts_ms: packet.dts_ms,
            duration_ms: packet.duration_ms,
            is_keyframe: packet.is_keyframe,
            codec: packet.codec,
        };

        if packet.is_keyframe {
            self.gops.push_back(MmapGop {
                start_ms: packet.pts_ms,
                end_ms: pkt_end,
                packets: vec![pkt_ref],
            });
        } else if let Some(last_gop) = self.gops.back_mut() {
            last_gop.end_ms = last_gop.end_ms.max(pkt_end);
            last_gop.packets.push(pkt_ref);
        }

        self.evict_time_window();
        Ok(())
    }

    fn push_audio(&mut self, packet: EncodedAudioPacket) -> Result<(), MediaError> {
        let slice = self.write_payload(&packet.data)?;
        let pkt_ref = MmapAudioRef {
            slice,
            track_id: packet.track_id,
            pts_ms: packet.pts_ms,
            duration_ms: packet.duration_ms,
            sample_rate: packet.sample_rate,
            channels: packet.channels,
            codec: packet.codec,
        };

        let entry = self
            .audio_tracks
            .entry(packet.track_id)
            .or_insert_with(|| {
                let asc = if packet.codec == AudioCodec::Aac {
                    build_aac_audio_specific_config(packet.sample_rate, packet.channels)
                } else {
                    Vec::new()
                };
                MmapAudioTrack {
                    name: format!("Audio Track {}", packet.track_id),
                    sample_rate: packet.sample_rate,
                    channels: packet.channels,
                    codec: packet.codec,
                    audio_specific_config: asc,
                    packets: VecDeque::new(),
                }
            });
        entry.packets.push_back(pkt_ref);
        self.evict_time_window();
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
            .or_insert_with(|| MmapAudioTrack {
                name: name.to_string(),
                sample_rate,
                channels,
                codec,
                audio_specific_config: asc.clone(),
                packets: VecDeque::new(),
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
        self.evict_time_window();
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
                "Mmap ring buffer contains no video GOPs".to_string(),
            ));
        }

        let target_start = window.start_ms();
        let target_end = end_override_ms.unwrap_or_else(|| window.end_ms());
        if target_end < target_start {
            return Err(MediaError::InvalidWindow(format!(
                "end_ms ({target_end}) < start_ms ({target_start})"
            )));
        }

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
            for pkt_ref in &gop.packets {
                if pkt_ref.pts_ms > target_end && !video_packets.is_empty() {
                    break;
                }
                let data = self.read_payload(pkt_ref.slice);
                if pkt_ref.is_keyframe && (sps.is_none() || pps.is_none()) {
                    let (found_sps, found_pps) = extract_sps_pps(&data);
                    if sps.is_none() {
                        sps = found_sps;
                    }
                    if pps.is_none() {
                        pps = found_pps;
                    }
                }
                video_packets.push(EncodedVideoPacket {
                    pts_ms: pkt_ref.pts_ms.saturating_sub(actual_start_ms),
                    dts_ms: pkt_ref.dts_ms.saturating_sub(actual_start_ms),
                    duration_ms: pkt_ref.duration_ms,
                    is_keyframe: pkt_ref.is_keyframe,
                    codec: pkt_ref.codec,
                    data,
                });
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
            for pkt_ref in &track_buf.packets {
                if pkt_ref.pts_ms >= actual_start_ms && pkt_ref.pts_ms < actual_end_ms {
                    track.packets.push(EncodedAudioPacket {
                        track_id: pkt_ref.track_id,
                        pts_ms: pkt_ref.pts_ms.saturating_sub(actual_start_ms),
                        duration_ms: pkt_ref.duration_ms,
                        sample_rate: pkt_ref.sample_rate,
                        channels: pkt_ref.channels,
                        codec: pkt_ref.codec,
                        data: self.read_payload(pkt_ref.slice),
                    });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpinned_single_gop_wrap_around_preserves_gop() {
        let mut buf = MmapRingBuffer::with_arena_size(60_000, 64 * 1024).expect("create mmap");
        // Single GOP starting with a 30 KiB keyframe, followed by two 20 KiB P-frames
        // that force wrap-around past 64 KiB while only 1 GOP exists and no pins are held.
        let key = EncodedVideoPacket {
            pts_ms: 0,
            dts_ms: 0,
            duration_ms: 33,
            is_keyframe: true,
            codec: VideoCodec::H264,
            data: vec![0x65; 30 * 1024],
        };
        let p1 = EncodedVideoPacket {
            pts_ms: 33,
            dts_ms: 33,
            duration_ms: 33,
            is_keyframe: false,
            codec: VideoCodec::H264,
            data: vec![0x41; 20 * 1024],
        };
        let p2 = EncodedVideoPacket {
            pts_ms: 66,
            dts_ms: 66,
            duration_ms: 33,
            is_keyframe: false,
            codec: VideoCodec::H264,
            data: vec![0x42; 20 * 1024],
        };

        buf.push_video(key).unwrap();
        buf.push_video(p1).unwrap();
        buf.push_video(p2).unwrap();

        assert_eq!(buf.gop_count(), 1);
        assert_eq!(buf.dropped_gops(), 0);
        assert_eq!(buf.video_packet_count(), 3);
        assert!(buf.arena_capacity() > 64 * 1024);

        let slice = buf.extract_slice(ClipWindow::new(100, 100, 0), None).unwrap();
        assert_eq!(slice.video_packets.len(), 3);
        assert_eq!(slice.video_packets[0].data[0], 0x65);
        assert_eq!(slice.video_packets[1].data[0], 0x41);
        assert_eq!(slice.video_packets[2].data[0], 0x42);
    }

    #[test]
    fn temp_file_removed_on_drop() {
        let path = {
            let mut buf = MmapRingBuffer::with_arena_size(10_000, 64 * 1024).expect("create mmap");
            buf.push_video(EncodedVideoPacket {
                pts_ms: 0,
                dts_ms: 0,
                duration_ms: 33,
                is_keyframe: true,
                codec: VideoCodec::H264,
                data: vec![0x65; 1024],
            })
            .unwrap();
            let p = buf.file_path().to_path_buf();
            assert!(p.exists());
            p
        };
        assert!(!path.exists(), "temp mmap file should be removed on drop: {path:?}");
    }
}
