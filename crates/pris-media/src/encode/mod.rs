use serde::{Deserialize, Serialize};

pub mod fallback;
pub mod mf_audio;
pub mod mf_video;

pub use fallback::SyntheticMediaEncoder;
pub use mf_audio::MfAudioEncoder;
pub use mf_video::{enumerate_video_encoders, MfVideoEncoder};

/// Video codec identifier for encoded packets and encoder configuration.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

/// Audio codec identifier for encoded packets and encoder configuration.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum AudioCodec {
    #[default]
    Aac,
    Opus,
    Pcm,
}

/// Vendor-agnostic video encoder backend classification.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum VideoEncoderBackend {
    HardwareAmf,
    HardwareNvenc,
    HardwareQsv,
    HardwareOther,
    SoftwareMf,
    Synthetic,
}

impl VideoEncoderBackend {
    pub fn is_hardware(self) -> bool {
        matches!(
            self,
            Self::HardwareAmf | Self::HardwareNvenc | Self::HardwareQsv | Self::HardwareOther
        )
    }
}

/// Describes a discovered video encoder transform (hardware or software).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VideoEncoderInfo {
    pub friendly_name: String,
    pub backend: VideoEncoderBackend,
    pub is_hardware: bool,
    pub codec: VideoCodec,
    pub clsid: Option<String>,
}

/// Configuration for creating a video encoder session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub keyframe_interval_frames: u32,
    pub codec: VideoCodec,
    pub prefer_hardware: bool,
}

impl Default for VideoEncoderConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_bps: 8_000_000,
            keyframe_interval_frames: 120,
            codec: VideoCodec::H264,
            prefer_hardware: true,
        }
    }
}

/// Configuration for creating an audio encoder session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioEncoderConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_bps: u32,
    pub codec: AudioCodec,
}

impl Default for AudioEncoderConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 160_000,
            codec: AudioCodec::Aac,
        }
    }
}

/// Encoded video access unit produced by a hardware, software, or synthetic encoder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EncodedVideoPacket {
    pub pts_ms: u64,
    pub dts_ms: u64,
    pub duration_ms: u32,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    pub data: Vec<u8>,
}

/// Encoded audio frame belonging to a logical track (e.g., game, system, mic).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EncodedAudioPacket {
    pub track_id: u8,
    pub pts_ms: u64,
    pub duration_ms: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub codec: AudioCodec,
    pub data: Vec<u8>,
}

/// Classify an enumerated Media Foundation video encoder by its friendly name.
pub fn detect_encoder_backend(friendly_name: &str, is_hardware: bool) -> VideoEncoderBackend {
    if !is_hardware {
        return VideoEncoderBackend::SoftwareMf;
    }
    let lower = friendly_name.to_ascii_lowercase();
    if lower.contains("amd") || lower.contains("amf") || lower.contains("radeon") {
        VideoEncoderBackend::HardwareAmf
    } else if lower.contains("nvidia") || lower.contains("nvenc") || lower.contains("geforce") {
        VideoEncoderBackend::HardwareNvenc
    } else if lower.contains("intel")
        || lower.contains("qsv")
        || lower.contains("quick sync")
        || lower.contains("quicksync")
    {
        VideoEncoderBackend::HardwareQsv
    } else {
        VideoEncoderBackend::HardwareOther
    }
}

/// Returns `true` if `data` starts with an Annex-B start code (`00 00 01`, `00 00 00 01`,
/// or `leading_zero_8bits` followed by `00 00 01`).
pub fn is_annex_b(data: &[u8]) -> bool {
    let mut i = 0;
    while i < data.len() && data[i] == 0 {
        i += 1;
    }
    i >= 2 && i < data.len() && data[i] == 1
}

/// Split an Annex-B H.264 byte stream into individual NAL units without start codes.
/// Extra `0x00` padding bytes (`leading_zero_8bits` / `trailing_zero_8bits`) immediately
/// preceding a 4-byte start code are trimmed.
pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let len = data.len();
    let mut i = 0;
    let mut nalu_start: Option<usize> = None;

    while i < len {
        let sc_len = if i + 4 <= len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if i + 3 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = nalu_start {
                let mut end = i;
                if sc_len == 4 {
                    while end > start && data[end - 1] == 0 {
                        end -= 1;
                    }
                }
                if start < end {
                    nalus.push(&data[start..end]);
                }
            }
            i += sc_len;
            nalu_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = nalu_start {
        if start < len {
            nalus.push(&data[start..len]);
        }
    }

    nalus
}

/// Split an AVCC (4-byte big-endian length-prefixed) byte stream into NAL units.
pub fn split_avcc_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut offset = 0;
    while offset + 4 <= data.len() {
        let nalu_len = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;
        if nalu_len == 0 || offset + nalu_len > data.len() {
            break;
        }
        nalus.push(&data[offset..offset + nalu_len]);
        offset += nalu_len;
    }
    nalus
}

/// Convert an Annex-B H.264 access unit into AVCC length-prefixed format.
/// If the input is already AVCC (does not begin with an Annex-B start code),
/// it is returned unchanged.
pub fn annex_b_to_avcc(data: &[u8]) -> Vec<u8> {
    if !is_annex_b(data) {
        return data.to_vec();
    }
    let nalus = split_annex_b_nalus(data);
    let mut out = Vec::with_capacity(data.len() + nalus.len());
    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        let len = nalu.len() as u32;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

/// Convert an Annex-B (or existing AVCC) H.264 access unit into 4-byte big-endian
/// length-prefixed NALUs suitable for ISO-BMFF `avc1` samples, excluding SPS (7),
/// PPS (8), AUD (9), and Filler (12) per ISO/IEC 14496-15 §5.4.2.1.2.
pub fn annex_b_to_avcc_avc1_sample(data: &[u8]) -> Vec<u8> {
    let nalus = if is_annex_b(data) {
        split_annex_b_nalus(data)
    } else {
        split_avcc_nalus(data)
    };
    let mut out = Vec::with_capacity(data.len());
    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        if matches!(nal_type, 7 | 8 | 9 | 12) {
            continue;
        }
        let len = nalu.len() as u32;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

/// Returns `true` if `profile_idc` requires the 4-byte High-profile extension block
/// in `AVCDecoderConfigurationRecord` (`avcC`) per ISO/IEC 14496-15 §5.3.3.1.2.
pub fn is_high_profile_idc(profile_idc: u8) -> bool {
    matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    )
}

/// Strip SPS/PPS NAL units when converting Annex-B or AVCC to pure slice AVCC,
/// returning `(avcc_payload, sps, pps)`.
pub fn extract_sps_pps(data: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let nalus = if is_annex_b(data) {
        split_annex_b_nalus(data)
    } else {
        split_avcc_nalus(data)
    };
    let mut sps = None;
    let mut pps = None;
    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        match nalu[0] & 0x1F {
            7 if sps.is_none() => sps = Some(nalu.to_vec()),
            8 if pps.is_none() => pps = Some(nalu.to_vec()),
            _ => {}
        }
    }
    (sps, pps)
}

/// Returns `true` if any NAL unit in the H.264 packet is an IDR slice (type 5).
pub fn is_h264_keyframe(data: &[u8]) -> bool {
    let nalus = if is_annex_b(data) {
        split_annex_b_nalus(data)
    } else {
        split_avcc_nalus(data)
    };
    nalus
        .iter()
        .any(|nalu| !nalu.is_empty() && (nalu[0] & 0x1F) == 5)
}

/// Build an ISO-BMFF `AVCDecoderConfigurationRecord` (`avcC` box payload).
pub fn build_avc_decoder_config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let profile_idc = sps.get(1).copied().unwrap_or(0x42);
    let profile_compat = sps.get(2).copied().unwrap_or(0xC0);
    let level_idc = sps.get(3).copied().unwrap_or(0x1E);

    let high_ext = is_high_profile_idc(profile_idc);
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len() + if high_ext { 4 } else { 0 });
    out.push(1); // configurationVersion
    out.push(profile_idc); // AVCProfileIndication
    out.push(profile_compat); // profile_compatibility
    out.push(level_idc); // AVCLevelIndication
    out.push(0xFF); // 6 bits reserved (111111) + lengthSizeMinusOne (11 -> 4 bytes)
    out.push(0xE1); // 3 bits reserved (111) + numOfSequenceParameterSets (1)
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // numOfPictureParameterSets
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    if high_ext {
        // chroma_format=1 (4:2:0), bit_depth_luma_minus8=0, bit_depth_chroma_minus8=0,
        // numOfSequenceParameterSetExt=0
        out.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0x00]);
    }
    out
}

/// Build a 2-byte MPEG-4 `AudioSpecificConfig` for AAC-LC.
pub fn build_aac_audio_specific_config(sample_rate: u32, channels: u16) -> Vec<u8> {
    let audio_object_type: u16 = 2; // AAC-LC
    let freq_index: u16 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 3, // default 48 kHz
    };
    let channel_config: u16 = channels.min(7);
    let bits: u16 = (audio_object_type << 11) | (freq_index << 7) | (channel_config << 3);
    bits.to_be_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_agnostic_backend_classification() {
        assert_eq!(
            detect_encoder_backend("AMDh264Encoder", true),
            VideoEncoderBackend::HardwareAmf
        );
        assert_eq!(
            detect_encoder_backend("NVIDIA H.264 Encoder MFT", true),
            VideoEncoderBackend::HardwareNvenc
        );
        assert_eq!(
            detect_encoder_backend("Intel Quick Sync Video H.264 Encoder MFT", true),
            VideoEncoderBackend::HardwareQsv
        );
        assert_eq!(
            detect_encoder_backend("Custom Vendor Hardware H264", true),
            VideoEncoderBackend::HardwareOther
        );
        assert_eq!(
            detect_encoder_backend("H264 Encoder MFT", false),
            VideoEncoderBackend::SoftwareMf
        );
    }

    #[test]
    fn annex_b_to_avcc_and_sps_pps_extraction() {
        let mut enc = SyntheticMediaEncoder::new(1280, 720, 30, 30).with_annex_b(true);
        let key = enc.encode_video_frame(0, 0);
        assert!(key.is_keyframe);
        assert!(is_annex_b(&key.data));
        assert!(is_h264_keyframe(&key.data));

        let (sps, pps) = extract_sps_pps(&key.data);
        assert!(sps.is_some());
        assert!(pps.is_some());

        let avcc = annex_b_to_avcc(&key.data);
        assert!(!is_annex_b(&avcc));
        assert!(is_h264_keyframe(&avcc));
        let nalus = split_avcc_nalus(&avcc);
        assert_eq!(nalus.len(), 3); // SPS, PPS, IDR slice

        let avcc_cfg = build_avc_decoder_config(sps.as_ref().unwrap(), pps.as_ref().unwrap());
        assert!(avcc_cfg.len() > 11);
        assert_eq!(avcc_cfg[0], 1);
    }

    #[test]
    fn high_profile_avcc_appends_extension_bytes() {
        let sps = [0x67, 100, 0x00, 0x28, 0xAC, 0xD9];
        let pps = [0x68, 0xEB, 0xE3, 0xCB];
        let cfg = build_avc_decoder_config(&sps, &pps);
        assert_eq!(cfg.len(), 11 + sps.len() + pps.len() + 4);
        assert_eq!(&cfg[cfg.len() - 4..], &[0xFD, 0xF8, 0xF8, 0x00]);

        let main_sps = [0x67, 77, 0x40, 0x1F, 0xAA];
        let main_cfg = build_avc_decoder_config(&main_sps, &pps);
        assert_eq!(main_cfg.len(), 11 + main_sps.len() + pps.len());
    }

    #[test]
    fn leading_and_trailing_zero_8bits_annex_b() {
        let mut stream = Vec::new();
        // leading_zero_8bits + 4-byte start code + AUD (9)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x01, 0x09, 0xF0]);
        // trailing_zero_8bits + 4-byte start code + SPS (7)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x67, 0x4D, 0x40, 0x1F]);
        // 3-byte start code + PPS (8)
        stream.extend_from_slice(&[0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C]);
        // 4-byte start code + Filler (12)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x0C, 0xFF]);
        // 4-byte start code + IDR slice (5)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0x20]);

        assert!(is_annex_b(&stream));
        assert!(!is_annex_b(&[0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x84, 0x00, 0x20]));

        let nalus = split_annex_b_nalus(&stream);
        assert_eq!(nalus.len(), 5);
        assert_eq!(nalus[0], &[0x09, 0xF0]);
        assert_eq!(nalus[1], &[0x67, 0x4D, 0x40, 0x1F]);
        assert_eq!(nalus[2], &[0x68, 0xEE, 0x3C]);
        assert_eq!(nalus[3], &[0x0C, 0xFF]);
        assert_eq!(nalus[4], &[0x65, 0x88, 0x84, 0x00, 0x20]);

        let avc1 = annex_b_to_avcc_avc1_sample(&stream);
        let avc1_nalus = split_avcc_nalus(&avc1);
        assert_eq!(avc1_nalus.len(), 1);
        assert_eq!(avc1_nalus[0], &[0x65, 0x88, 0x84, 0x00, 0x20]);
    }

    #[test]
    fn annex_b_to_avcc_avc1_sample_filters_existing_avcc() {
        let mut avcc = Vec::new();
        for nalu in [
            &[0x09_u8, 0xF0][..],
            &[0x67, 0x4D, 0x40, 0x1F][..],
            &[0x68, 0xEE][..],
            &[0x0C, 0xFF][..],
            &[0x41, 0x9A, 0x22][..],
        ] {
            avcc.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nalu);
        }
        let filtered = annex_b_to_avcc_avc1_sample(&avcc);
        let nalus = split_avcc_nalus(&filtered);
        assert_eq!(nalus.len(), 1);
        assert_eq!(nalus[0], &[0x41, 0x9A, 0x22]);
    }

    #[test]
    fn mf_encoder_enumeration_runs_without_panic() {
        let encoders = enumerate_video_encoders(VideoCodec::H264).unwrap_or_default();
        for e in encoders {
            assert_eq!(e.codec, VideoCodec::H264);
        }
    }
}

