use std::fs;
use std::path::Path;

use crate::encode::is_high_profile_idc;
use crate::MediaError;

/// Parsed metadata for a video track inside an ISO-BMFF MP4 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrackInfo {
    pub track_id: u32,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub timescale: u32,
    pub duration_ms: u64,
    pub sample_count: u32,
    pub keyframe_count: u32,
    pub has_avcc: bool,
    pub avcc_valid: bool,
    pub has_inband_sps_pps: bool,
    pub min_delta_ms: u32,
    pub max_delta_ms: u32,
    pub avg_fps_x100: u32,
}

/// Parsed metadata for an audio track inside an ISO-BMFF MP4 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackInfo {
    pub track_id: u32,
    pub handler_name: String,
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub timescale: u32,
    pub duration_ms: u64,
    pub sample_count: u32,
    pub has_esds: bool,
}

/// Result of inspecting an MP4 container with the pure-Rust ISO-BMFF box parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Inspection {
    pub valid: bool,
    pub has_ftyp: bool,
    pub has_moov: bool,
    pub has_mdat: bool,
    pub major_brand: String,
    pub file_size: u64,
    pub duration_ms: u64,
    pub video_tracks: Vec<VideoTrackInfo>,
    pub audio_tracks: Vec<AudioTrackInfo>,
    pub av_sync_drift_ms: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct Mp4Box<'a> {
    fourcc: [u8; 4],
    payload: &'a [u8],
}

fn read_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off + 2)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off + 4)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off + 8)?;
    Some(u64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn iter_boxes(data: &[u8]) -> Result<Vec<Mp4Box<'_>>, String> {
    let mut boxes = Vec::new();
    let mut off = 0usize;
    while off < data.len() {
        if off + 8 > data.len() {
            return Err(format!("Truncated box header at offset {off}"));
        }
        let size32 = read_u32(data, off).unwrap() as usize;
        let fourcc: [u8; 4] = [data[off + 4], data[off + 5], data[off + 6], data[off + 7]];
        let (header_len, total_size) = if size32 == 1 {
            if off + 16 > data.len() {
                return Err(format!("Truncated 64-bit box header at offset {off}"));
            }
            let size64 = read_u64(data, off + 8).unwrap() as usize;
            (16usize, size64)
        } else if size32 == 0 {
            (8usize, data.len() - off)
        } else {
            (8usize, size32)
        };

        if total_size < header_len || off + total_size > data.len() {
            return Err(format!(
                "Invalid box size {total_size} for {:?} at offset {off} (remaining {})",
                std::str::from_utf8(&fourcc).unwrap_or("????"),
                data.len() - off
            ));
        }

        boxes.push(Mp4Box {
            fourcc,
            payload: &data[off + header_len..off + total_size],
        });
        off += total_size;
    }
    Ok(boxes)
}

fn find_child<'a>(boxes: &'a [Mp4Box<'a>], name: &[u8; 4]) -> Option<Mp4Box<'a>> {
    boxes.iter().copied().find(|b| &b.fourcc == name)
}

fn parse_mvhd_duration_ms(payload: &[u8]) -> Option<u64> {
    let version = *payload.first()?;
    if version == 0 {
        let timescale = read_u32(payload, 12)? as u64;
        let duration = read_u32(payload, 16)? as u64;
        Some((duration * 1_000).checked_div(timescale).unwrap_or(0))
    } else {
        let timescale = read_u32(payload, 20)? as u64;
        let duration = read_u64(payload, 24)?;
        Some((duration * 1_000).checked_div(timescale).unwrap_or(0))
    }
}

fn validate_avcc_payload(payload: &[u8]) -> (bool, usize) {
    if payload.len() < 7 || payload[0] != 1 {
        return (false, 4);
    }
    let profile_idc = payload[1];
    let len_minus_one = (payload[4] & 0x03) as usize;
    let nal_length_size = len_minus_one + 1;
    let num_sps = (payload[5] & 0x1F) as usize;
    if num_sps == 0 {
        return (false, nal_length_size);
    }

    let mut pos = 6usize;
    for _ in 0..num_sps {
        let Some(sps_len) = read_u16(payload, pos) else {
            return (false, nal_length_size);
        };
        pos += 2;
        if pos + sps_len as usize > payload.len() {
            return (false, nal_length_size);
        }
        pos += sps_len as usize;
    }

    let Some(&num_pps) = payload.get(pos) else {
        return (false, nal_length_size);
    };
    pos += 1;
    for _ in 0..num_pps {
        let Some(pps_len) = read_u16(payload, pos) else {
            return (false, nal_length_size);
        };
        pos += 2;
        if pos + pps_len as usize > payload.len() {
            return (false, nal_length_size);
        }
        pos += pps_len as usize;
    }

    if is_high_profile_idc(profile_idc) && payload.len() < pos + 4 {
        return (false, nal_length_size);
    }

    (nal_length_size == 4, nal_length_size)
}

fn parse_stts_stats(stts_payload: &[u8], timescale: u32) -> (u32, u32, u32) {
    if timescale == 0 {
        return (0, 0, 0);
    }
    let entry_count = read_u32(stts_payload, 4).unwrap_or(0) as usize;
    let mut min_delta_ms = u32::MAX;
    let mut max_delta_ms = 0u32;
    let mut total_samples = 0u64;
    let mut total_delta_units = 0u64;

    for i in 0..entry_count {
        let Some(count) = read_u32(stts_payload, 8 + i * 8) else {
            break;
        };
        let Some(delta) = read_u32(stts_payload, 12 + i * 8) else {
            break;
        };
        if count == 0 {
            continue;
        }
        let delta_ms = (((delta as u64) * 1_000) + (timescale as u64 / 2)) / timescale as u64;
        let delta_ms_u32 = delta_ms.min(u32::MAX as u64) as u32;
        min_delta_ms = min_delta_ms.min(delta_ms_u32);
        max_delta_ms = max_delta_ms.max(delta_ms_u32);
        total_samples += count as u64;
        total_delta_units += count as u64 * delta as u64;
    }

    if total_samples == 0 {
        return (0, 0, 0);
    }
    let avg_fps_x100 = (total_samples * timescale as u64 * 100)
        .checked_div(total_delta_units)
        .map(|v| v.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    (min_delta_ms, max_delta_ms, avg_fps_x100)
}

fn sample_contains_sps_or_pps(sample: &[u8], nal_length_size: usize) -> bool {
    let mut off = 0usize;
    while off + nal_length_size <= sample.len() {
        let nalu_len = match nal_length_size {
            4 => read_u32(sample, off).unwrap_or(0) as usize,
            2 => read_u16(sample, off).unwrap_or(0) as usize,
            1 => sample[off] as usize,
            _ => return false,
        };
        off += nal_length_size;
        if nalu_len == 0 || off + nalu_len > sample.len() {
            break;
        }
        let nal_type = sample[off] & 0x1F;
        if nal_type == 7 || nal_type == 8 {
            return true;
        }
        off += nalu_len;
    }
    false
}

fn detect_inband_sps_pps(
    file_bytes: &[u8],
    chunk_offsets: &[u64],
    stsc_entries: &[(u32, u32)],
    sample_sizes: &[u32],
    nal_length_size: usize,
) -> bool {
    if chunk_offsets.is_empty() || stsc_entries.is_empty() || sample_sizes.is_empty() {
        return false;
    }
    let mut sample_idx = 0usize;
    let total_chunks = chunk_offsets.len();
    for (chunk_idx, &chunk_offset) in chunk_offsets.iter().enumerate() {
        let chunk_1based = (chunk_idx + 1) as u32;
        let samples_in_chunk = stsc_entries
            .iter()
            .rev()
            .find(|&&(first_chunk, _)| first_chunk <= chunk_1based)
            .map(|&(_, count)| count as usize)
            .unwrap_or(0);
        let mut cursor = chunk_offset as usize;
        let _ = total_chunks;
        for _ in 0..samples_in_chunk {
            let Some(&sz) = sample_sizes.get(sample_idx) else {
                break;
            };
            let end = cursor.saturating_add(sz as usize);
            if let Some(sample) = file_bytes.get(cursor..end) {
                if sample_contains_sps_or_pps(sample, nal_length_size) {
                    return true;
                }
            }
            cursor = end;
            sample_idx += 1;
        }
    }
    false
}

fn parse_trak(
    trak_payload: &[u8],
    file_bytes: &[u8],
    mdat_start: Option<u64>,
    mdat_end: Option<u64>,
    errors: &mut Vec<String>,
) -> (Option<VideoTrackInfo>, Option<AudioTrackInfo>) {
    let children = match iter_boxes(trak_payload) {
        Ok(b) => b,
        Err(e) => {
            errors.push(format!("Invalid trak box: {e}"));
            return (None, None);
        }
    };

    let (track_id, width, height) = if let Some(tkhd) = find_child(&children, b"tkhd") {
        let ver = tkhd.payload.first().copied().unwrap_or(0);
        let id = if ver == 0 {
            read_u32(tkhd.payload, 12).unwrap_or(0)
        } else {
            read_u32(tkhd.payload, 20).unwrap_or(0)
        };
        let w_off = if ver == 0 { 76 } else { 88 };
        let h_off = w_off + 4;
        let w = read_u32(tkhd.payload, w_off).unwrap_or(0) >> 16;
        let h = read_u32(tkhd.payload, h_off).unwrap_or(0) >> 16;
        (id, w, h)
    } else {
        errors.push("Missing tkhd in trak".to_string());
        return (None, None);
    };

    let Some(mdia) = find_child(&children, b"mdia") else {
        errors.push(format!("Missing mdia in track {track_id}"));
        return (None, None);
    };
    let mdia_children = match iter_boxes(mdia.payload) {
        Ok(b) => b,
        Err(e) => {
            errors.push(format!("Invalid mdia in track {track_id}: {e}"));
            return (None, None);
        }
    };

    let (timescale, duration_ms) = if let Some(mdhd) = find_child(&mdia_children, b"mdhd") {
        let ver = mdhd.payload.first().copied().unwrap_or(0);
        if ver == 0 {
            let ts = read_u32(mdhd.payload, 12).unwrap_or(0);
            let dur = read_u32(mdhd.payload, 16).unwrap_or(0) as u64;
            let ms = if ts > 0 { (dur * 1_000) / ts as u64 } else { 0 };
            (ts, ms)
        } else {
            let ts = read_u32(mdhd.payload, 20).unwrap_or(0);
            let dur = read_u64(mdhd.payload, 24).unwrap_or(0);
            let ms = if ts > 0 { (dur * 1_000) / ts as u64 } else { 0 };
            (ts, ms)
        }
    } else {
        errors.push(format!("Missing mdhd in track {track_id}"));
        (0, 0)
    };

    let (handler_type, handler_name) = if let Some(hdlr) = find_child(&mdia_children, b"hdlr") {
        let ht = hdlr
            .payload
            .get(8..12)
            .map(|b| [b[0], b[1], b[2], b[3]])
            .unwrap_or([0; 4]);
        let name_bytes = hdlr.payload.get(24..).unwrap_or(&[]);
        let end = name_bytes.iter().position(|&c| c == 0).unwrap_or(name_bytes.len());
        let name = String::from_utf8_lossy(&name_bytes[..end]).into_owned();
        (ht, name)
    } else {
        errors.push(format!("Missing hdlr in track {track_id}"));
        return (None, None);
    };

    let Some(minf) = find_child(&mdia_children, b"minf") else {
        errors.push(format!("Missing minf in track {track_id}"));
        return (None, None);
    };
    let minf_children = match iter_boxes(minf.payload) {
        Ok(b) => b,
        Err(e) => {
            errors.push(format!("Invalid minf in track {track_id}: {e}"));
            return (None, None);
        }
    };
    let Some(stbl) = find_child(&minf_children, b"stbl") else {
        errors.push(format!("Missing stbl in track {track_id}"));
        return (None, None);
    };
    let stbl_children = match iter_boxes(stbl.payload) {
        Ok(b) => b,
        Err(e) => {
            errors.push(format!("Invalid stbl in track {track_id}: {e}"));
            return (None, None);
        }
    };

    let sample_count = find_child(&stbl_children, b"stsz")
        .and_then(|b| read_u32(b.payload, 8))
        .unwrap_or(0);

    let keyframe_count = find_child(&stbl_children, b"stss")
        .and_then(|b| read_u32(b.payload, 4))
        .unwrap_or(0);

    // Validate chunk offsets fall inside mdat payload bounds.
    let mut sample_sizes = Vec::new();
    let total_sample_bytes: u64 = if let Some(stsz) = find_child(&stbl_children, b"stsz") {
        let fixed = read_u32(stsz.payload, 4).unwrap_or(0);
        let count = read_u32(stsz.payload, 8).unwrap_or(0) as usize;
        if fixed > 0 {
            sample_sizes.resize(count, fixed);
            fixed as u64 * count as u64
        } else {
            let mut sum = 0u64;
            sample_sizes.reserve(count);
            for i in 0..count {
                let sz = read_u32(stsz.payload, 12 + i * 4).unwrap_or(0);
                sample_sizes.push(sz);
                sum += sz as u64;
            }
            sum
        }
    } else {
        0
    };

    let mut stsc_entries = Vec::new();
    if let Some(stsc) = find_child(&stbl_children, b"stsc") {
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
    if let Some(stco) = find_child(&stbl_children, b"stco") {
        let count = read_u32(stco.payload, 4).unwrap_or(0) as usize;
        for i in 0..count {
            if let Some(off) = read_u32(stco.payload, 8 + i * 4) {
                chunk_offsets.push(off as u64);
            }
        }
    } else if let Some(co64) = find_child(&stbl_children, b"co64") {
        let count = read_u32(co64.payload, 4).unwrap_or(0) as usize;
        for i in 0..count {
            if let Some(off) = read_u64(co64.payload, 8 + i * 8) {
                chunk_offsets.push(off);
            }
        }
    } else {
        errors.push(format!("Missing stco/co64 in track {track_id}"));
    }

    if let (Some(ms), Some(me)) = (mdat_start, mdat_end) {
        for &off in &chunk_offsets {
            if off < ms || off >= me {
                errors.push(format!(
                    "Track {track_id} chunk offset {off} outside mdat [{ms}, {me})"
                ));
            }
        }
        if chunk_offsets.len() == 1 && chunk_offsets[0].saturating_add(total_sample_bytes) > me {
            errors.push(format!(
                "Track {track_id} sample data overflows mdat end ({} > {me})",
                chunk_offsets[0].saturating_add(total_sample_bytes)
            ));
        } else if chunk_offsets.len() > 1 && !stsc_entries.is_empty() && !sample_sizes.is_empty() {
            let mut sample_idx = 0usize;
            for (chunk_idx, &chunk_offset) in chunk_offsets.iter().enumerate() {
                let chunk_1based = (chunk_idx + 1) as u32;
                let samples_in_chunk = stsc_entries
                    .iter()
                    .rev()
                    .find(|&&(first_chunk, _)| first_chunk <= chunk_1based)
                    .map(|&(_, count)| count as usize)
                    .unwrap_or(0);
                let mut chunk_bytes = 0u64;
                for _ in 0..samples_in_chunk {
                    let Some(&sz) = sample_sizes.get(sample_idx) else {
                        break;
                    };
                    chunk_bytes = chunk_bytes.saturating_add(sz as u64);
                    sample_idx += 1;
                }
                if chunk_offset.saturating_add(chunk_bytes) > me {
                    errors.push(format!(
                        "Track {track_id} chunk {} overflows mdat end ({} > {me})",
                        chunk_idx + 1,
                        chunk_offset.saturating_add(chunk_bytes)
                    ));
                    break;
                }
            }
        }
    }

    if &handler_type == b"vide" {
        let (codec, has_avcc, avcc_valid, nal_length_size) =
            if let Some(stsd) = find_child(&stbl_children, b"stsd") {
                if let Ok(entries) = iter_boxes(stsd.payload.get(8..).unwrap_or(&[])) {
                    if let Some(first) = entries.first() {
                        let codec_str = String::from_utf8_lossy(&first.fourcc).into_owned();
                        let sub_boxes = first
                            .payload
                            .get(78..)
                            .and_then(|s| iter_boxes(s).ok())
                            .unwrap_or_default();
                        if let Some(avcc_box) = find_child(&sub_boxes, b"avcC") {
                            let (valid, nal_len) = validate_avcc_payload(avcc_box.payload);
                            (codec_str, true, valid, nal_len)
                        } else {
                            (codec_str, false, false, 4)
                        }
                    } else {
                        ("unknown".to_string(), false, false, 4)
                    }
                } else {
                    ("unknown".to_string(), false, false, 4)
                }
            } else {
                ("unknown".to_string(), false, false, 4)
            };

        let (min_delta_ms, max_delta_ms, avg_fps_x100) = find_child(&stbl_children, b"stts")
            .map(|stts| parse_stts_stats(stts.payload, timescale))
            .unwrap_or((0, 0, 0));

        let has_inband_sps_pps = if codec == "avc1" {
            detect_inband_sps_pps(
                file_bytes,
                &chunk_offsets,
                &stsc_entries,
                &sample_sizes,
                nal_length_size,
            )
        } else {
            false
        };

        (
            Some(VideoTrackInfo {
                track_id,
                codec,
                width,
                height,
                timescale,
                duration_ms,
                sample_count,
                keyframe_count,
                has_avcc,
                avcc_valid,
                has_inband_sps_pps,
                min_delta_ms,
                max_delta_ms,
                avg_fps_x100,
            }),
            None,
        )
    } else if &handler_type == b"soun" {
        let (codec, channels, sample_rate, has_esds) =
            if let Some(stsd) = find_child(&stbl_children, b"stsd") {
                if let Ok(entries) = iter_boxes(stsd.payload.get(8..).unwrap_or(&[])) {
                    if let Some(first) = entries.first() {
                        let codec_str = String::from_utf8_lossy(&first.fourcc).into_owned();
                        let ch = read_u16(first.payload, 16).unwrap_or(0);
                        let sr = read_u32(first.payload, 24).unwrap_or(0) >> 16;
                        let sub_boxes = first
                            .payload
                            .get(28..)
                            .and_then(|s| iter_boxes(s).ok())
                            .unwrap_or_default();
                        let esds = find_child(&sub_boxes, b"esds").is_some();
                        (codec_str, ch, sr, esds)
                    } else {
                        ("unknown".to_string(), 0, 0, false)
                    }
                } else {
                    ("unknown".to_string(), 0, 0, false)
                }
            } else {
                ("unknown".to_string(), 0, 0, false)
            };

        (
            None,
            Some(AudioTrackInfo {
                track_id,
                handler_name,
                codec,
                sample_rate,
                channels,
                timescale,
                duration_ms,
                sample_count,
                has_esds,
            }),
        )
    } else {
        (None, None)
    }
}

/// Inspect an MP4 file from raw bytes in memory.
pub fn inspect_mp4_bytes(bytes: &[u8]) -> Result<Mp4Inspection, MediaError> {
    let mut errors = Vec::new();
    let top_boxes = match iter_boxes(bytes) {
        Ok(b) => b,
        Err(e) => {
            return Ok(Mp4Inspection {
                valid: false,
                has_ftyp: false,
                has_moov: false,
                has_mdat: false,
                major_brand: String::new(),
                file_size: bytes.len() as u64,
                duration_ms: 0,
                video_tracks: Vec::new(),
                audio_tracks: Vec::new(),
                av_sync_drift_ms: 0,
                errors: vec![e],
            });
        }
    };

    let mut has_ftyp = false;
    let mut has_moov = false;
    let mut has_mdat = false;
    let mut major_brand = String::new();
    let mut mdat_bounds: Option<(u64, u64)> = None;
    let mut moov_payload: Option<&[u8]> = None;

    // Track exact offsets of top-level boxes for mdat bounds validation.
    let mut off = 0usize;
    for b in &top_boxes {
        let size32 = read_u32(bytes, off).unwrap_or(0) as usize;
        let (hdr_len, total_len) = if size32 == 1 {
            (16usize, read_u64(bytes, off + 8).unwrap_or(0) as usize)
        } else if size32 == 0 {
            (8usize, bytes.len() - off)
        } else {
            (8usize, size32)
        };

        match &b.fourcc {
            b"ftyp" => {
                has_ftyp = true;
                if let Some(brand) = b.payload.get(0..4) {
                    major_brand = String::from_utf8_lossy(brand).into_owned();
                }
            }
            b"moov" => {
                has_moov = true;
                moov_payload = Some(b.payload);
            }
            b"mdat" => {
                has_mdat = true;
                mdat_bounds = Some(((off + hdr_len) as u64, (off + total_len) as u64));
            }
            _ => {}
        }
        off += total_len;
    }

    if !has_ftyp {
        errors.push("Missing ftyp box".to_string());
    }
    if !has_moov {
        errors.push("Missing moov box".to_string());
    }
    if !has_mdat {
        errors.push("Missing mdat box".to_string());
    }

    let mut duration_ms = 0u64;
    let mut video_tracks = Vec::new();
    let mut audio_tracks = Vec::new();

    if let Some(moov_data) = moov_payload {
        match iter_boxes(moov_data) {
            Ok(moov_children) => {
                if let Some(mvhd) = find_child(&moov_children, b"mvhd") {
                    duration_ms = parse_mvhd_duration_ms(mvhd.payload).unwrap_or(0);
                } else {
                    errors.push("Missing mvhd in moov".to_string());
                }

                let (ms, me) = match mdat_bounds {
                    Some((s, e)) => (Some(s), Some(e)),
                    None => (None, None),
                };

                for child in moov_children {
                    if &child.fourcc == b"trak" {
                        let (vid, aud) = parse_trak(child.payload, bytes, ms, me, &mut errors);
                        if let Some(v) = vid {
                            video_tracks.push(v);
                        }
                        if let Some(a) = aud {
                            audio_tracks.push(a);
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("Invalid moov box: {e}")),
        }
    }

    if video_tracks.is_empty() {
        errors.push("MP4 contains no video track".to_string());
    }
    for v in &video_tracks {
        if v.codec != "avc1" || !v.has_avcc {
            errors.push(format!(
                "Video track {} invalid codec/config (codec={}, has_avcc={})",
                v.track_id, v.codec, v.has_avcc
            ));
        } else if !v.avcc_valid {
            errors.push(format!(
                "Video track {} has invalid avcC decoder configuration",
                v.track_id
            ));
        }
        if v.has_inband_sps_pps {
            errors.push(format!(
                "Video track {} contains forbidden in-band SPS/PPS NALUs in avc1 samples",
                v.track_id
            ));
        }
        if v.keyframe_count == 0 {
            errors.push(format!("Video track {} has zero keyframes", v.track_id));
        }
    }
    for a in &audio_tracks {
        if a.codec != "mp4a" || !a.has_esds {
            errors.push(format!(
                "Audio track {} invalid codec/config (codec={}, has_esds={})",
                a.track_id, a.codec, a.has_esds
            ));
        }
    }

    let av_sync_drift_ms = if let Some(v) = video_tracks.first() {
        audio_tracks
            .iter()
            .map(|a| v.duration_ms.abs_diff(a.duration_ms))
            .max()
            .unwrap_or(0)
    } else {
        0
    };

    let valid = has_ftyp && has_moov && has_mdat && errors.is_empty();

    Ok(Mp4Inspection {
        valid,
        has_ftyp,
        has_moov,
        has_mdat,
        major_brand,
        file_size: bytes.len() as u64,
        duration_ms,
        video_tracks,
        audio_tracks,
        av_sync_drift_ms,
        errors,
    })
}

/// Inspect an MP4 file on disk using the pure-Rust ISO-BMFF box parser.
pub fn inspect_mp4(path: impl AsRef<Path>) -> Result<Mp4Inspection, MediaError> {
    let bytes = fs::read(path.as_ref())
        .map_err(|e| MediaError::Other(format!("Failed to read MP4 file: {e}")))?;
    inspect_mp4_bytes(&bytes)
}
