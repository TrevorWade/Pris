//! Non-destructive MP4 trimming, split-cut editing, audio remixing, and track extraction.
//!
//! Includes a pure-Rust ISO-BMFF demuxer capable of round-tripping `mp4_writer` output
//! (converting length-prefixed `avc1` samples back to Annex-B so `mp4_writer::write_mp4`
//! never double-wraps NAL units).

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::buffer::{AudioTrack, ClipSlice};
use crate::encode::{
    build_aac_audio_specific_config, is_h264_keyframe, AudioCodec, EncodedAudioPacket,
    EncodedVideoPacket, VideoCodec,
};
use crate::mux::mp4_writer::{write_mp4, WriteSummary};
use crate::{ClipWindow, MediaError};

const MOVIE_TIMESCALE: u32 = 1_000;
const REMIX_SAMPLE_RATE: u32 = 48_000;
const REMIX_CHANNELS: u16 = 2;
const REMIX_BITRATE_BPS: u32 = 160_000;

/// Per-track gain and mute edit applied during `trim_and_mix_mp4`.
///
/// NOTE: `track_id` matches the MP4 `tkhd` `track_id` of the target audio track
/// (as stored in `audio_tracks_json` / returned by `inspect_mp4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackGainEdit {
    /// MP4 `tkhd` `track_id` for the audio track to adjust.
    pub track_id: u8,
    /// Linear volume percentage (`100` = unity, `0` = silent, `>100` = boost).
    pub gain_pct: u32,
    /// When `true`, the track is silenced while preserving duration and sync.
    pub muted: bool,
}

/// Parameters for non-destructive trimming, multi-segment split cutting, and audio remixing.
#[derive(Debug, Clone, Default)]
pub struct TrimEditOptions {
    /// Single-range trim start in milliseconds (used when `segments` is empty).
    pub start_ms: u64,
    /// Single-range trim end in milliseconds (used when `segments` is empty).
    pub end_ms: u64,
    /// Multi-segment keep ranges `(start_ms, end_ms)`. Overrides `start_ms`/`end_ms` when non-empty.
    pub segments: Vec<(u64, u64)>,
    /// Per-track gain/mute overrides matched against each track's MP4 `tkhd` `track_id`.
    pub audio_edits: Vec<TrackGainEdit>,
    /// When `true`, applies a smooth noise gate to microphone audio track(s).
    pub apply_mic_noise_gate: bool,
    /// Noise gate threshold in dBFS (e.g. `-35`).
    pub mic_noise_gate_threshold_db: i32,
}

/// Demuxed video track from an ISO-BMFF MP4 container.
#[derive(Debug, Clone)]
pub(crate) struct DemuxedVideoTrack {
    pub width: u32,
    pub height: u32,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub packets: Vec<EncodedVideoPacket>,
}

/// Demuxed audio track from an ISO-BMFF MP4 container.
#[derive(Debug, Clone)]
pub(crate) struct DemuxedAudioTrack {
    /// Original MP4 `tkhd` `track_id`.
    pub track_id: u32,
    pub is_enabled: bool,
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub audio_specific_config: Vec<u8>,
    pub sample_deltas: Vec<u32>,
    pub packets: Vec<EncodedAudioPacket>,
}

/// Complete demuxed representation of an ISO-BMFF MP4 file.
#[derive(Debug, Clone)]
pub(crate) struct DemuxedMp4 {
    pub duration_ms: u64,
    pub video: DemuxedVideoTrack,
    pub audio_tracks: Vec<DemuxedAudioTrack>,
}

#[derive(Debug, Clone, Copy)]
struct BoxSlice<'a> {
    fourcc: [u8; 4],
    payload: &'a [u8],
}

fn read_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

fn read_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32(b: &[u8], off: usize) -> Option<i32> {
    let s = b.get(off..off + 4)?;
    Some(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off + 8)?;
    Some(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn iter_boxes(data: &[u8]) -> Result<Vec<BoxSlice<'_>>, MediaError> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off < data.len() {
        if off + 8 > data.len() {
            return Err(MediaError::Other(format!(
                "Truncated ISO-BMFF box header at offset {off}"
            )));
        }
        let size32 = read_u32(data, off).unwrap() as usize;
        let fourcc = [data[off + 4], data[off + 5], data[off + 6], data[off + 7]];
        let (hdr_len, total_size) = if size32 == 1 {
            if off + 16 > data.len() {
                return Err(MediaError::Other(format!(
                    "Truncated 64-bit ISO-BMFF box header at offset {off}"
                )));
            }
            let size64 = read_u64(data, off + 8).unwrap() as usize;
            (16usize, size64)
        } else if size32 == 0 {
            (8usize, data.len() - off)
        } else {
            (8usize, size32)
        };
        if total_size < hdr_len || off + total_size > data.len() {
            return Err(MediaError::Other(format!(
                "Invalid ISO-BMFF box size {total_size} for {:?} at offset {off}",
                std::str::from_utf8(&fourcc).unwrap_or("????")
            )));
        }
        out.push(BoxSlice {
            fourcc,
            payload: &data[off + hdr_len..off + total_size],
        });
        off += total_size;
    }
    Ok(out)
}

fn find_child<'a>(boxes: &'a [BoxSlice<'a>], name: &[u8; 4]) -> Option<BoxSlice<'a>> {
    boxes.iter().copied().find(|b| &b.fourcc == name)
}

/// Parse an `avcC` decoder configuration record into `(nal_length_size, sps, pps)`.
fn parse_avcc(payload: &[u8]) -> (usize, Option<Vec<u8>>, Option<Vec<u8>>) {
    if payload.len() < 7 || payload[0] != 1 {
        return (4, None, None);
    }
    let nal_length_size = ((payload[4] & 0x03) as usize) + 1;
    let num_sps = (payload[5] & 0x1F) as usize;
    let mut pos = 6usize;
    let mut sps = None;
    for _ in 0..num_sps {
        let Some(len) = read_u16(payload, pos) else {
            return (nal_length_size, sps, None);
        };
        pos += 2;
        if pos + len as usize > payload.len() {
            return (nal_length_size, sps, None);
        }
        if sps.is_none() && len > 0 {
            sps = Some(payload[pos..pos + len as usize].to_vec());
        }
        pos += len as usize;
    }
    let Some(&num_pps) = payload.get(pos) else {
        return (nal_length_size, sps, None);
    };
    pos += 1;
    let mut pps = None;
    for _ in 0..num_pps {
        let Some(len) = read_u16(payload, pos) else {
            break;
        };
        pos += 2;
        if pos + len as usize > payload.len() {
            break;
        }
        if pps.is_none() && len > 0 {
            pps = Some(payload[pos..pos + len as usize].to_vec());
        }
        pos += len as usize;
    }
    (nal_length_size, sps, pps)
}

/// Read an MPEG-4 expandable descriptor length (up to 4 bytes, 7 bits per byte).
fn read_mp4_descr_len(data: &[u8], pos: &mut usize) -> Option<usize> {
    let mut len = 0usize;
    for _ in 0..4 {
        let byte = *data.get(*pos)?;
        *pos += 1;
        len = (len << 7) | ((byte & 0x7F) as usize);
        if (byte & 0x80) == 0 {
            return Some(len);
        }
    }
    Some(len)
}

/// Extract MPEG-4 `AudioSpecificConfig` (tag `0x05`) from an `esds` full-box payload.
fn parse_esds_asc(esds_payload: &[u8]) -> Option<Vec<u8>> {
    // Skip version (1) + flags (3).
    let mut pos = 4usize;
    let end = esds_payload.len();
    while pos < end {
        let tag = esds_payload[pos];
        pos += 1;
        let len = read_mp4_descr_len(esds_payload, &mut pos)?;
        let body_end = pos.checked_add(len)?.min(end);
        match tag {
            0x03 => {
                // ES_Descriptor: ES_ID (2) + flags (1)
                if pos + 3 > body_end {
                    return None;
                }
                let flags = esds_payload[pos + 2];
                pos += 3;
                if (flags & 0x80) != 0 {
                    // streamDependenceFlag -> dependsOn_ES_ID (2)
                    pos = (pos + 2).min(body_end);
                }
                if (flags & 0x40) != 0 {
                    // URL_Flag -> URLlength (1) + URLstring
                    if let Some(&url_len) = esds_payload.get(pos) {
                        pos = (pos + 1 + url_len as usize).min(body_end);
                    }
                }
                if (flags & 0x20) != 0 {
                    // OCRstreamFlag -> OCR_ES_Id (2)
                    pos = (pos + 2).min(body_end);
                }
            }
            0x04 => {
                // DecoderConfigDescriptor: 13 fixed bytes before DecoderSpecificInfo
                pos = (pos + 13).min(body_end);
            }
            0x05 => {
                // DecoderSpecificInfo = AudioSpecificConfig
                if pos < body_end {
                    return Some(esds_payload[pos..body_end].to_vec());
                }
                return None;
            }
            _ => {
                pos = body_end;
            }
        }
    }
    None
}

/// Convert a length-prefixed `avc1` sample to Annex-B (`00 00 00 01` + NALU).
fn avcc_sample_to_annex_b(sample: &[u8], nal_length_size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(sample.len() + 16);
    let mut off = 0usize;
    while off + nal_length_size <= sample.len() {
        let nalu_len = match nal_length_size {
            4 => read_u32(sample, off).unwrap_or(0) as usize,
            2 => read_u16(sample, off).unwrap_or(0) as usize,
            1 => sample[off] as usize,
            _ => break,
        };
        off += nal_length_size;
        if nalu_len == 0 || off + nalu_len > sample.len() {
            break;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&sample[off..off + nalu_len]);
        off += nalu_len;
    }
    out
}

fn parse_sample_table_offsets(
    stbl_children: &[BoxSlice<'_>],
) -> (Vec<u32>, Vec<(u32, u32)>, Vec<u64>) {
    let mut sample_sizes = Vec::new();
    if let Some(stsz) = find_child(stbl_children, b"stsz") {
        let fixed = read_u32(stsz.payload, 4).unwrap_or(0);
        let count = read_u32(stsz.payload, 8).unwrap_or(0) as usize;
        if fixed > 0 {
            sample_sizes.resize(count, fixed);
        } else {
            sample_sizes.reserve(count);
            for i in 0..count {
                sample_sizes.push(read_u32(stsz.payload, 12 + i * 4).unwrap_or(0));
            }
        }
    }

    let mut stsc_entries = Vec::new();
    if let Some(stsc) = find_child(stbl_children, b"stsc") {
        let count = read_u32(stsc.payload, 4).unwrap_or(0) as usize;
        for i in 0..count {
            let first_chunk = read_u32(stsc.payload, 8 + i * 12).unwrap_or(0);
            let samples_per_chunk = read_u32(stsc.payload, 12 + i * 12).unwrap_or(0);
            if first_chunk > 0 {
                stsc_entries.push((first_chunk, samples_per_chunk));
            }
        }
    }

    let mut chunk_offsets = Vec::new();
    if let Some(stco) = find_child(stbl_children, b"stco") {
        let count = read_u32(stco.payload, 4).unwrap_or(0) as usize;
        chunk_offsets.reserve(count);
        for i in 0..count {
            if let Some(off) = read_u32(stco.payload, 8 + i * 4) {
                chunk_offsets.push(off as u64);
            }
        }
    } else if let Some(co64) = find_child(stbl_children, b"co64") {
        let count = read_u32(co64.payload, 4).unwrap_or(0) as usize;
        chunk_offsets.reserve(count);
        for i in 0..count {
            if let Some(off) = read_u64(co64.payload, 8 + i * 8) {
                chunk_offsets.push(off);
            }
        }
    }

    (sample_sizes, stsc_entries, chunk_offsets)
}

fn extract_raw_samples<'a>(
    file_bytes: &'a [u8],
    sample_sizes: &[u32],
    stsc_entries: &[(u32, u32)],
    chunk_offsets: &[u64],
) -> Result<Vec<&'a [u8]>, MediaError> {
    let mut samples = Vec::with_capacity(sample_sizes.len());
    let mut sample_idx = 0usize;
    for (chunk_idx, &chunk_offset) in chunk_offsets.iter().enumerate() {
        let chunk_1based = (chunk_idx + 1) as u32;
        let samples_in_chunk = stsc_entries
            .iter()
            .rev()
            .find(|&&(first_chunk, _)| first_chunk <= chunk_1based)
            .map(|&(_, count)| count as usize)
            .unwrap_or(0);
        let mut cursor = chunk_offset as usize;
        for _ in 0..samples_in_chunk {
            let Some(&sz) = sample_sizes.get(sample_idx) else {
                break;
            };
            let end = cursor.checked_add(sz as usize).ok_or_else(|| {
                MediaError::Other(format!("Sample {sample_idx} offset overflow"))
            })?;
            let slice = file_bytes.get(cursor..end).ok_or_else(|| {
                MediaError::Other(format!(
                    "Sample {sample_idx} range [{cursor}, {end}) exceeds file size {}",
                    file_bytes.len()
                ))
            })?;
            samples.push(slice);
            cursor = end;
            sample_idx += 1;
        }
    }
    Ok(samples)
}

fn expand_stts_deltas(stts: Option<BoxSlice<'_>>, sample_count: usize) -> Vec<u32> {
    let mut deltas = Vec::with_capacity(sample_count);
    if let Some(stts_box) = stts {
        let count = read_u32(stts_box.payload, 4).unwrap_or(0) as usize;
        for i in 0..count {
            let run = read_u32(stts_box.payload, 8 + i * 8).unwrap_or(0) as usize;
            let delta = read_u32(stts_box.payload, 12 + i * 8).unwrap_or(0);
            for _ in 0..run {
                if deltas.len() >= sample_count {
                    break;
                }
                deltas.push(delta);
            }
        }
    }
    while deltas.len() < sample_count {
        deltas.push(deltas.last().copied().unwrap_or(1));
    }
    deltas
}

fn expand_ctts_offsets(ctts: Option<BoxSlice<'_>>, sample_count: usize) -> Vec<i32> {
    let Some(ctts_box) = ctts else {
        return vec![0i32; sample_count];
    };
    let version = ctts_box.payload.first().copied().unwrap_or(0);
    let count = read_u32(ctts_box.payload, 4).unwrap_or(0) as usize;
    let mut offsets = Vec::with_capacity(sample_count);
    for i in 0..count {
        let run = read_u32(ctts_box.payload, 8 + i * 8).unwrap_or(0) as usize;
        let val = if version == 0 {
            read_u32(ctts_box.payload, 12 + i * 8).unwrap_or(0) as i32
        } else {
            read_i32(ctts_box.payload, 12 + i * 8).unwrap_or(0)
        };
        for _ in 0..run {
            if offsets.len() >= sample_count {
                break;
            }
            offsets.push(val);
        }
    }
    while offsets.len() < sample_count {
        offsets.push(0);
    }
    offsets
}

/// Demux an ISO-BMFF MP4 byte slice into video (Annex-B) and audio (raw AAC) tracks.
pub(crate) fn demux_mp4_bytes(bytes: &[u8]) -> Result<DemuxedMp4, MediaError> {
    let top_boxes = iter_boxes(bytes)?;
    let moov = find_child(&top_boxes, b"moov")
        .ok_or_else(|| MediaError::Other("Missing moov box in MP4".to_string()))?;
    let moov_children = iter_boxes(moov.payload)?;

    let mut movie_duration_ms = 0u64;
    if let Some(mvhd) = find_child(&moov_children, b"mvhd") {
        let ver = mvhd.payload.first().copied().unwrap_or(0);
        if ver == 0 {
            let ts = read_u32(mvhd.payload, 12).unwrap_or(1000) as u64;
            let dur = read_u32(mvhd.payload, 16).unwrap_or(0) as u64;
            movie_duration_ms = (dur * 1_000).checked_div(ts).unwrap_or(0);
        } else {
            let ts = read_u32(mvhd.payload, 20).unwrap_or(1000) as u64;
            let dur = read_u64(mvhd.payload, 24).unwrap_or(0);
            movie_duration_ms = (dur * 1_000).checked_div(ts).unwrap_or(0);
        }
    }

    let mut video_track: Option<DemuxedVideoTrack> = None;
    let mut audio_tracks: Vec<DemuxedAudioTrack> = Vec::new();

    for trak in moov_children.into_iter().filter(|b| &b.fourcc == b"trak") {
        let trak_children = iter_boxes(trak.payload)?;
        let tkhd = find_child(&trak_children, b"tkhd")
            .ok_or_else(|| MediaError::Other("Missing tkhd in trak".to_string()))?;
        let tkhd_ver = tkhd.payload.first().copied().unwrap_or(0);
        let tkhd_flags = if tkhd.payload.len() >= 4 {
            u32::from_be_bytes([0, tkhd.payload[1], tkhd.payload[2], tkhd.payload[3]])
        } else {
            0
        };
        let track_id = if tkhd_ver == 0 {
            read_u32(tkhd.payload, 12).unwrap_or(0)
        } else {
            read_u32(tkhd.payload, 20).unwrap_or(0)
        };
        let w_off = if tkhd_ver == 0 { 76 } else { 88 };
        let width = read_u32(tkhd.payload, w_off).unwrap_or(0) >> 16;
        let height = read_u32(tkhd.payload, w_off + 4).unwrap_or(0) >> 16;

        let mdia = find_child(&trak_children, b"mdia")
            .ok_or_else(|| MediaError::Other(format!("Missing mdia in track {track_id}")))?;
        let mdia_children = iter_boxes(mdia.payload)?;

        let timescale = if let Some(mdhd) = find_child(&mdia_children, b"mdhd") {
            let ver = mdhd.payload.first().copied().unwrap_or(0);
            if ver == 0 {
                read_u32(mdhd.payload, 12).unwrap_or(1)
            } else {
                read_u32(mdhd.payload, 20).unwrap_or(1)
            }
        } else {
            1
        }
        .max(1);

        let (handler_type, handler_name) = if let Some(hdlr) = find_child(&mdia_children, b"hdlr") {
            let ht = hdlr
                .payload
                .get(8..12)
                .map(|s| [s[0], s[1], s[2], s[3]])
                .unwrap_or([0; 4]);
            let name_bytes = hdlr.payload.get(24..).unwrap_or(&[]);
            let end = name_bytes
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(name_bytes.len());
            (ht, String::from_utf8_lossy(&name_bytes[..end]).into_owned())
        } else {
            continue;
        };

        let minf = find_child(&mdia_children, b"minf")
            .ok_or_else(|| MediaError::Other(format!("Missing minf in track {track_id}")))?;
        let minf_children = iter_boxes(minf.payload)?;
        let stbl = find_child(&minf_children, b"stbl")
            .ok_or_else(|| MediaError::Other(format!("Missing stbl in track {track_id}")))?;
        let stbl_children = iter_boxes(stbl.payload)?;

        let (sample_sizes, stsc_entries, chunk_offsets) = parse_sample_table_offsets(&stbl_children);
        let raw_samples = extract_raw_samples(bytes, &sample_sizes, &stsc_entries, &chunk_offsets)?;
        let deltas = expand_stts_deltas(find_child(&stbl_children, b"stts"), raw_samples.len());

        if &handler_type == b"vide" && video_track.is_none() {
            let mut nal_length_size = 4usize;
            let mut sps = None;
            let mut pps = None;
            if let Some(stsd) = find_child(&stbl_children, b"stsd") {
                if let Ok(entries) = iter_boxes(stsd.payload.get(8..).unwrap_or(&[])) {
                    if let Some(first) = entries.first() {
                        if let Ok(sub) = iter_boxes(first.payload.get(78..).unwrap_or(&[])) {
                            if let Some(avcc) = find_child(&sub, b"avcC") {
                                (nal_length_size, sps, pps) = parse_avcc(avcc.payload);
                            }
                        }
                    }
                }
            }

            let ctts_offsets =
                expand_ctts_offsets(find_child(&stbl_children, b"ctts"), raw_samples.len());
            let mut sync_set: Option<HashSet<usize>> = None;
            if let Some(stss) = find_child(&stbl_children, b"stss") {
                let count = read_u32(stss.payload, 4).unwrap_or(0) as usize;
                let mut set = HashSet::with_capacity(count);
                for i in 0..count {
                    if let Some(idx) = read_u32(stss.payload, 8 + i * 4) {
                        set.insert(idx as usize);
                    }
                }
                sync_set = Some(set);
            }

            let mut dts_units = 0i128;
            let mut packets = Vec::with_capacity(raw_samples.len());
            for (i, raw) in raw_samples.iter().enumerate() {
                let annex_b = avcc_sample_to_annex_b(raw, nal_length_size);
                let delta = deltas[i] as i128;
                let cto = ctts_offsets[i] as i128;
                let dts_ms = ((dts_units * 1_000) / timescale as i128).max(0) as u64;
                let pts_ms = (((dts_units + cto) * 1_000) / timescale as i128).max(0) as u64;
                let duration_ms = ((delta * 1_000) / timescale as i128).max(1) as u32;
                let is_keyframe = match &sync_set {
                    Some(set) => set.contains(&(i + 1)),
                    None => is_h264_keyframe(&annex_b),
                };
                packets.push(EncodedVideoPacket {
                    pts_ms,
                    dts_ms,
                    duration_ms,
                    is_keyframe,
                    codec: VideoCodec::H264,
                    data: annex_b,
                });
                dts_units += delta;
            }

            video_track = Some(DemuxedVideoTrack {
                width,
                height,
                sps,
                pps,
                packets,
            });
        } else if &handler_type == b"soun" {
            let mut sample_rate = timescale;
            let mut channels = 2u16;
            let mut asc = Vec::new();
            if let Some(stsd) = find_child(&stbl_children, b"stsd") {
                if let Ok(entries) = iter_boxes(stsd.payload.get(8..).unwrap_or(&[])) {
                    if let Some(first) = entries.first() {
                        let ch = read_u16(first.payload, 16).unwrap_or(2);
                        let sr = read_u32(first.payload, 24).unwrap_or(0) >> 16;
                        if ch > 0 {
                            channels = ch;
                        }
                        if sr > 0 {
                            sample_rate = sr;
                        }
                        if let Ok(sub) = iter_boxes(first.payload.get(28..).unwrap_or(&[])) {
                            if let Some(esds) = find_child(&sub, b"esds") {
                                if let Some(parsed_asc) = parse_esds_asc(esds.payload) {
                                    asc = parsed_asc;
                                }
                            }
                        }
                    }
                }
            }
            if asc.is_empty() {
                asc = build_aac_audio_specific_config(sample_rate, channels);
            }

            let mut pts_units = 0u128;
            let mut packets = Vec::with_capacity(raw_samples.len());
            for (i, raw) in raw_samples.iter().enumerate() {
                let delta = deltas[i] as u128;
                let pts_ms = ((pts_units * 1_000) / timescale as u128) as u64;
                let duration_ms = ((delta * 1_000) / timescale as u128).max(1) as u32;
                packets.push(EncodedAudioPacket {
                    track_id: track_id.min(u8::MAX as u32) as u8,
                    pts_ms,
                    duration_ms,
                    sample_rate,
                    channels,
                    codec: AudioCodec::Aac,
                    data: (*raw).to_vec(),
                });
                pts_units += delta;
            }

            audio_tracks.push(DemuxedAudioTrack {
                track_id,
                is_enabled: (tkhd_flags & 0x01) != 0,
                name: handler_name,
                sample_rate,
                channels,
                audio_specific_config: asc,
                sample_deltas: deltas,
                packets,
            });
        }
    }

    let video = video_track
        .ok_or_else(|| MediaError::Other("MP4 contains no video track to demux".to_string()))?;
    if movie_duration_ms == 0 {
        movie_duration_ms = video
            .packets
            .last()
            .map(|p| p.pts_ms.saturating_add(p.duration_ms as u64))
            .unwrap_or(0);
    }

    Ok(DemuxedMp4 {
        duration_ms: movie_duration_ms,
        video,
        audio_tracks,
    })
}

// ---------------------------------------------------------------------------
// Minimal single-track M4A builder (for extraction & per-track MF decoding)
// ---------------------------------------------------------------------------

fn put_box(out: &mut Vec<u8>, box_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
}

fn put_full_box(out: &mut Vec<u8>, box_type: &[u8; 4], version: u8, flags: u32, payload: &[u8]) {
    let mut full = Vec::with_capacity(4 + payload.len());
    full.push(version);
    full.extend_from_slice(&flags.to_be_bytes()[1..4]);
    full.extend_from_slice(payload);
    put_box(out, box_type, &full);
}

fn rle_u32(values: &[u32]) -> Vec<(u32, u32)> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &v in values {
        if let Some(last) = runs.last_mut() {
            if last.1 == v {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, v));
    }
    runs
}

fn build_m4a_esds(es_id: u16, asc: &[u8]) -> Vec<u8> {
    let mut dec_spec = Vec::with_capacity(2 + asc.len());
    dec_spec.push(0x05);
    dec_spec.push(asc.len() as u8);
    dec_spec.extend_from_slice(asc);

    let dec_cfg_len = 13 + dec_spec.len();
    let mut dec_cfg = Vec::with_capacity(2 + dec_cfg_len);
    dec_cfg.push(0x04);
    dec_cfg.push(dec_cfg_len as u8);
    dec_cfg.push(0x40); // AAC-LC
    dec_cfg.push(0x15); // audio streamType
    dec_cfg.extend_from_slice(&[0x00, 0x00, 0x00]);
    dec_cfg.extend_from_slice(&REMIX_BITRATE_BPS.to_be_bytes());
    dec_cfg.extend_from_slice(&REMIX_BITRATE_BPS.to_be_bytes());
    dec_cfg.extend_from_slice(&dec_spec);

    let sl_cfg = [0x06_u8, 0x01, 0x02];
    let es_len = 3 + dec_cfg.len() + sl_cfg.len();
    let mut es = Vec::with_capacity(2 + es_len);
    es.push(0x03);
    es.push(es_len as u8);
    es.extend_from_slice(&es_id.to_be_bytes());
    es.push(0x00);
    es.extend_from_slice(&dec_cfg);
    es.extend_from_slice(&sl_cfg);

    let mut out = Vec::new();
    put_full_box(&mut out, b"esds", 0, 0, &es);
    out
}

fn build_m4a_moov(
    track: &DemuxedAudioTrack,
    sample_sizes: &[u32],
    deltas: &[u32],
    mdat_data_start: u64,
    use_co64: bool,
) -> Vec<u8> {
    let sr = track.sample_rate.max(8_000);
    let duration_units: u64 = deltas.iter().map(|&d| d as u64).sum();
    let duration_ms = (duration_units * 1_000) / sr as u64;
    let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

    // mvhd
    let mut mvhd_p = Vec::with_capacity(96);
    mvhd_p.extend_from_slice(&0_u32.to_be_bytes());
    mvhd_p.extend_from_slice(&0_u32.to_be_bytes());
    mvhd_p.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    mvhd_p.extend_from_slice(&(duration_ms.min(u32::MAX as u64) as u32).to_be_bytes());
    mvhd_p.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    mvhd_p.extend_from_slice(&0x0100_u16.to_be_bytes());
    mvhd_p.extend_from_slice(&0_u16.to_be_bytes());
    mvhd_p.extend_from_slice(&0_u32.to_be_bytes());
    mvhd_p.extend_from_slice(&0_u32.to_be_bytes());
    for m in matrix {
        mvhd_p.extend_from_slice(&m.to_be_bytes());
    }
    mvhd_p.extend_from_slice(&[0u8; 24]);
    mvhd_p.extend_from_slice(&2_u32.to_be_bytes()); // next_track_id
    let mut mvhd = Vec::new();
    put_full_box(&mut mvhd, b"mvhd", 0, 0, &mvhd_p);

    // tkhd (flags = 0x03 enabled | in_movie)
    let mut tkhd_p = Vec::with_capacity(80);
    tkhd_p.extend_from_slice(&0_u32.to_be_bytes());
    tkhd_p.extend_from_slice(&0_u32.to_be_bytes());
    tkhd_p.extend_from_slice(&1_u32.to_be_bytes()); // track_id = 1
    tkhd_p.extend_from_slice(&0_u32.to_be_bytes());
    tkhd_p.extend_from_slice(&(duration_ms.min(u32::MAX as u64) as u32).to_be_bytes());
    tkhd_p.extend_from_slice(&0_u32.to_be_bytes());
    tkhd_p.extend_from_slice(&0_u32.to_be_bytes());
    tkhd_p.extend_from_slice(&0_i16.to_be_bytes());
    tkhd_p.extend_from_slice(&0_i16.to_be_bytes()); // alternate_group
    tkhd_p.extend_from_slice(&0x0100_u16.to_be_bytes()); // volume = 1.0
    tkhd_p.extend_from_slice(&0_u16.to_be_bytes());
    for m in matrix {
        tkhd_p.extend_from_slice(&m.to_be_bytes());
    }
    tkhd_p.extend_from_slice(&0_u32.to_be_bytes()); // width
    tkhd_p.extend_from_slice(&0_u32.to_be_bytes()); // height
    let mut tkhd = Vec::new();
    put_full_box(&mut tkhd, b"tkhd", 0, 0x03, &tkhd_p);

    // edts -> elst
    let mut elst_p = Vec::with_capacity(16);
    elst_p.extend_from_slice(&1_u32.to_be_bytes());
    elst_p.extend_from_slice(&(duration_ms.min(u32::MAX as u64) as u32).to_be_bytes());
    elst_p.extend_from_slice(&0_i32.to_be_bytes());
    elst_p.extend_from_slice(&1_i16.to_be_bytes());
    elst_p.extend_from_slice(&0_i16.to_be_bytes());
    let mut elst = Vec::new();
    put_full_box(&mut elst, b"elst", 0, 0, &elst_p);
    let mut edts = Vec::new();
    put_box(&mut edts, b"edts", &elst);

    // mdhd
    let mut mdhd_p = Vec::with_capacity(20);
    mdhd_p.extend_from_slice(&0_u32.to_be_bytes());
    mdhd_p.extend_from_slice(&0_u32.to_be_bytes());
    mdhd_p.extend_from_slice(&sr.to_be_bytes());
    mdhd_p.extend_from_slice(&(duration_units.min(u32::MAX as u64) as u32).to_be_bytes());
    mdhd_p.extend_from_slice(&0x55C4_u16.to_be_bytes());
    mdhd_p.extend_from_slice(&0_u16.to_be_bytes());
    let mut mdhd = Vec::new();
    put_full_box(&mut mdhd, b"mdhd", 0, 0, &mdhd_p);

    // hdlr
    let name = if track.name.is_empty() {
        "Audio"
    } else {
        track.name.as_str()
    };
    let mut hdlr_p = Vec::with_capacity(21 + name.len());
    hdlr_p.extend_from_slice(&0_u32.to_be_bytes());
    hdlr_p.extend_from_slice(b"soun");
    hdlr_p.extend_from_slice(&[0u8; 12]);
    hdlr_p.extend_from_slice(name.as_bytes());
    hdlr_p.push(0);
    let mut hdlr = Vec::new();
    put_full_box(&mut hdlr, b"hdlr", 0, 0, &hdlr_p);

    // smhd + dinf
    let mut smhd = Vec::new();
    put_full_box(&mut smhd, b"smhd", 0, 0, &[0u8; 4]);
    let mut url_box = Vec::new();
    put_full_box(&mut url_box, b"url ", 0, 0x01, &[]);
    let mut dref_p = Vec::with_capacity(4 + url_box.len());
    dref_p.extend_from_slice(&1_u32.to_be_bytes());
    dref_p.extend_from_slice(&url_box);
    let mut dref = Vec::new();
    put_full_box(&mut dref, b"dref", 0, 0, &dref_p);
    let mut dinf = Vec::new();
    put_box(&mut dinf, b"dinf", &dref);

    // stsd (mp4a + esds)
    let asc = if track.audio_specific_config.is_empty() {
        build_aac_audio_specific_config(sr, track.channels.max(1))
    } else {
        track.audio_specific_config.clone()
    };
    let esds = build_m4a_esds(1, &asc);
    let mut mp4a_p = Vec::with_capacity(28 + esds.len());
    mp4a_p.extend_from_slice(&[0u8; 6]);
    mp4a_p.extend_from_slice(&1_u16.to_be_bytes());
    mp4a_p.extend_from_slice(&[0u8; 8]);
    mp4a_p.extend_from_slice(&track.channels.max(1).to_be_bytes());
    mp4a_p.extend_from_slice(&16_u16.to_be_bytes());
    mp4a_p.extend_from_slice(&0_u16.to_be_bytes());
    mp4a_p.extend_from_slice(&0_u16.to_be_bytes());
    mp4a_p.extend_from_slice(&(sr << 16).to_be_bytes());
    mp4a_p.extend_from_slice(&esds);
    let mut mp4a = Vec::new();
    put_box(&mut mp4a, b"mp4a", &mp4a_p);
    let mut stsd_p = Vec::with_capacity(4 + mp4a.len());
    stsd_p.extend_from_slice(&1_u32.to_be_bytes());
    stsd_p.extend_from_slice(&mp4a);
    let mut stsd = Vec::new();
    put_full_box(&mut stsd, b"stsd", 0, 0, &stsd_p);

    // stts
    let runs = rle_u32(deltas);
    let mut stts_p = Vec::with_capacity(4 + runs.len() * 8);
    stts_p.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, delta) in runs {
        stts_p.extend_from_slice(&count.to_be_bytes());
        stts_p.extend_from_slice(&delta.to_be_bytes());
    }
    let mut stts = Vec::new();
    put_full_box(&mut stts, b"stts", 0, 0, &stts_p);

    // stsc: all samples in a single chunk
    let mut stsc_p = Vec::with_capacity(16);
    stsc_p.extend_from_slice(&1_u32.to_be_bytes());
    stsc_p.extend_from_slice(&1_u32.to_be_bytes());
    stsc_p.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
    stsc_p.extend_from_slice(&1_u32.to_be_bytes());
    let mut stsc = Vec::new();
    put_full_box(&mut stsc, b"stsc", 0, 0, &stsc_p);

    // stsz
    let mut stsz_p = Vec::with_capacity(8 + sample_sizes.len() * 4);
    stsz_p.extend_from_slice(&0_u32.to_be_bytes());
    stsz_p.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
    for &sz in sample_sizes {
        stsz_p.extend_from_slice(&sz.to_be_bytes());
    }
    let mut stsz = Vec::new();
    put_full_box(&mut stsz, b"stsz", 0, 0, &stsz_p);

    // stco / co64
    let mut offset_box = Vec::new();
    if use_co64 {
        let mut p = Vec::with_capacity(12);
        p.extend_from_slice(&1_u32.to_be_bytes());
        p.extend_from_slice(&mdat_data_start.to_be_bytes());
        put_full_box(&mut offset_box, b"co64", 0, 0, &p);
    } else {
        let mut p = Vec::with_capacity(8);
        p.extend_from_slice(&1_u32.to_be_bytes());
        p.extend_from_slice(&(mdat_data_start as u32).to_be_bytes());
        put_full_box(&mut offset_box, b"stco", 0, 0, &p);
    }

    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&stsd);
    stbl_p.extend_from_slice(&stts);
    stbl_p.extend_from_slice(&stsc);
    stbl_p.extend_from_slice(&stsz);
    stbl_p.extend_from_slice(&offset_box);
    let mut stbl = Vec::new();
    put_box(&mut stbl, b"stbl", &stbl_p);

    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&smhd);
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&stbl);
    let mut minf = Vec::new();
    put_box(&mut minf, b"minf", &minf_p);

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&minf);
    let mut mdia = Vec::new();
    put_box(&mut mdia, b"mdia", &mdia_p);

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&tkhd);
    trak_p.extend_from_slice(&edts);
    trak_p.extend_from_slice(&mdia);
    let mut trak = Vec::new();
    put_box(&mut trak, b"trak", &trak_p);

    let mut moov_p = Vec::new();
    moov_p.extend_from_slice(&mvhd);
    moov_p.extend_from_slice(&trak);
    let mut moov = Vec::new();
    put_box(&mut moov, b"moov", &moov_p);
    moov
}

pub(crate) fn build_m4a_bytes_from_track(track: &DemuxedAudioTrack) -> Result<Vec<u8>, MediaError> {
    if track.packets.is_empty() {
        return Err(MediaError::Other(format!(
            "Audio track {} ({}) has no samples",
            track.track_id, track.name
        )));
    }

    let mut ftyp_p = Vec::with_capacity(20);
    ftyp_p.extend_from_slice(b"M4A ");
    ftyp_p.extend_from_slice(&0_u32.to_be_bytes());
    ftyp_p.extend_from_slice(b"M4A ");
    ftyp_p.extend_from_slice(b"mp42");
    ftyp_p.extend_from_slice(b"isom");
    let mut ftyp = Vec::with_capacity(28);
    put_box(&mut ftyp, b"ftyp", &ftyp_p);

    let mut sample_sizes = Vec::with_capacity(track.packets.len());
    let mut total_payload = 0u64;
    for pkt in &track.packets {
        sample_sizes.push(pkt.data.len() as u32);
        total_payload += pkt.data.len() as u64;
    }
    let deltas = if track.sample_deltas.len() == track.packets.len() {
        track.sample_deltas.clone()
    } else {
        vec![1_024u32; track.packets.len()]
    };

    let use_large_mdat = (8 + total_payload) > u32::MAX as u64;
    let mdat_hdr_len = if use_large_mdat { 16u64 } else { 8u64 };

    let probe_moov = build_m4a_moov(track, &sample_sizes, &deltas, 0, false);
    let est_max = ftyp.len() as u64 + probe_moov.len() as u64 + mdat_hdr_len + total_payload;
    let use_co64 = est_max > u32::MAX as u64;
    let moov_measured = if use_co64 {
        build_m4a_moov(track, &sample_sizes, &deltas, 0, true)
    } else {
        probe_moov
    };

    let mdat_data_start = ftyp.len() as u64 + moov_measured.len() as u64 + mdat_hdr_len;
    let moov = build_m4a_moov(track, &sample_sizes, &deltas, mdat_data_start, use_co64);
    debug_assert_eq!(moov.len(), moov_measured.len());

    let mut out = Vec::with_capacity((mdat_data_start + total_payload) as usize);
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    if use_large_mdat {
        out.extend_from_slice(&1_u32.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&(16 + total_payload).to_be_bytes());
    } else {
        out.extend_from_slice(&((8 + total_payload) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
    }
    for pkt in &track.packets {
        out.extend_from_slice(&pkt.data);
    }
    Ok(out)
}

/// Extract a single audio track from `src_mp4` into a valid standalone `.m4a` byte buffer.
///
/// Matches `track_id` against each audio track's MP4 `tkhd` `track_id`, falling back to
/// a 1-based audio track index if no exact `tkhd` ID matches.
pub fn extract_audio_track_m4a(src_mp4: &Path, track_id: u32) -> Result<Vec<u8>, MediaError> {
    let bytes = fs::read(src_mp4)
        .map_err(|e| MediaError::Other(format!("Failed to read source MP4: {e}")))?;
    let demuxed = demux_mp4_bytes(&bytes)?;
    if demuxed.audio_tracks.is_empty() {
        return Err(MediaError::Other(
            "Source MP4 contains no audio tracks".to_string(),
        ));
    }

    let track = demuxed
        .audio_tracks
        .iter()
        .find(|t| t.track_id == track_id)
        .or_else(|| {
            if track_id >= 1 {
                demuxed.audio_tracks.get((track_id - 1) as usize)
            } else {
                None
            }
        })
        .ok_or_else(|| {
            MediaError::Other(format!(
                "Audio track {track_id} not found in {:?}",
                src_mp4
            ))
        })?;

    build_m4a_bytes_from_track(track)
}

// ---------------------------------------------------------------------------
// Segment normalization & video/audio slicing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ResolvedSegment {
    src_start_ms: u64,
    src_end_ms: u64,
    dst_offset_ms: u64,
}

fn normalize_segments(opts: &TrimEditOptions, source_duration_ms: u64) -> Result<Vec<(u64, u64)>, MediaError> {
    let raw = if !opts.segments.is_empty() {
        opts.segments.clone()
    } else {
        vec![(opts.start_ms, opts.end_ms)]
    };

    let mut valid: Vec<(u64, u64)> = raw
        .into_iter()
        .filter_map(|(s, e)| {
            let cs = s.min(source_duration_ms);
            let ce = e.min(source_duration_ms);
            if ce > cs {
                Some((cs, ce))
            } else {
                None
            }
        })
        .collect();

    if valid.is_empty() {
        return Err(MediaError::InvalidWindow(
            "No valid trim segment within source MP4 duration".to_string(),
        ));
    }

    valid.sort_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(valid.len());
    for (s, e) in valid {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    Ok(merged)
}

fn slice_video_segments(
    video: &DemuxedVideoTrack,
    segments: &[(u64, u64)],
) -> Result<(Vec<EncodedVideoPacket>, Vec<ResolvedSegment>, u64), MediaError> {
    if video.packets.is_empty() {
        return Err(MediaError::InvalidWindow(
            "Source MP4 contains zero video packets".to_string(),
        ));
    }

    // Snap each segment start back to the nearest keyframe at or before seg_start_ms,
    // merging segments whose snapped ranges overlap to guarantee monotonic timestamps.
    let mut snapped: Vec<(usize, usize, u64, u64)> = Vec::new();
    for &(seg_start, seg_end) in segments {
        let kf_idx = video
            .packets
            .iter()
            .enumerate()
            .rev()
            .find(|(_, p)| p.is_keyframe && p.pts_ms <= seg_start)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        let kf_pts = video.packets[kf_idx].pts_ms;

        let mut end_idx = video
            .packets
            .iter()
            .enumerate()
            .rev()
            .find(|(_, p)| p.pts_ms <= seg_end)
            .map(|(idx, _)| idx)
            .unwrap_or(kf_idx);
        if end_idx < kf_idx {
            end_idx = kf_idx;
        }
        let actual_end = video.packets[end_idx]
            .pts_ms
            .saturating_add(video.packets[end_idx].duration_ms as u64);

        if let Some(last) = snapped.last_mut() {
            if kf_idx <= last.1 + 1 {
                last.1 = last.1.max(end_idx);
                last.3 = last.3.max(actual_end);
                continue;
            }
        }
        snapped.push((kf_idx, end_idx, kf_pts, actual_end));
    }

    let mut out_packets = Vec::new();
    let mut resolved = Vec::with_capacity(snapped.len());
    let mut dst_cursor_ms = 0u64;

    for (start_idx, end_idx, actual_start, actual_end) in snapped {
        // Guard against any packet whose DTS slightly precedes the snapped keyframe PTS (B-frames).
        let base_ms = video.packets[start_idx..=end_idx]
            .iter()
            .map(|p| p.dts_ms.min(p.pts_ms))
            .min()
            .unwrap_or(actual_start);

        resolved.push(ResolvedSegment {
            src_start_ms: base_ms,
            src_end_ms: actual_end,
            dst_offset_ms: dst_cursor_ms,
        });

        let mut seg_max_end = dst_cursor_ms;
        for pkt in &video.packets[start_idx..=end_idx] {
            let new_pts = dst_cursor_ms + pkt.pts_ms.saturating_sub(base_ms);
            let new_dts = dst_cursor_ms + pkt.dts_ms.saturating_sub(base_ms);
            let end = new_pts.saturating_add(pkt.duration_ms as u64);
            if end > seg_max_end {
                seg_max_end = end;
            }
            out_packets.push(EncodedVideoPacket {
                pts_ms: new_pts,
                dts_ms: new_dts,
                duration_ms: pkt.duration_ms,
                is_keyframe: pkt.is_keyframe,
                codec: pkt.codec,
                data: pkt.data.clone(),
            });
        }
        dst_cursor_ms = seg_max_end;
    }

    Ok((out_packets, resolved, dst_cursor_ms))
}

fn find_default_audio_index(tracks: &[DemuxedAudioTrack]) -> Option<usize> {
    if tracks.is_empty() {
        return None;
    }
    tracks
        .iter()
        .position(|t| t.name.eq_ignore_ascii_case("Mixed Audio"))
        .or_else(|| tracks.iter().rposition(|t| t.is_enabled))
        .or(Some(tracks.len() - 1))
}

fn order_tracks_mixed_first(mut tracks: Vec<AudioTrack>, default_name_or_idx: Option<usize>) -> Vec<AudioTrack> {
    if tracks.len() <= 1 {
        return tracks;
    }
    let idx = tracks
        .iter()
        .position(|t| t.name.eq_ignore_ascii_case("Mixed Audio"))
        .or(default_name_or_idx)
        .unwrap_or(0);
    if idx > 0 && idx < tracks.len() {
        let default_track = tracks.remove(idx);
        tracks.insert(0, default_track);
    }
    tracks
}

fn slice_audio_tracks_lossless(
    tracks: &[DemuxedAudioTrack],
    resolved_segments: &[ResolvedSegment],
) -> Vec<AudioTrack> {
    let default_idx = find_default_audio_index(tracks);
    let mut out = Vec::with_capacity(tracks.len());
    for t in tracks {
        let mut at = AudioTrack::new(
            t.track_id.min(u8::MAX as u32) as u8,
            t.name.clone(),
            t.sample_rate,
            t.channels,
            AudioCodec::Aac,
            t.audio_specific_config.clone(),
        );
        for seg in resolved_segments {
            for pkt in &t.packets {
                if pkt.pts_ms >= seg.src_start_ms && pkt.pts_ms < seg.src_end_ms {
                    let mut p = pkt.clone();
                    p.pts_ms = seg.dst_offset_ms + pkt.pts_ms.saturating_sub(seg.src_start_ms);
                    at.packets.push(p);
                }
            }
        }
        out.push(at);
    }
    order_tracks_mixed_first(out, default_idx)
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn needs_audio_remix(opts: &TrimEditOptions) -> bool {
    opts.apply_mic_noise_gate
        || opts
            .audio_edits
            .iter()
            .any(|e| e.muted || e.gain_pct != 100)
}

/// Non-destructively trim, split-cut, and optionally remix audio tracks of an MP4 file.
///
/// - Rejects `src_mp4 == dst_mp4` so the source file is never overwritten.
/// - Snaps each segment start back to the nearest video keyframe for lossless video cuts.
/// - Preserves `"Mixed Audio"` at index 0 of `ClipSlice.audio_tracks` so `mp4_writer`
///   places it last for Windows Media Foundation's LIFO track selection.
/// - Uses lossless AAC packet slicing when no gain/mute/noise-gate edits are requested,
///   and Windows Media Foundation PCM decode -> process -> AAC re-encode when remixing.
pub fn trim_and_mix_mp4(
    src_mp4: &Path,
    dst_mp4: &Path,
    opts: &TrimEditOptions,
) -> Result<WriteSummary, MediaError> {
    if paths_refer_to_same_file(src_mp4, dst_mp4) {
        return Err(MediaError::InvalidWindow(
            "trim_and_mix_mp4 is non-destructive: src_mp4 and dst_mp4 must differ".to_string(),
        ));
    }

    let src_bytes = fs::read(src_mp4)
        .map_err(|e| MediaError::Other(format!("Failed to read source MP4: {e}")))?;
    let demuxed = demux_mp4_bytes(&src_bytes)?;
    let segments = normalize_segments(opts, demuxed.duration_ms)?;
    let (video_packets, resolved_segments, total_duration_ms) =
        slice_video_segments(&demuxed.video, &segments)?;

    let audio_tracks = if needs_audio_remix(opts) && !demuxed.audio_tracks.is_empty() {
        remix_audio_tracks(&demuxed.audio_tracks, &resolved_segments, opts)
    } else {
        slice_audio_tracks_lossless(&demuxed.audio_tracks, &resolved_segments)
    };

    let slice = ClipSlice {
        window: ClipWindow::new(total_duration_ms, total_duration_ms, 0),
        actual_start_ms: 0,
        actual_end_ms: total_duration_ms,
        width: demuxed.video.width,
        height: demuxed.video.height,
        sps: demuxed.video.sps,
        pps: demuxed.video.pps,
        video_packets,
        audio_tracks,
    };

    write_mp4(&slice, dst_mp4)
}

#[cfg(windows)]
fn remix_audio_tracks(
    tracks: &[DemuxedAudioTrack],
    resolved_segments: &[ResolvedSegment],
    opts: &TrimEditOptions,
) -> Vec<AudioTrack> {
    match win::remix_tracks_mf(tracks, resolved_segments, opts) {
        Ok(remixed) => remixed,
        Err(err) => {
            tracing::warn!(
                "MF audio remix failed ({err}); falling back to lossless AAC slicing"
            );
            slice_audio_tracks_lossless(tracks, resolved_segments)
        }
    }
}

#[cfg(not(windows))]
fn remix_audio_tracks(
    tracks: &[DemuxedAudioTrack],
    resolved_segments: &[ResolvedSegment],
    _opts: &TrimEditOptions,
) -> Vec<AudioTrack> {
    tracing::warn!("MF audio remix is only supported on Windows; using lossless AAC slicing");
    slice_audio_tracks_lossless(tracks, resolved_segments)
}

#[cfg(windows)]
mod win {
    use std::io::Write;
    use std::ptr;

    use windows::core::HSTRING;
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaType, MFCreateMediaType, MFCreateSourceReaderFromURL, MFAudioFormat_PCM,
        MFMediaType_Audio, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
        MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
        MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    };

    use super::*;
    use crate::audio::mixer::NoiseGate;
    use crate::encode::mf_video::win_guard_helper::MfGuardToken;
    use crate::encode::{AudioEncoderConfig, MfAudioEncoder};
    use crate::PipelineNode;

    struct TempM4aGuard(std::path::PathBuf);
    impl Drop for TempM4aGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn decode_track_to_pcm_i16(track: &DemuxedAudioTrack) -> Result<Vec<i16>, MediaError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let m4a_bytes = build_m4a_bytes_from_track(track)?;
        let tmp_path = std::env::temp_dir().join(format!(
            "pris_remix_t{}_{}_{}.m4a",
            track.track_id,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _tmp_guard = TempM4aGuard(tmp_path.clone());
        {
            let mut file = fs::File::create(&tmp_path)
                .map_err(|e| MediaError::Other(format!("Failed to create temp M4A: {e}")))?;
            file.write_all(&m4a_bytes)
                .map_err(|e| MediaError::Other(format!("Failed to write temp M4A: {e}")))?;
            file.flush()
                .map_err(|e| MediaError::Other(format!("Failed to flush temp M4A: {e}")))?;
        }

        let _guard = MfGuardToken::new()?;
        let path_str = HSTRING::from(tmp_path.as_os_str());
        let reader = unsafe { MFCreateSourceReaderFromURL(&path_str, None) }
            .map_err(|e| MediaError::Other(format!("MFCreateSourceReaderFromURL failed: {e}")))?;

        let pcm_type: IMFMediaType = unsafe { MFCreateMediaType() }
            .map_err(|e| MediaError::Other(format!("MFCreateMediaType failed: {e}")))?;
        let block_align = REMIX_CHANNELS * 2;
        let avg_bytes = REMIX_SAMPLE_RATE * block_align as u32;
        unsafe {
            pcm_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            pcm_type
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            pcm_type
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            pcm_type
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, REMIX_SAMPLE_RATE)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            pcm_type
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, REMIX_CHANNELS as u32)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            pcm_type
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align as u32)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            pcm_type
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            reader
                .SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    None,
                    &pcm_type,
                )
                .map_err(|e| MediaError::Other(format!("SetCurrentMediaType PCM failed: {e}")))?;
        }

        let mut samples_out: Vec<i16> = Vec::new();
        loop {
            let mut flags = 0u32;
            let mut sample = None;
            unsafe {
                reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        None,
                        Some(&mut sample),
                    )
                    .map_err(|e| MediaError::Other(format!("ReadSample audio failed: {e}")))?;
            }
            if let Some(s) = sample {
                let contig = unsafe { s.ConvertToContiguousBuffer() }
                    .map_err(|e| MediaError::Other(e.to_string()))?;
                let mut ptr_buf: *mut u8 = ptr::null_mut();
                let mut len = 0u32;
                unsafe {
                    contig
                        .Lock(&mut ptr_buf, None, Some(&mut len))
                        .map_err(|e| MediaError::Other(e.to_string()))?;
                }
                let sample_count = (len as usize) / 2;
                if sample_count > 0 && !ptr_buf.is_null() {
                    let bytes = unsafe { std::slice::from_raw_parts(ptr_buf, sample_count * 2) };
                    samples_out.reserve(sample_count);
                    for &chunk in bytes.as_chunks::<2>().0 {
                        samples_out.push(i16::from_le_bytes(chunk));
                    }
                }
                unsafe {
                    let _ = contig.Unlock();
                }
            }
            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
        }

        if samples_out.is_empty() {
            return Err(MediaError::Other(format!(
                "Decoded zero PCM samples for audio track {}",
                track.track_id
            )));
        }
        Ok(samples_out)
    }

    fn slice_pcm_segments(pcm: &[i16], segments: &[ResolvedSegment]) -> Vec<i16> {
        let ch = REMIX_CHANNELS as usize;
        let sr = REMIX_SAMPLE_RATE as u64;
        let mut out = Vec::new();
        for seg in segments {
            let start_frame = ((seg.src_start_ms * sr) / 1_000) as usize;
            let end_frame = ((seg.src_end_ms * sr) / 1_000) as usize;
            let start_idx = (start_frame * ch).min(pcm.len());
            let end_idx = (end_frame * ch).min(pcm.len());
            if end_idx > start_idx {
                out.extend_from_slice(&pcm[start_idx..end_idx]);
            }
        }
        out
    }

    fn apply_gain_and_mute(pcm: &mut [i16], edit: Option<&TrackGainEdit>) {
        let Some(e) = edit else {
            return;
        };
        if e.muted || e.gain_pct == 0 {
            pcm.fill(0);
            return;
        }
        if e.gain_pct == 100 {
            return;
        }
        let gain = e.gain_pct as f32 / 100.0;
        for s in pcm.iter_mut() {
            let scaled = (*s as f32 * gain).round();
            *s = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        }
    }

    fn encode_pcm_track(
        track_id: u8,
        name: &str,
        pcm: &[i16],
    ) -> Result<AudioTrack, MediaError> {
        let cfg = AudioEncoderConfig {
            sample_rate: REMIX_SAMPLE_RATE,
            channels: REMIX_CHANNELS,
            bitrate_bps: REMIX_BITRATE_BPS,
            codec: AudioCodec::Aac,
        };
        let mut enc = MfAudioEncoder::new(cfg);
        enc.start()?;
        let chunk_frames = 1_024usize;
        let chunk_samples = chunk_frames * REMIX_CHANNELS as usize;
        let mut packets = Vec::new();
        let mut frame_cursor = 0u64;
        for chunk in pcm.chunks(chunk_samples) {
            let pts_ms = (frame_cursor * 1_000) / REMIX_SAMPLE_RATE as u64;
            if chunk.len() == chunk_samples {
                packets.extend(enc.encode_pcm_i16(track_id, chunk, pts_ms)?);
            } else {
                let mut padded = vec![0i16; chunk_samples];
                padded[..chunk.len()].copy_from_slice(chunk);
                packets.extend(enc.encode_pcm_i16(track_id, &padded, pts_ms)?);
            }
            frame_cursor += chunk_frames as u64;
        }
        packets.extend(enc.flush(track_id)?);
        let asc = enc.audio_specific_config().to_vec();
        enc.stop()?;

        let mut track = AudioTrack::new(
            track_id,
            name.to_string(),
            REMIX_SAMPLE_RATE,
            REMIX_CHANNELS,
            AudioCodec::Aac,
            asc,
        );
        track.packets = packets;
        Ok(track)
    }

    pub fn remix_tracks_mf(
        tracks: &[DemuxedAudioTrack],
        resolved_segments: &[ResolvedSegment],
        opts: &TrimEditOptions,
    ) -> Result<Vec<AudioTrack>, MediaError> {
        // Identify the existing "Mixed Audio" track (if there are also isolated tracks).
        let mixed_idx = if tracks.len() > 1 {
            tracks
                .iter()
                .position(|t| t.name.eq_ignore_ascii_case("Mixed Audio"))
        } else {
            None
        };

        let mut isolated_processed: Vec<(u8, String, Vec<i16>)> = Vec::new();
        let mut max_len = 0usize;

        for (idx, t) in tracks.iter().enumerate() {
            if Some(idx) == mixed_idx {
                continue;
            }
            let full_pcm = decode_track_to_pcm_i16(t)?;
            let mut sliced_pcm = slice_pcm_segments(&full_pcm, resolved_segments);

            let is_mic = t.name.to_ascii_lowercase().contains("mic");
            if opts.apply_mic_noise_gate && is_mic {
                sliced_pcm = NoiseGate::apply_noise_gate_i16(
                    &sliced_pcm,
                    REMIX_SAMPLE_RATE,
                    REMIX_CHANNELS,
                    opts.mic_noise_gate_threshold_db,
                );
            }

            let edit = opts
                .audio_edits
                .iter()
                .find(|e| e.track_id as u32 == t.track_id);
            apply_gain_and_mute(&mut sliced_pcm, edit);

            max_len = max_len.max(sliced_pcm.len());
            isolated_processed.push((t.track_id.min(u8::MAX as u32) as u8, t.name.clone(), sliced_pcm));
        }

        if isolated_processed.is_empty() {
            return Err(MediaError::Other("No isolated audio tracks to remix".to_string()));
        }

        // Single audio track case: re-encode the processed track directly.
        if tracks.len() == 1 {
            let (tid, name, pcm) = &isolated_processed[0];
            return Ok(vec![encode_pcm_track(*tid, name, pcm)?]);
        }

        // Sum processed isolated tracks into a fresh "Mixed Audio" PCM buffer (clamped i16).
        let mut mixed_pcm = vec![0i32; max_len];
        for (_, _, pcm) in &isolated_processed {
            for (dst, &s) in mixed_pcm.iter_mut().zip(pcm.iter()) {
                *dst += s as i32;
            }
        }
        let mixed_i16: Vec<i16> = mixed_pcm
            .into_iter()
            .map(|v| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
            .collect();

        let mixed_track_id = mixed_idx
            .map(|i| tracks[i].track_id.min(u8::MAX as u32) as u8)
            .unwrap_or(1);
        let mixed_name = mixed_idx
            .map(|i| tracks[i].name.as_str())
            .unwrap_or("Mixed Audio");

        // Place "Mixed Audio" at index 0 so mp4_writer places it LAST for Windows Media Foundation.
        let mut out = Vec::with_capacity(isolated_processed.len() + 1);
        out.push(encode_pcm_track(mixed_track_id, mixed_name, &mixed_i16)?);
        for (tid, name, pcm) in &isolated_processed {
            out.push(encode_pcm_track(*tid, name, pcm)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::SyntheticMediaEncoder;
    use crate::mux::{build_mp4_bytes, inspect_mp4, inspect_mp4_bytes};

    fn make_synthetic_multitrack_mp4(duration_ms: u64) -> Vec<u8> {
        let mut enc = SyntheticMediaEncoder::new(640, 360, 30, 30);
        let (video_packets, a1) = enc.generate_sequence(duration_ms, &[1]);
        let a2: Vec<EncodedAudioPacket> = a1
            .iter()
            .cloned()
            .map(|mut p| {
                p.track_id = 2;
                p
            })
            .collect();
        let a3: Vec<EncodedAudioPacket> = a1
            .iter()
            .cloned()
            .map(|mut p| {
                p.track_id = 3;
                p
            })
            .collect();

        let mut mixed = AudioTrack::new(
            1,
            "Mixed Audio",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        mixed.packets = a1;

        let mut game = AudioTrack::new(
            2,
            "Game Audio",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        game.packets = a2;

        let mut mic = AudioTrack::new(
            3,
            "Microphone",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        mic.packets = a3;

        let slice = ClipSlice {
            window: ClipWindow::new(duration_ms, duration_ms, 0),
            actual_start_ms: 0,
            actual_end_ms: duration_ms,
            width: enc.width(),
            height: enc.height(),
            sps: Some(enc.sps().to_vec()),
            pps: Some(enc.pps().to_vec()),
            video_packets,
            audio_tracks: vec![mixed, game, mic],
        };
        build_mp4_bytes(&slice).expect("build_mp4_bytes")
    }

    #[test]
    fn roundtrip_demux_single_trim_and_split_cut() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.mp4");
        let dst_trim = dir.path().join("trimmed.mp4");
        let dst_split = dir.path().join("split.mp4");

        let original_bytes = make_synthetic_multitrack_mp4(10_000);
        fs::write(&src, &original_bytes).unwrap();

        // Non-destructive guard: src == dst must fail.
        let same_err = trim_and_mix_mp4(
            &src,
            &src,
            &TrimEditOptions {
                start_ms: 1_000,
                end_ms: 5_000,
                ..Default::default()
            },
        );
        assert!(same_err.is_err());

        // Single trim [2s, 7s]
        let summary = trim_and_mix_mp4(
            &src,
            &dst_trim,
            &TrimEditOptions {
                start_ms: 2_000,
                end_ms: 7_000,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(summary.video_samples > 0);
        assert_eq!(summary.audio_tracks, 3);

        // Source bytes untouched
        assert_eq!(fs::read(&src).unwrap(), original_bytes);

        let info_trim = inspect_mp4(&dst_trim).unwrap();
        assert!(info_trim.valid, "trim errors: {:?}", info_trim.errors);
        assert_eq!(info_trim.audio_tracks.len(), 3);
        assert_eq!(
            info_trim.audio_tracks.last().unwrap().handler_name,
            "Mixed Audio"
        );
        assert!(
            (4_000..=6_100).contains(&info_trim.duration_ms),
            "expected ~5000ms (±1 GOP), got {}ms",
            info_trim.duration_ms
        );
        assert!(
            info_trim.av_sync_drift_ms <= 40,
            "trim A/V drift {}ms > 40ms",
            info_trim.av_sync_drift_ms
        );

        // 2-segment split cut: [1s, 3s] + [6s, 8s] -> ~4s total
        let _ = trim_and_mix_mp4(
            &src,
            &dst_split,
            &TrimEditOptions {
                segments: vec![(6_000, 8_000), (1_000, 3_000)],
                ..Default::default()
            },
        )
        .unwrap();
        let info_split = inspect_mp4(&dst_split).unwrap();
        assert!(info_split.valid, "split errors: {:?}", info_split.errors);
        assert_eq!(info_split.audio_tracks.len(), 3);
        assert!(
            (3_000..=6_100).contains(&info_split.duration_ms),
            "expected ~4000ms (±1 GOP), got {}ms",
            info_split.duration_ms
        );
        assert!(
            info_split.av_sync_drift_ms <= 40,
            "split A/V drift {}ms > 40ms",
            info_split.av_sync_drift_ms
        );
    }

    #[test]
    fn extract_audio_track_m4a_produces_valid_isobmff_for_each_track() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("multi.mp4");
        let bytes = make_synthetic_multitrack_mp4(3_000);
        fs::write(&src, &bytes).unwrap();

        let src_info = inspect_mp4_bytes(&bytes).unwrap();
        assert_eq!(src_info.audio_tracks.len(), 3);

        for t in &src_info.audio_tracks {
            let m4a = extract_audio_track_m4a(&src, t.track_id).unwrap();
            let top = iter_boxes(&m4a).unwrap();
            assert!(find_child(&top, b"ftyp").is_some(), "missing ftyp");
            assert!(find_child(&top, b"moov").is_some(), "missing moov");
            assert!(find_child(&top, b"mdat").is_some(), "missing mdat");
            let ftyp = find_child(&top, b"ftyp").unwrap();
            assert_eq!(&ftyp.payload[0..4], b"M4A ");
        }
    }

    #[test]
    fn remix_fallback_succeeds_on_synthetic_aac() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src_remix.mp4");
        let dst = dir.path().join("dst_remix.mp4");
        fs::write(&src, make_synthetic_multitrack_mp4(4_000)).unwrap();

        let info = inspect_mp4(&src).unwrap();
        let mic_id = info
            .audio_tracks
            .iter()
            .find(|t| t.handler_name == "Microphone")
            .unwrap()
            .track_id as u8;

        let summary = trim_and_mix_mp4(
            &src,
            &dst,
            &TrimEditOptions {
                start_ms: 500,
                end_ms: 3_500,
                audio_edits: vec![TrackGainEdit {
                    track_id: mic_id,
                    gain_pct: 50,
                    muted: false,
                }],
                apply_mic_noise_gate: true,
                mic_noise_gate_threshold_db: -35,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(summary.video_samples > 0);
        let out_info = inspect_mp4(&dst).unwrap();
        assert!(out_info.valid, "errors: {:?}", out_info.errors);
    }
}
