use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use crate::buffer::{AudioTrack, ClipSlice};
use crate::encode::{
    annex_b_to_avcc_avc1_sample, build_aac_audio_specific_config, build_avc_decoder_config,
    extract_sps_pps, AudioCodec, EncodedVideoPacket,
};
use crate::MediaError;

const VIDEO_TIMESCALE: u32 = 90_000;
const MOVIE_TIMESCALE: u32 = 1_000;
const CHUNK_DURATION_MS: u64 = 1_000;

/// Summary metadata returned after writing an MP4 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteSummary {
    pub output_path: String,
    pub bytes_written: u64,
    pub duration_ms: u64,
    pub video_samples: usize,
    pub video_keyframes: usize,
    pub audio_tracks: usize,
}

fn put_box(out: &mut Vec<u8>, box_type: &[u8; 4], payload: &[u8]) {
    let total_size = (8 + payload.len()) as u32;
    out.extend_from_slice(&total_size.to_be_bytes());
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

/// Write an ISO-BMFF `ftyp` box compatible with Windows Media Player, browsers, and FFmpeg.
fn build_ftyp_box() -> Vec<u8> {
    let mut payload = Vec::with_capacity(24);
    payload.extend_from_slice(b"isom"); // major_brand
    payload.extend_from_slice(&0x0000_0200_u32.to_be_bytes()); // minor_version
    payload.extend_from_slice(b"isom");
    payload.extend_from_slice(b"iso2");
    payload.extend_from_slice(b"avc1");
    payload.extend_from_slice(b"mp41");

    let mut out = Vec::with_capacity(32);
    put_box(&mut out, b"ftyp", &payload);
    out
}

fn build_mvhd_box(duration_ms: u64, next_track_id: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(96);
    p.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
    p.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
    p.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes()); // timescale (ms)
    p.extend_from_slice(&(duration_ms.min(u32::MAX as u64) as u32).to_be_bytes()); // duration
    p.extend_from_slice(&0x0001_0000_u32.to_be_bytes()); // rate = 1.0
    p.extend_from_slice(&0x0100_u16.to_be_bytes()); // volume = 1.0
    p.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    p.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    p.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    // Unity matrix (9 x u32)
    let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for m in matrix {
        p.extend_from_slice(&m.to_be_bytes());
    }
    p.extend_from_slice(&[0u8; 24]); // pre_defined
    p.extend_from_slice(&next_track_id.to_be_bytes());

    let mut out = Vec::with_capacity(112);
    put_full_box(&mut out, b"mvhd", 0, 0, &p);
    out
}

fn build_tkhd_box(
    track_id: u32,
    duration_ms: u64,
    width: u32,
    height: u32,
    is_audio: bool,
    is_enabled: bool,
) -> Vec<u8> {
    let mut p = Vec::with_capacity(80);
    p.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
    p.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
    p.extend_from_slice(&track_id.to_be_bytes());
    p.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    p.extend_from_slice(&(duration_ms.min(u32::MAX as u64) as u32).to_be_bytes());
    p.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    p.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    p.extend_from_slice(&0_i16.to_be_bytes()); // layer
    p.extend_from_slice(&(if is_audio { 1_i16 } else { 0_i16 }).to_be_bytes()); // alternate_group
    p.extend_from_slice(&(if is_audio { 0x0100_u16 } else { 0_u16 }).to_be_bytes()); // volume
    p.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for m in matrix {
        p.extend_from_slice(&m.to_be_bytes());
    }
    p.extend_from_slice(&(width << 16).to_be_bytes()); // 16.16 fixed-point
    p.extend_from_slice(&(height << 16).to_be_bytes()); // 16.16 fixed-point

    let mut out = Vec::with_capacity(96);
    // flags: 0x03 (track_enabled | track_in_movie) for default track; 0x00 for alternates
    let flags = if is_enabled { 0x03 } else { 0x00 };
    put_full_box(&mut out, b"tkhd", 0, flags, &p);
    out
}

fn build_edts_box(duration_ms: u64) -> Vec<u8> {
    let mut elst_payload = Vec::with_capacity(16);
    elst_payload.extend_from_slice(&1_u32.to_be_bytes()); // entry_count = 1
    elst_payload.extend_from_slice(&(duration_ms.min(u32::MAX as u64) as u32).to_be_bytes());
    elst_payload.extend_from_slice(&0_i32.to_be_bytes()); // media_time = 0
    elst_payload.extend_from_slice(&1_i16.to_be_bytes()); // media_rate_integer
    elst_payload.extend_from_slice(&0_i16.to_be_bytes()); // media_rate_fraction

    let mut elst = Vec::new();
    put_full_box(&mut elst, b"elst", 0, 0, &elst_payload);

    let mut edts = Vec::new();
    put_box(&mut edts, b"edts", &elst);
    edts
}

fn build_mdhd_box(timescale: u32, duration_units: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(20);
    p.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
    p.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
    p.extend_from_slice(&timescale.to_be_bytes());
    p.extend_from_slice(&(duration_units.min(u32::MAX as u64) as u32).to_be_bytes());
    p.extend_from_slice(&0x55C4_u16.to_be_bytes()); // language = 'und'
    p.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined

    let mut out = Vec::new();
    put_full_box(&mut out, b"mdhd", 0, 0, &p);
    out
}

fn build_hdlr_box(handler_type: &[u8; 4], name: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(21 + name.len());
    p.extend_from_slice(&0_u32.to_be_bytes()); // pre_defined
    p.extend_from_slice(handler_type);
    p.extend_from_slice(&[0u8; 12]); // reserved
    p.extend_from_slice(name.as_bytes());
    p.push(0); // null-terminated C string

    let mut out = Vec::new();
    put_full_box(&mut out, b"hdlr", 0, 0, &p);
    out
}

fn build_dinf_box() -> Vec<u8> {
    let mut url_box = Vec::new();
    put_full_box(&mut url_box, b"url ", 0, 0x01, &[]); // self-contained

    let mut dref_payload = Vec::with_capacity(4 + url_box.len());
    dref_payload.extend_from_slice(&1_u32.to_be_bytes());
    dref_payload.extend_from_slice(&url_box);

    let mut dref = Vec::new();
    put_full_box(&mut dref, b"dref", 0, 0, &dref_payload);

    let mut dinf = Vec::new();
    put_box(&mut dinf, b"dinf", &dref);
    dinf
}

fn run_length_encode_u32(values: &[u32]) -> Vec<(u32, u32)> {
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

fn run_length_encode_i32(values: &[i32]) -> Vec<(u32, i32)> {
    let mut runs: Vec<(u32, i32)> = Vec::new();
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

fn build_stts_box(deltas: &[u32]) -> Vec<u8> {
    let runs = run_length_encode_u32(deltas);
    let mut p = Vec::with_capacity(4 + runs.len() * 8);
    p.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, delta) in runs {
        p.extend_from_slice(&count.to_be_bytes());
        p.extend_from_slice(&delta.to_be_bytes());
    }
    let mut out = Vec::new();
    put_full_box(&mut out, b"stts", 0, 0, &p);
    out
}

/// Build an ISO-BMFF version-1 `ctts` box supporting signed `i32` composition offsets.
fn build_ctts_v1_box(offsets: &[i32]) -> Vec<u8> {
    let runs = run_length_encode_i32(offsets);
    let mut p = Vec::with_capacity(4 + runs.len() * 8);
    p.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, offset) in runs {
        p.extend_from_slice(&count.to_be_bytes());
        p.extend_from_slice(&offset.to_be_bytes());
    }
    let mut out = Vec::new();
    put_full_box(&mut out, b"ctts", 1, 0, &p);
    out
}

fn build_stss_box(sync_indices_1based: &[u32]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + sync_indices_1based.len() * 4);
    p.extend_from_slice(&(sync_indices_1based.len() as u32).to_be_bytes());
    for &idx in sync_indices_1based {
        p.extend_from_slice(&idx.to_be_bytes());
    }
    let mut out = Vec::new();
    put_full_box(&mut out, b"stss", 0, 0, &p);
    out
}

fn build_stsc_box(samples_per_chunk: &[u32]) -> Vec<u8> {
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for (idx, &count) in samples_per_chunk.iter().enumerate() {
        if entries.last().is_some_and(|e| e.1 == count) {
            continue;
        }
        entries.push(((idx + 1) as u32, count));
    }
    let mut p = Vec::with_capacity(4 + entries.len() * 12);
    p.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (first_chunk, count) in entries {
        p.extend_from_slice(&first_chunk.to_be_bytes());
        p.extend_from_slice(&count.to_be_bytes());
        p.extend_from_slice(&1_u32.to_be_bytes()); // sample_description_index = 1
    }
    let mut out = Vec::new();
    put_full_box(&mut out, b"stsc", 0, 0, &p);
    out
}

fn build_stsz_box(sizes: &[u32]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + sizes.len() * 4);
    p.extend_from_slice(&0_u32.to_be_bytes()); // variable sample_size
    p.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for &sz in sizes {
        p.extend_from_slice(&sz.to_be_bytes());
    }
    let mut out = Vec::new();
    put_full_box(&mut out, b"stsz", 0, 0, &p);
    out
}

fn build_stco_box(chunk_offsets: &[u32]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + chunk_offsets.len() * 4);
    p.extend_from_slice(&(chunk_offsets.len() as u32).to_be_bytes());
    for &off in chunk_offsets {
        p.extend_from_slice(&off.to_be_bytes());
    }
    let mut out = Vec::new();
    put_full_box(&mut out, b"stco", 0, 0, &p);
    out
}

fn build_co64_box(chunk_offsets: &[u64]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + chunk_offsets.len() * 8);
    p.extend_from_slice(&(chunk_offsets.len() as u32).to_be_bytes());
    for &off in chunk_offsets {
        p.extend_from_slice(&off.to_be_bytes());
    }
    let mut out = Vec::new();
    put_full_box(&mut out, b"co64", 0, 0, &p);
    out
}

fn build_avc1_stsd_box(width: u32, height: u32, sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let avcc_payload = build_avc_decoder_config(sps, pps);
    let mut avcc = Vec::new();
    put_box(&mut avcc, b"avcC", &avcc_payload);

    let mut avc1 = Vec::with_capacity(78 + avcc.len());
    avc1.extend_from_slice(&[0u8; 6]); // reserved
    avc1.extend_from_slice(&1_u16.to_be_bytes()); // data_reference_index
    avc1.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined
    avc1.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    avc1.extend_from_slice(&[0u8; 12]); // pre_defined
    avc1.extend_from_slice(&(width as u16).to_be_bytes());
    avc1.extend_from_slice(&(height as u16).to_be_bytes());
    avc1.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // horizresolution 72 dpi
    avc1.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // vertresolution 72 dpi
    avc1.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    avc1.extend_from_slice(&1_u16.to_be_bytes()); // frame_count
    avc1.extend_from_slice(&[0u8; 32]); // compressorname
    avc1.extend_from_slice(&0x0018_u16.to_be_bytes()); // depth = 24
    avc1.extend_from_slice(&(-1_i16).to_be_bytes()); // pre_defined = -1
    avc1.extend_from_slice(&avcc);

    let mut avc1_box = Vec::new();
    put_box(&mut avc1_box, b"avc1", &avc1);

    let mut stsd_payload = Vec::with_capacity(4 + avc1_box.len());
    stsd_payload.extend_from_slice(&1_u32.to_be_bytes());
    stsd_payload.extend_from_slice(&avc1_box);

    let mut stsd = Vec::new();
    put_full_box(&mut stsd, b"stsd", 0, 0, &stsd_payload);
    stsd
}

fn build_esds_box(track_id: u16, asc: &[u8]) -> Vec<u8> {
    // DecoderSpecificInfo (tag 0x05)
    let mut dec_spec = Vec::with_capacity(2 + asc.len());
    dec_spec.push(0x05);
    dec_spec.push(asc.len() as u8);
    dec_spec.extend_from_slice(asc);

    // DecoderConfigDescriptor (tag 0x04)
    let dec_cfg_len = 13 + dec_spec.len();
    let mut dec_cfg = Vec::with_capacity(2 + dec_cfg_len);
    dec_cfg.push(0x04);
    dec_cfg.push(dec_cfg_len as u8);
    dec_cfg.push(0x40); // objectTypeIndication = Audio ISO/IEC 14496-3 (AAC)
    dec_cfg.push(0x15); // streamType = audio (5) << 2 | 1
    dec_cfg.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
    dec_cfg.extend_from_slice(&160_000_u32.to_be_bytes()); // maxBitrate
    dec_cfg.extend_from_slice(&160_000_u32.to_be_bytes()); // avgBitrate
    dec_cfg.extend_from_slice(&dec_spec);

    // SLConfigDescriptor (tag 0x06)
    let sl_cfg = [0x06_u8, 0x01, 0x02];

    // ES_Descriptor (tag 0x03)
    let es_len = 3 + dec_cfg.len() + sl_cfg.len();
    let mut es = Vec::with_capacity(2 + es_len);
    es.push(0x03);
    es.push(es_len as u8);
    es.extend_from_slice(&track_id.to_be_bytes()); // ES_ID
    es.push(0x00); // flags
    es.extend_from_slice(&dec_cfg);
    es.extend_from_slice(&sl_cfg);

    let mut out = Vec::new();
    put_full_box(&mut out, b"esds", 0, 0, &es);
    out
}

fn build_mp4a_stsd_box(track_id: u16, sample_rate: u32, channels: u16, asc: &[u8]) -> Vec<u8> {
    let esds = build_esds_box(track_id, asc);

    let mut mp4a = Vec::with_capacity(28 + esds.len());
    mp4a.extend_from_slice(&[0u8; 6]); // reserved
    mp4a.extend_from_slice(&1_u16.to_be_bytes()); // data_reference_index
    mp4a.extend_from_slice(&[0u8; 8]); // reserved
    mp4a.extend_from_slice(&channels.to_be_bytes()); // channelcount
    mp4a.extend_from_slice(&16_u16.to_be_bytes()); // samplesize
    mp4a.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined
    mp4a.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    mp4a.extend_from_slice(&(sample_rate << 16).to_be_bytes()); // 16.16 fixed-point
    mp4a.extend_from_slice(&esds);

    let mut mp4a_box = Vec::new();
    put_box(&mut mp4a_box, b"mp4a", &mp4a);

    let mut stsd_payload = Vec::with_capacity(4 + mp4a_box.len());
    stsd_payload.extend_from_slice(&1_u32.to_be_bytes());
    stsd_payload.extend_from_slice(&mp4a_box);

    let mut stsd = Vec::new();
    put_full_box(&mut stsd, b"stsd", 0, 0, &stsd_payload);
    stsd
}

struct PreparedVideo {
    samples: Vec<Vec<u8>>,
    dts_ms: Vec<u64>,
    sizes: Vec<u32>,
    deltas: Vec<u32>,
    ctts_offsets: Option<Vec<i32>>,
    sync_indices: Vec<u32>,
    duration_units: u64,
    duration_ms: u64,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

struct PreparedAudio<'a> {
    track: &'a AudioTrack,
    mp4_track_id: u32,
    pts_ms: Vec<u64>,
    sizes: Vec<u32>,
    deltas: Vec<u32>,
    duration_units: u64,
    duration_ms: u64,
    asc: Vec<u8>,
}

struct TrackChunkPlan {
    rel_offsets: Vec<u64>,
    samples_per_chunk: Vec<u32>,
}

fn prepare_video(slice: &ClipSlice) -> Result<PreparedVideo, MediaError> {
    if slice.video_packets.is_empty() {
        return Err(MediaError::InvalidWindow(
            "Cannot mux MP4 with zero video packets".to_string(),
        ));
    }

    let mut sps = slice.sps.clone();
    let mut pps = slice.pps.clone();
    let mut samples = Vec::with_capacity(slice.video_packets.len());
    let mut dts_ms = Vec::with_capacity(slice.video_packets.len());
    let mut sizes = Vec::with_capacity(slice.video_packets.len());
    let mut sync_indices = Vec::new();
    let mut has_ctts_offset = false;
    let mut ctts = Vec::with_capacity(slice.video_packets.len());

    for (idx, pkt) in slice.video_packets.iter().enumerate() {
        if pkt.is_keyframe && (sps.is_none() || pps.is_none()) {
            let (found_sps, found_pps) = extract_sps_pps(&pkt.data);
            if sps.is_none() {
                sps = found_sps;
            }
            if pps.is_none() {
                pps = found_pps;
            }
        }
        let avcc = annex_b_to_avcc_avc1_sample(&pkt.data);
        sizes.push(avcc.len() as u32);
        samples.push(avcc);
        dts_ms.push(pkt.dts_ms);
        if pkt.is_keyframe {
            sync_indices.push((idx + 1) as u32);
        }
        if pkt.pts_ms != pkt.dts_ms {
            has_ctts_offset = true;
        }
        let offset_ms = pkt.pts_ms as i128 - pkt.dts_ms as i128;
        let offset_units = ((offset_ms * VIDEO_TIMESCALE as i128) / 1_000)
            .clamp(i32::MIN as i128, i32::MAX as i128) as i32;
        ctts.push(offset_units);
    }

    let sps = sps.ok_or_else(|| {
        MediaError::Other("Missing H.264 SPS NAL unit required for avcC box".to_string())
    })?;
    let pps = pps.ok_or_else(|| {
        MediaError::Other("Missing H.264 PPS NAL unit required for avcC box".to_string())
    })?;

    if sync_indices.is_empty() {
        sync_indices.push(1);
    }

    let deltas = compute_video_deltas(&slice.video_packets);
    let duration_units: u64 = deltas.iter().map(|&d| d as u64).sum();
    let duration_ms = (duration_units * 1_000) / VIDEO_TIMESCALE as u64;

    Ok(PreparedVideo {
        samples,
        dts_ms,
        sizes,
        deltas,
        ctts_offsets: if has_ctts_offset { Some(ctts) } else { None },
        sync_indices,
        duration_units,
        duration_ms,
        sps,
        pps,
    })
}

fn compute_video_deltas(packets: &[EncodedVideoPacket]) -> Vec<u32> {
    let mut deltas = Vec::with_capacity(packets.len());
    for i in 0..packets.len() {
        let delta_ms = if i + 1 < packets.len() {
            let next_dts = packets[i + 1].dts_ms;
            let cur_dts = packets[i].dts_ms;
            if next_dts > cur_dts {
                next_dts - cur_dts
            } else {
                packets[i].duration_ms.max(1) as u64
            }
        } else {
            packets[i].duration_ms.max(1) as u64
        };
        let delta_units = ((delta_ms * VIDEO_TIMESCALE as u64) / 1_000).max(1) as u32;
        deltas.push(delta_units);
    }
    deltas
}

fn prepare_audio<'a>(track: &'a AudioTrack, mp4_track_id: u32) -> PreparedAudio<'a> {
    let sample_rate = track.sample_rate.max(8_000);
    let mut pts_ms = Vec::with_capacity(track.packets.len());
    let mut sizes = Vec::with_capacity(track.packets.len());
    let mut deltas = Vec::with_capacity(track.packets.len());

    for pkt in &track.packets {
        pts_ms.push(pkt.pts_ms);
        sizes.push(pkt.data.len() as u32);
        let delta_samples = if pkt.codec == AudioCodec::Aac {
            1_024_u32
        } else {
            ((pkt.duration_ms.max(1) as u64 * sample_rate as u64) / 1_000).max(1) as u32
        };
        deltas.push(delta_samples);
    }

    let duration_units: u64 = deltas.iter().map(|&d| d as u64).sum();
    let duration_ms = (duration_units * 1_000) / sample_rate as u64;
    let asc = if track.audio_specific_config.is_empty() {
        build_aac_audio_specific_config(sample_rate, track.channels.max(1))
    } else {
        track.audio_specific_config.clone()
    };

    PreparedAudio {
        track,
        mp4_track_id,
        pts_ms,
        sizes,
        deltas,
        duration_units,
        duration_ms,
        asc,
    }
}

/// Interleave video and audio tracks into ~1-second chunks for streaming playback.
fn interleave_chunks(
    video: &PreparedVideo,
    audios: &[PreparedAudio<'_>],
) -> (Vec<u8>, TrackChunkPlan, Vec<TrackChunkPlan>) {
    let total_payload: usize = video.samples.iter().map(|s| s.len()).sum::<usize>()
        + audios
            .iter()
            .map(|a| a.sizes.iter().map(|&sz| sz as usize).sum::<usize>())
            .sum::<usize>();
    let mut mdat_payload = Vec::with_capacity(total_payload);

    let mut video_plan = TrackChunkPlan {
        rel_offsets: Vec::new(),
        samples_per_chunk: Vec::new(),
    };
    let mut audio_plans: Vec<TrackChunkPlan> = audios
        .iter()
        .map(|_| TrackChunkPlan {
            rel_offsets: Vec::new(),
            samples_per_chunk: Vec::new(),
        })
        .collect();

    let mut v_cursor = 0usize;
    let mut a_cursors = vec![0usize; audios.len()];
    let mut chunk_idx = 0u64;

    loop {
        let mut next_ts: Option<u64> = None;
        if v_cursor < video.dts_ms.len() {
            next_ts = Some(video.dts_ms[v_cursor]);
        }
        for (t, audio) in audios.iter().enumerate() {
            if a_cursors[t] < audio.pts_ms.len() {
                let ts = audio.pts_ms[a_cursors[t]];
                next_ts = Some(next_ts.map_or(ts, |cur| cur.min(ts)));
            }
        }
        let Some(min_next_ts) = next_ts else {
            break;
        };

        let next_bucket = min_next_ts / CHUNK_DURATION_MS;
        if next_bucket > chunk_idx {
            chunk_idx = next_bucket;
        }
        let window_end = (chunk_idx + 1) * CHUNK_DURATION_MS;

        let mut v_end = v_cursor;
        while v_end < video.dts_ms.len() && video.dts_ms[v_end] < window_end {
            v_end += 1;
        }
        if v_end > v_cursor {
            video_plan.rel_offsets.push(mdat_payload.len() as u64);
            video_plan.samples_per_chunk.push((v_end - v_cursor) as u32);
            for sample in &video.samples[v_cursor..v_end] {
                mdat_payload.extend_from_slice(sample);
            }
            v_cursor = v_end;
        }

        for (t, audio) in audios.iter().enumerate() {
            let start = a_cursors[t];
            let mut end = start;
            while end < audio.pts_ms.len() && audio.pts_ms[end] < window_end {
                end += 1;
            }
            if end > start {
                audio_plans[t].rel_offsets.push(mdat_payload.len() as u64);
                audio_plans[t].samples_per_chunk.push((end - start) as u32);
                for pkt in &audio.track.packets[start..end] {
                    mdat_payload.extend_from_slice(&pkt.data);
                }
                a_cursors[t] = end;
            }
        }

        chunk_idx += 1;
    }

    (mdat_payload, video_plan, audio_plans)
}

fn build_video_trak(
    width: u32,
    height: u32,
    video: &PreparedVideo,
    plan: &TrackChunkPlan,
    mdat_data_start: u64,
    use_co64: bool,
) -> Vec<u8> {
    let tkhd = build_tkhd_box(1, video.duration_ms, width, height, false, true);
    let edts = build_edts_box(video.duration_ms);
    let mdhd = build_mdhd_box(VIDEO_TIMESCALE, video.duration_units);
    let hdlr = build_hdlr_box(b"vide", "VideoHandler");

    let mut vmhd_payload = [0u8; 8];
    vmhd_payload[..2].copy_from_slice(&0_u16.to_be_bytes());
    let mut vmhd = Vec::new();
    put_full_box(&mut vmhd, b"vmhd", 0, 1, &vmhd_payload);

    let dinf = build_dinf_box();

    let mut stbl_payload = Vec::new();
    stbl_payload.extend_from_slice(&build_avc1_stsd_box(width, height, &video.sps, &video.pps));
    stbl_payload.extend_from_slice(&build_stts_box(&video.deltas));
    stbl_payload.extend_from_slice(&build_stss_box(&video.sync_indices));
    if let Some(ctts) = &video.ctts_offsets {
        stbl_payload.extend_from_slice(&build_ctts_v1_box(ctts));
    }
    stbl_payload.extend_from_slice(&build_stsc_box(&plan.samples_per_chunk));
    stbl_payload.extend_from_slice(&build_stsz_box(&video.sizes));
    if use_co64 {
        let offsets: Vec<u64> = plan.rel_offsets.iter().map(|&r| mdat_data_start + r).collect();
        stbl_payload.extend_from_slice(&build_co64_box(&offsets));
    } else {
        let offsets: Vec<u32> = plan
            .rel_offsets
            .iter()
            .map(|&r| (mdat_data_start + r) as u32)
            .collect();
        stbl_payload.extend_from_slice(&build_stco_box(&offsets));
    }

    let mut stbl = Vec::new();
    put_box(&mut stbl, b"stbl", &stbl_payload);

    let mut minf_payload = Vec::new();
    minf_payload.extend_from_slice(&vmhd);
    minf_payload.extend_from_slice(&dinf);
    minf_payload.extend_from_slice(&stbl);
    let mut minf = Vec::new();
    put_box(&mut minf, b"minf", &minf_payload);

    let mut mdia_payload = Vec::new();
    mdia_payload.extend_from_slice(&mdhd);
    mdia_payload.extend_from_slice(&hdlr);
    mdia_payload.extend_from_slice(&minf);
    let mut mdia = Vec::new();
    put_box(&mut mdia, b"mdia", &mdia_payload);

    let mut trak_payload = Vec::new();
    trak_payload.extend_from_slice(&tkhd);
    trak_payload.extend_from_slice(&edts);
    trak_payload.extend_from_slice(&mdia);
    let mut trak = Vec::new();
    put_box(&mut trak, b"trak", &trak_payload);
    trak
}

fn build_audio_trak(
    audio: &PreparedAudio<'_>,
    plan: &TrackChunkPlan,
    mdat_data_start: u64,
    use_co64: bool,
    is_enabled: bool,
) -> Vec<u8> {
    let tkhd = build_tkhd_box(audio.mp4_track_id, audio.duration_ms, 0, 0, true, is_enabled);
    let edts = build_edts_box(audio.duration_ms);
    let mdhd = build_mdhd_box(audio.track.sample_rate.max(8_000), audio.duration_units);
    let hdlr = build_hdlr_box(b"soun", &audio.track.name);

    let mut smhd = Vec::new();
    put_full_box(&mut smhd, b"smhd", 0, 0, &[0u8; 4]);

    let dinf = build_dinf_box();

    let mut stbl_payload = Vec::new();
    stbl_payload.extend_from_slice(&build_mp4a_stsd_box(
        audio.mp4_track_id as u16,
        audio.track.sample_rate.max(8_000),
        audio.track.channels.max(1),
        &audio.asc,
    ));
    stbl_payload.extend_from_slice(&build_stts_box(&audio.deltas));
    stbl_payload.extend_from_slice(&build_stsc_box(&plan.samples_per_chunk));
    stbl_payload.extend_from_slice(&build_stsz_box(&audio.sizes));
    if use_co64 {
        let offsets: Vec<u64> = plan.rel_offsets.iter().map(|&r| mdat_data_start + r).collect();
        stbl_payload.extend_from_slice(&build_co64_box(&offsets));
    } else {
        let offsets: Vec<u32> = plan
            .rel_offsets
            .iter()
            .map(|&r| (mdat_data_start + r) as u32)
            .collect();
        stbl_payload.extend_from_slice(&build_stco_box(&offsets));
    }

    let mut stbl = Vec::new();
    put_box(&mut stbl, b"stbl", &stbl_payload);

    let mut minf_payload = Vec::new();
    minf_payload.extend_from_slice(&smhd);
    minf_payload.extend_from_slice(&dinf);
    minf_payload.extend_from_slice(&stbl);
    let mut minf = Vec::new();
    put_box(&mut minf, b"minf", &minf_payload);

    let mut mdia_payload = Vec::new();
    mdia_payload.extend_from_slice(&mdhd);
    mdia_payload.extend_from_slice(&hdlr);
    mdia_payload.extend_from_slice(&minf);
    let mut mdia = Vec::new();
    put_box(&mut mdia, b"mdia", &mdia_payload);

    let mut trak_payload = Vec::new();
    trak_payload.extend_from_slice(&tkhd);
    trak_payload.extend_from_slice(&edts);
    trak_payload.extend_from_slice(&mdia);
    let mut trak = Vec::new();
    put_box(&mut trak, b"trak", &trak_payload);
    trak
}

struct MoovLayout<'a> {
    width: u32,
    height: u32,
    movie_duration_ms: u64,
    mdat_data_start: u64,
    video_plan: &'a TrackChunkPlan,
    audio_plans: &'a [TrackChunkPlan],
    use_co64: bool,
}

fn build_moov_box(
    layout: &MoovLayout<'_>,
    video: &PreparedVideo,
    audios: &[PreparedAudio<'_>],
) -> Vec<u8> {
    let next_track_id = 2 + audios.len() as u32;
    let mut payload = Vec::new();
    payload.extend_from_slice(&build_mvhd_box(layout.movie_duration_ms, next_track_id));
    payload.extend_from_slice(&build_video_trak(
        layout.width,
        layout.height,
        video,
        layout.video_plan,
        layout.mdat_data_start,
        layout.use_co64,
    ));
    for (audio_idx, (audio, plan)) in audios.iter().zip(layout.audio_plans.iter()).enumerate() {
        payload.extend_from_slice(&build_audio_trak(
            audio,
            plan,
            layout.mdat_data_start,
            layout.use_co64,
            audio_idx + 1 == audios.len(),
        ));
    }

    let mut moov = Vec::new();
    put_box(&mut moov, b"moov", &payload);
    moov
}

/// Build a complete, playable multi-track ISO-BMFF MP4 file in memory.
pub fn build_mp4_bytes(slice: &ClipSlice) -> Result<Vec<u8>, MediaError> {
    let video = prepare_video(slice)?;
    let mut non_empty_tracks: Vec<&AudioTrack> = slice
        .audio_tracks
        .iter()
        .filter(|t| !t.packets.is_empty())
        .collect();
    if non_empty_tracks.len() > 1 {
        let default_track = non_empty_tracks.remove(0);
        non_empty_tracks.push(default_track);
    }
    let audios: Vec<PreparedAudio<'_>> = non_empty_tracks
        .into_iter()
        .enumerate()
        .map(|(i, t)| prepare_audio(t, (i + 2) as u32))
        .collect();

    let movie_duration_ms = audios
        .iter()
        .fold(video.duration_ms, |acc, a| acc.max(a.duration_ms));

    let ftyp = build_ftyp_box();
    let (mdat_payload, video_plan, audio_plans) = interleave_chunks(&video, &audios);
    let total_mdat_payload = mdat_payload.len() as u64;
    let use_large_mdat = (8 + total_mdat_payload) > u32::MAX as u64;
    let mdat_header_len = if use_large_mdat { 16u64 } else { 8u64 };

    // Pass 1: measure moov size with placeholder offsets.
    let probe_moov = build_moov_box(
        &MoovLayout {
            width: slice.width,
            height: slice.height,
            movie_duration_ms,
            mdat_data_start: 0,
            video_plan: &video_plan,
            audio_plans: &audio_plans,
            use_co64: false,
        },
        &video,
        &audios,
    );

    let est_max_offset =
        ftyp.len() as u64 + probe_moov.len() as u64 + mdat_header_len + total_mdat_payload;
    let use_co64 = est_max_offset > u32::MAX as u64;

    let moov_measured = if use_co64 {
        build_moov_box(
            &MoovLayout {
                width: slice.width,
                height: slice.height,
                movie_duration_ms,
                mdat_data_start: 0,
                video_plan: &video_plan,
                audio_plans: &audio_plans,
                use_co64: true,
            },
            &video,
            &audios,
        )
    } else {
        probe_moov
    };

    let mdat_data_start = ftyp.len() as u64 + moov_measured.len() as u64 + mdat_header_len;

    // Pass 2: finalize moov with exact file offsets.
    let moov = build_moov_box(
        &MoovLayout {
            width: slice.width,
            height: slice.height,
            movie_duration_ms,
            mdat_data_start,
            video_plan: &video_plan,
            audio_plans: &audio_plans,
            use_co64,
        },
        &video,
        &audios,
    );
    debug_assert_eq!(moov.len(), moov_measured.len());

    let mut out = Vec::with_capacity((mdat_data_start + total_mdat_payload) as usize);
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    if use_large_mdat {
        out.extend_from_slice(&1_u32.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&(16 + total_mdat_payload).to_be_bytes());
    } else {
        out.extend_from_slice(&((8 + total_mdat_payload) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
    }
    out.extend_from_slice(&mdat_payload);

    Ok(out)
}

/// Write a `ClipSlice` atomically into a multi-track ISO-BMFF `.mp4` file.
pub fn write_mp4(slice: &ClipSlice, output_path: impl AsRef<Path>) -> Result<WriteSummary, MediaError> {
    let path = output_path.as_ref();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| MediaError::Other(format!("Failed to create output dir: {e}")))?;
        }
    }

    let video_samples = slice.video_packets.len();
    let video_keyframes = slice.video_packets.iter().filter(|p| p.is_keyframe).count();
    let audio_tracks = slice
        .audio_tracks
        .iter()
        .filter(|t| !t.packets.is_empty())
        .count();

    let bytes = build_mp4_bytes(slice)?;
    let duration_ms = slice.video_duration_ms();

    let tmp_path = path.with_extension("mp4.tmp");
    {
        let mut file = File::create(&tmp_path)
            .map_err(|e| MediaError::Other(format!("Failed to create temp MP4 file: {e}")))?;
        file.write_all(&bytes)
            .map_err(|e| MediaError::Other(format!("Failed to write MP4 bytes: {e}")))?;
        file.sync_all()
            .map_err(|e| MediaError::Other(format!("Failed to flush MP4 file: {e}")))?;
    }

    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp_path, path)
        .map_err(|e| MediaError::Other(format!("Failed to finalize MP4 file: {e}")))?;

    Ok(WriteSummary {
        output_path: path.to_string_lossy().into_owned(),
        bytes_written: bytes.len() as u64,
        duration_ms,
        video_samples,
        video_keyframes,
        audio_tracks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{AudioTrack, ClipSlice};
    use crate::encode::{AudioCodec, SyntheticMediaEncoder};
    use crate::mux::inspect_mp4_bytes;
    use crate::ClipWindow;

    #[test]
    fn five_second_av_clip_durations_match() {
        let mut enc = SyntheticMediaEncoder::new(640, 360, 30, 30);
        let (video_packets, audio_packets) = enc.generate_sequence(5_000, &[1]);

        let mut audio_track = AudioTrack::new(
            1,
            "Game Audio",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        audio_track.packets = audio_packets;

        let slice = ClipSlice {
            window: ClipWindow::new(5_000, 5_000, 0),
            actual_start_ms: 0,
            actual_end_ms: 5_000,
            width: enc.width(),
            height: enc.height(),
            sps: Some(enc.sps().to_vec()),
            pps: Some(enc.pps().to_vec()),
            video_packets,
            audio_tracks: vec![audio_track],
        };

        let bytes = build_mp4_bytes(&slice).expect("build_mp4_bytes should succeed");
        let info = inspect_mp4_bytes(&bytes).expect("inspect_mp4_bytes should succeed");
        assert!(info.valid, "inspection errors: {:?}", info.errors);
        assert_eq!(info.video_tracks.len(), 1);
        assert_eq!(info.audio_tracks.len(), 1);

        let v_dur = info.video_tracks[0].duration_ms;
        let a_dur = info.audio_tracks[0].duration_ms;
        let diff = v_dur.abs_diff(a_dur);
        assert!(
            (4_850..=5_150).contains(&v_dur),
            "expected ~5000ms video duration, got {v_dur}ms"
        );
        assert!(
            (4_850..=5_150).contains(&a_dur),
            "expected ~5000ms audio duration, got {a_dur}ms"
        );
        assert!(
            diff <= 150,
            "expected video ({v_dur}ms) and audio ({a_dur}ms) durations within 150ms, diff={diff}ms"
        );
    }

    #[test]
    fn compute_video_deltas_handles_non_monotonic_dts() {
        let mut enc = SyntheticMediaEncoder::new(320, 180, 30, 30);
        let mut p0 = enc.encode_video_frame(0, 100);
        let mut p1 = enc.encode_video_frame(1, 80); // backward dts
        let mut p2 = enc.encode_video_frame(2, 80); // duplicate dts
        p0.duration_ms = 33;
        p1.duration_ms = 33;
        p2.duration_ms = 33;
        let deltas = compute_video_deltas(&[p0, p1, p2]);
        assert_eq!(deltas.len(), 3);
        for d in deltas {
            assert!(d > 0);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn mf_video_encoder_muxes_valid_mp4_without_inband_sps_pps() {
        use crate::encode::{MfVideoEncoder, VideoCodec, VideoEncoderConfig};
        use crate::PipelineNode;

        let width = 1280u32;
        let height = 720u32;
        let fps = 30u32;
        let config = VideoEncoderConfig {
            width,
            height,
            fps,
            bitrate_bps: 4_000_000,
            keyframe_interval_frames: 30,
            codec: VideoCodec::H264,
            prefer_hardware: true,
        };

        let mut enc = MfVideoEncoder::new(config);
        enc.start().expect("MfVideoEncoder should start");

        let mut video_packets = Vec::new();
        for i in 0..90_u64 {
            let w = width as usize;
            let h = height as usize;
            let mut nv12 = vec![20_u8; w * h + (w * h) / 2];
            for y in 0..h {
                let row = y * w;
                for x in 0..w {
                    nv12[row + x] = (((x + y + (i as usize * 4)) % 64) + 20) as u8;
                }
            }
            let bx = (i as usize * 16) % (w - 160);
            let by = (h / 3 + (i as usize * 5) % (h / 3)).min(h - 120);
            for y in by..by + 120 {
                let row = y * w;
                for x in bx..bx + 160 {
                    nv12[row + x] = 220;
                }
            }
            let pts_ms = (i * 1_000) / fps as u64;
            video_packets.extend(enc.encode_nv12(&nv12, pts_ms, 33).expect("encode_nv12"));
        }
        video_packets.extend(enc.flush().expect("flush"));
        enc.stop().expect("stop");

        let mut sps = None;
        let mut pps = None;
        for pkt in &video_packets {
            if sps.is_none() || pps.is_none() {
                let (s, p) = extract_sps_pps(&pkt.data);
                if sps.is_none() {
                    sps = s;
                }
                if pps.is_none() {
                    pps = p;
                }
            }
        }

        let slice = ClipSlice {
            window: ClipWindow::new(3_000, 3_000, 0),
            actual_start_ms: 0,
            actual_end_ms: 3_000,
            width,
            height,
            sps,
            pps,
            video_packets,
            audio_tracks: Vec::new(),
        };

        let bytes = build_mp4_bytes(&slice).expect("build_mp4_bytes should succeed");
        let info = inspect_mp4_bytes(&bytes).expect("inspect_mp4_bytes should succeed");
        assert!(info.valid, "MP4 inspection errors: {:?}", info.errors);
        assert_eq!(info.video_tracks.len(), 1);
        let vt = &info.video_tracks[0];
        assert!(!vt.has_inband_sps_pps, "avc1 samples must not contain in-band SPS/PPS");
        assert!(vt.avcc_valid, "avcC box must be valid");
        assert!(
            vt.min_delta_ms >= 10,
            "expected min_delta_ms >= 10, got {}",
            vt.min_delta_ms
        );
        assert!(
            vt.max_delta_ms <= 100,
            "expected max_delta_ms <= 100, got {}",
            vt.max_delta_ms
        );
        assert!(
            vt.sample_count >= 80,
            "expected sample_count >= 80, got {}",
            vt.sample_count
        );
        assert!(
            vt.keyframe_count >= 2,
            "expected keyframe_count >= 2, got {}",
            vt.keyframe_count
        );
    }

    #[test]
    fn multitrack_audio_places_default_track_last_for_mf() {
        let mut enc = SyntheticMediaEncoder::new(640, 360, 30, 30);
        let (video_packets, mut audio_a) = enc.generate_sequence(2_000, &[1]);
        let audio_b = audio_a.clone();
        let mut audio_c = audio_a.clone();
        for p in &mut audio_c {
            p.track_id = 3;
        }
        let mut track1 = AudioTrack::new(
            1,
            "Mixed Audio",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        track1.packets = std::mem::take(&mut audio_a);
        let mut track2 = AudioTrack::new(
            2,
            "System Loopback",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        track2.packets = audio_b.into_iter().map(|mut p| { p.track_id = 2; p }).collect();
        let mut track3 = AudioTrack::new(
            3,
            "Microphone",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        track3.packets = audio_c;

        let slice = ClipSlice {
            window: ClipWindow::new(2_000, 2_000, 0),
            actual_start_ms: 0,
            actual_end_ms: 2_000,
            width: enc.width(),
            height: enc.height(),
            sps: Some(enc.sps().to_vec()),
            pps: Some(enc.pps().to_vec()),
            video_packets,
            audio_tracks: vec![track1, track2, track3],
        };

        let bytes = build_mp4_bytes(&slice).expect("build_mp4_bytes should succeed");
        let info = inspect_mp4_bytes(&bytes).expect("inspect_mp4_bytes should succeed");
        assert!(info.valid, "inspection errors: {:?}", info.errors);
        assert_eq!(info.audio_tracks.len(), 3);
        assert_eq!(
            info.audio_tracks.last().unwrap().handler_name,
            "Mixed Audio"
        );

        // Scan top-level moov -> trak -> tkhd boxes and verify flags:
        // video = 0x03, alternates = 0x00, last audio ("Mixed Audio") = 0x03.
        let mut off = 0usize;
        let mut tkhd_flags = Vec::new();
        while off + 8 <= bytes.len() {
            let sz = u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as usize;
            if &bytes[off + 4..off + 8] == b"moov" {
                let mut moff = off + 8;
                let mend = off + sz;
                while moff + 8 <= mend {
                    let msz = u32::from_be_bytes([bytes[moff], bytes[moff + 1], bytes[moff + 2], bytes[moff + 3]]) as usize;
                    if &bytes[moff + 4..moff + 8] == b"trak" {
                        let mut toff = moff + 8;
                        let tend = moff + msz;
                        while toff + 8 <= tend {
                            let tsz = u32::from_be_bytes([bytes[toff], bytes[toff + 1], bytes[toff + 2], bytes[toff + 3]]) as usize;
                            if &bytes[toff + 4..toff + 8] == b"tkhd" {
                                let flags = u32::from_be_bytes([0, bytes[toff + 9], bytes[toff + 10], bytes[toff + 11]]);
                                tkhd_flags.push(flags);
                            }
                            toff += tsz;
                        }
                    }
                    moff += msz;
                }
            }
            off += sz;
        }
        assert_eq!(tkhd_flags, vec![0x03, 0x00, 0x00, 0x03]);
    }
}
