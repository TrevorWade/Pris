use crate::encode::{
    build_aac_audio_specific_config, build_avc_decoder_config, AudioCodec, EncodedAudioPacket,
    EncodedVideoPacket, VideoCodec, VideoEncoderBackend,
};
use crate::{Encoder, MediaError, NodeStats, PipelineNode};

/// Minimal bit-writer for constructing valid H.264 RBSP NAL units with Exp-Golomb fields.
struct BitWriter {
    bytes: Vec<u8>,
    curr: u8,
    bits_in_curr: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            curr: 0,
            bits_in_curr: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.curr = (self.curr << 1) | (bit & 1);
        self.bits_in_curr += 1;
        if self.bits_in_curr == 8 {
            self.bytes.push(self.curr);
            self.curr = 0;
            self.bits_in_curr = 0;
        }
    }

    fn write_bits(&mut self, value: u32, count: u8) {
        for i in (0..count).rev() {
            self.write_bit(((value >> i) & 1) as u8);
        }
    }

    fn write_ue(&mut self, value: u32) {
        let code_num = value + 1;
        let bit_len = 32 - code_num.leading_zeros();
        let leading_zeros = bit_len - 1;
        for _ in 0..leading_zeros {
            self.write_bit(0);
        }
        self.write_bits(code_num, bit_len as u8);
    }

    fn write_se(&mut self, value: i32) {
        let code_num = if value <= 0 {
            ((-value) as u32) * 2
        } else {
            (value as u32) * 2 - 1
        };
        self.write_ue(code_num);
    }

    fn write_rbsp_trailing_bits(&mut self) {
        self.write_bit(1);
        while self.bits_in_curr != 0 {
            self.write_bit(0);
        }
    }

    fn into_bytes(mut self) -> Vec<u8> {
        if self.bits_in_curr > 0 {
            self.curr <<= 8 - self.bits_in_curr;
            self.bytes.push(self.curr);
        }
        self.bytes
    }
}

/// Insert emulation-prevention bytes (`0x03`) into an H.264 RBSP payload.
fn rbsp_to_ebsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 4);
    let mut zeros = 0usize;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

/// Build a valid H.264 Baseline Profile SPS NAL unit (no start code) for the given dimensions.
fn build_h264_sps(width: u32, height: u32) -> Vec<u8> {
    let mb_w = width.div_ceil(16).max(1);
    let mb_h = height.div_ceil(16).max(1);
    let padded_w = mb_w * 16;
    let padded_h = mb_h * 16;
    let crop_right = (padded_w.saturating_sub(width)) / 2;
    let crop_bottom = (padded_h.saturating_sub(height)) / 2;

    let mut bw = BitWriter::new();
    bw.write_bits(0x67, 8); // forbidden=0, nal_ref_idc=3, type=7 (SPS)
    bw.write_bits(66, 8); // profile_idc = Baseline (66)
    bw.write_bits(0xC0, 8); // constraint_set0=1, constraint_set1=1
    bw.write_bits(40, 8); // level_idc = 4.0
    bw.write_ue(0); // seq_parameter_set_id
    bw.write_ue(0); // log2_max_frame_num_minus4 (max_frame_num = 16)
    bw.write_ue(0); // pic_order_cnt_type = 0
    bw.write_ue(0); // log2_max_pic_order_cnt_lsb_minus4
    bw.write_ue(1); // max_num_ref_frames
    bw.write_bit(0); // gaps_in_frame_num_value_allowed_flag
    bw.write_ue(mb_w - 1); // pic_width_in_mbs_minus1
    bw.write_ue(mb_h - 1); // pic_height_in_map_units_minus1
    bw.write_bit(1); // frame_mbs_only_flag = 1
    bw.write_bit(1); // direct_8x8_inference_flag = 1
    if crop_right > 0 || crop_bottom > 0 {
        bw.write_bit(1); // frame_cropping_flag
        bw.write_ue(0);
        bw.write_ue(crop_right);
        bw.write_ue(0);
        bw.write_ue(crop_bottom);
    } else {
        bw.write_bit(0);
    }
    bw.write_bit(0); // vui_parameters_present_flag
    bw.write_rbsp_trailing_bits();

    let rbsp = bw.into_bytes();
    let mut nal = Vec::with_capacity(rbsp.len() + 2);
    nal.push(rbsp[0]);
    nal.extend_from_slice(&rbsp_to_ebsp(&rbsp[1..]));
    nal
}

/// Build a valid H.264 PPS NAL unit (no start code).
fn build_h264_pps() -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_bits(0x68, 8); // forbidden=0, nal_ref_idc=3, type=8 (PPS)
    bw.write_ue(0); // pic_parameter_set_id
    bw.write_ue(0); // seq_parameter_set_id
    bw.write_bit(0); // entropy_coding_mode_flag = CAVLC
    bw.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
    bw.write_ue(0); // num_slice_groups_minus1
    bw.write_ue(0); // num_ref_idx_l0_default_active_minus1
    bw.write_ue(0); // num_ref_idx_l1_default_active_minus1
    bw.write_bit(0); // weighted_pred_flag
    bw.write_bits(0, 2); // weighted_bipred_idc
    bw.write_se(0); // pic_init_qp_minus26
    bw.write_se(0); // pic_init_qs_minus26
    bw.write_se(0); // chroma_qp_index_offset
    bw.write_bit(0); // deblocking_filter_control_present_flag
    bw.write_bit(0); // constrained_intra_pred_flag
    bw.write_bit(0); // redundant_pic_cnt_present_flag
    bw.write_rbsp_trailing_bits();

    let rbsp = bw.into_bytes();
    let mut nal = Vec::with_capacity(rbsp.len() + 2);
    nal.push(rbsp[0]);
    nal.extend_from_slice(&rbsp_to_ebsp(&rbsp[1..]));
    nal
}

/// Build a minimal syntactically valid H.264 IDR or P-slice NAL unit (no start code).
fn build_h264_slice_nalu(is_idr: bool, frame_num: u32, idr_pic_id: u32) -> Vec<u8> {
    let mut bw = BitWriter::new();
    if is_idr {
        bw.write_bits(0x65, 8); // nal_ref_idc=3, type=5 (IDR slice)
    } else {
        bw.write_bits(0x41, 8); // nal_ref_idc=2, type=1 (non-IDR slice)
    }
    bw.write_ue(0); // first_mb_in_slice
    bw.write_ue(if is_idr { 7 } else { 5 }); // slice_type: 7=I, 5=P
    bw.write_ue(0); // pic_parameter_set_id
    bw.write_bits(frame_num & 0x0F, 4); // frame_num (4 bits since log2_max_frame_num_minus4=0)
    if is_idr {
        bw.write_ue(idr_pic_id); // idr_pic_id
    }
    bw.write_bits((frame_num * 2) & 0x0F, 4); // pic_order_cnt_lsb (4 bits)
    if !is_idr {
        bw.write_bit(0); // num_ref_idx_active_override_flag
        bw.write_bit(0); // ref_pic_list_modification_flag_l0
    }
    if is_idr {
        bw.write_bit(0); // no_output_of_prior_pics_flag
        bw.write_bit(0); // long_term_reference_flag
    } else {
        bw.write_bit(0); // adaptive_ref_pic_marking_mode_flag
    }
    bw.write_se(0); // slice_qp_delta
    // Minimal macroblock data stub followed by RBSP stop bit
    bw.write_ue(0);
    bw.write_rbsp_trailing_bits();

    let rbsp = bw.into_bytes();
    let mut nal = Vec::with_capacity(rbsp.len() + 2);
    nal.push(rbsp[0]);
    nal.extend_from_slice(&rbsp_to_ebsp(&rbsp[1..]));
    nal
}

/// Build a minimal valid raw AAC-LC frame (`id_syn_ele = ID_END (7)`).
fn build_minimal_aac_lc_frame(channels: u16, seed: u8) -> Vec<u8> {
    let mut bw = BitWriter::new();
    if channels >= 2 {
        // ID_CPE (0x1) + element_instance_tag (0) + common_window (0) + silent fill
        bw.write_bits(0x01, 3); // ID_CPE
        bw.write_bits(0, 4); // element_instance_tag
        bw.write_bit(0); // common_window = 0
        // Left ICS minimal zeroed header
        bw.write_bits(0, 8); // global_gain
        bw.write_bit(0); // ics_reserved_bit
        bw.write_bits(0, 2); // window_sequence = ONLY_LONG
        bw.write_bit(0); // window_shape
        bw.write_bits(0, 6); // max_sfb = 0
        bw.write_bit(0); // predictor_data_present = 0
        bw.write_bit(0); // pulse_data_present
        bw.write_bit(0); // tns_data_present
        bw.write_bit(0); // gain_control_data_present
        // Right ICS minimal zeroed header
        bw.write_bits(0, 8); // global_gain
        bw.write_bit(0); // ics_reserved_bit
        bw.write_bits(0, 2); // window_sequence
        bw.write_bit(0); // window_shape
        bw.write_bits(0, 6); // max_sfb = 0
        bw.write_bit(0); // predictor_data_present = 0
        bw.write_bit(0); // pulse_data_present
        bw.write_bit(0); // tns_data_present
        bw.write_bit(0); // gain_control_data_present
    } else {
        // ID_SCE (0x0) + element_instance_tag (0) + silent ICS
        bw.write_bits(0x00, 3); // ID_SCE
        bw.write_bits(0, 4); // element_instance_tag
        bw.write_bits(0, 8); // global_gain
        bw.write_bit(0); // ics_reserved_bit
        bw.write_bits(0, 2); // window_sequence
        bw.write_bit(0); // window_shape
        bw.write_bits(0, 6); // max_sfb = 0
        bw.write_bit(0); // predictor_data_present = 0
        bw.write_bit(0); // pulse_data_present
        bw.write_bit(0); // tns_data_present
        bw.write_bit(0); // gain_control_data_present
    }
    // ID_FIL (0x6) carrying a deterministic marker byte for test differentiation
    bw.write_bits(0x06, 3); // ID_FIL
    bw.write_bits(1, 4); // count = 1
    bw.write_bits(seed as u32, 8);
    // ID_END (0x7)
    bw.write_bits(0x07, 3);
    bw.into_bytes()
}

/// Deterministic software/synthetic encoder for headless unit and integration tests.
/// Produces valid Annex-B/AVCC H.264 IDR/P-frame bitstreams and minimal AAC-LC frames
/// with zero OS/GPU/ffmpeg dependencies.
pub struct SyntheticMediaEncoder {
    id: String,
    width: u32,
    height: u32,
    fps: u32,
    gop_size: u32,
    sample_rate: u32,
    channels: u16,
    use_annex_b: bool,
    running: bool,
    sps: Vec<u8>,
    pps: Vec<u8>,
    avcc_config: Vec<u8>,
    audio_specific_config: Vec<u8>,
    idr_counter: u32,
    video_frames_encoded: u64,
    audio_frames_encoded: u64,
}

impl SyntheticMediaEncoder {
    pub fn new(width: u32, height: u32, fps: u32, gop_size: u32) -> Self {
        let safe_fps = fps.max(1);
        let safe_gop = gop_size.max(1);
        let sample_rate = 48_000;
        let channels = 2;
        let sps = build_h264_sps(width.max(16), height.max(16));
        let pps = build_h264_pps();
        let avcc_config = build_avc_decoder_config(&sps, &pps);
        let audio_specific_config = build_aac_audio_specific_config(sample_rate, channels);

        Self {
            id: "synthetic-encoder".to_string(),
            width: width.max(16),
            height: height.max(16),
            fps: safe_fps,
            gop_size: safe_gop,
            sample_rate,
            channels,
            use_annex_b: false,
            running: false,
            sps,
            pps,
            avcc_config,
            audio_specific_config,
            idr_counter: 0,
            video_frames_encoded: 0,
            audio_frames_encoded: 0,
        }
    }

    /// Output Annex-B start-code framed H.264 NAL units instead of AVCC.
    pub fn with_annex_b(mut self, annex_b: bool) -> Self {
        self.use_annex_b = annex_b;
        self
    }

    pub fn with_audio_format(mut self, sample_rate: u32, channels: u16) -> Self {
        self.sample_rate = sample_rate.max(8_000);
        self.channels = channels.max(1);
        self.audio_specific_config = build_aac_audio_specific_config(self.sample_rate, self.channels);
        self
    }

    pub fn backend(&self) -> VideoEncoderBackend {
        VideoEncoderBackend::Synthetic
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn gop_size(&self) -> u32 {
        self.gop_size
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn sps(&self) -> &[u8] {
        &self.sps
    }

    pub fn pps(&self) -> &[u8] {
        &self.pps
    }

    pub fn avcc_config(&self) -> &[u8] {
        &self.avcc_config
    }

    pub fn audio_specific_config(&self) -> &[u8] {
        &self.audio_specific_config
    }

    pub fn frame_duration_ms(&self) -> u32 {
        (1_000 / self.fps).max(1)
    }

    pub fn audio_frame_duration_ms(&self) -> u32 {
        ((1_024_u64 * 1_000) / self.sample_rate as u64).max(1) as u32
    }

    /// Encode a deterministic video access unit for `frame_index` at `pts_ms`.
    pub fn encode_video_frame(&mut self, frame_index: u64, pts_ms: u64) -> EncodedVideoPacket {
        let is_keyframe = frame_index.is_multiple_of(self.gop_size as u64);
        let frame_num = (frame_index % self.gop_size as u64) as u32;
        if is_keyframe {
            self.idr_counter = self.idr_counter.wrapping_add(1);
        }
        let slice = build_h264_slice_nalu(is_keyframe, frame_num, self.idr_counter);

        let mut data = Vec::new();
        if self.use_annex_b {
            if is_keyframe {
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&self.sps);
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&self.pps);
            }
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(&slice);
        } else {
            if is_keyframe {
                data.extend_from_slice(&(self.sps.len() as u32).to_be_bytes());
                data.extend_from_slice(&self.sps);
                data.extend_from_slice(&(self.pps.len() as u32).to_be_bytes());
                data.extend_from_slice(&self.pps);
            }
            data.extend_from_slice(&(slice.len() as u32).to_be_bytes());
            data.extend_from_slice(&slice);
        }

        self.video_frames_encoded += 1;
        EncodedVideoPacket {
            pts_ms,
            dts_ms: pts_ms,
            duration_ms: self.frame_duration_ms(),
            is_keyframe,
            codec: VideoCodec::H264,
            data,
        }
    }

    /// Encode a deterministic AAC-LC frame for `track_id` at `pts_ms`.
    pub fn encode_audio_frame(
        &mut self,
        track_id: u8,
        frame_index: u64,
        pts_ms: u64,
    ) -> EncodedAudioPacket {
        let seed = (track_id.wrapping_mul(31)).wrapping_add((frame_index & 0xFF) as u8);
        let data = build_minimal_aac_lc_frame(self.channels, seed);
        self.audio_frames_encoded += 1;
        EncodedAudioPacket {
            track_id,
            pts_ms,
            duration_ms: self.audio_frame_duration_ms(),
            sample_rate: self.sample_rate,
            channels: self.channels,
            codec: AudioCodec::Aac,
            data,
        }
    }

    /// Generate a synchronized sequence of video packets and multi-track audio packets
    /// covering `[0, duration_ms)`.
    pub fn generate_sequence(
        &mut self,
        duration_ms: u64,
        audio_track_ids: &[u8],
    ) -> (Vec<EncodedVideoPacket>, Vec<EncodedAudioPacket>) {
        let mut video = Vec::new();
        let mut audio = Vec::new();

        let video_count = ((duration_ms * self.fps as u64) / 1_000).max(1);
        for i in 0..video_count {
            let pts_ms = (i * 1_000) / self.fps as u64;
            video.push(self.encode_video_frame(i, pts_ms));
        }

        let total_samples = (duration_ms * self.sample_rate as u64) / 1_000;
        let audio_count = (total_samples / 1_024).max(1);
        for &track_id in audio_track_ids {
            for j in 0..audio_count {
                let pts_ms = (j * 1_024 * 1_000) / self.sample_rate as u64;
                audio.push(self.encode_audio_frame(track_id, j, pts_ms));
            }
        }

        (video, audio)
    }
}

impl Default for SyntheticMediaEncoder {
    fn default() -> Self {
        Self::new(1280, 720, 30, 30)
    }
}

impl PipelineNode for SyntheticMediaEncoder {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        "Synthetic Media Encoder (H.264 + AAC)"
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
            input_fps: if self.running { self.fps as f32 } else { 0.0 },
            output_fps: if self.running { self.fps as f32 } else { 0.0 },
            dropped_frames: 0,
            queue_depth: 0,
        }
    }
}

impl Encoder for SyntheticMediaEncoder {}
