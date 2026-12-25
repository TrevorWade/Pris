use std::sync::Mutex;

use crate::encode::{
    build_aac_audio_specific_config, AudioCodec, AudioEncoderConfig, EncodedAudioPacket,
};
use crate::{Encoder, MediaError, NodeStats, PipelineNode};

/// Windows Media Foundation AAC-LC audio encoder (`CLSID_AACMFTEncoder`).
pub struct MfAudioEncoder {
    id: String,
    config: AudioEncoderConfig,
    audio_specific_config: Vec<u8>,
    running: bool,
    frames_encoded: u64,
    #[cfg(target_os = "windows")]
    session: Mutex<Option<win::MfAudioSession>>,
    #[cfg(not(target_os = "windows"))]
    _phantom: Mutex<()>,
}

impl MfAudioEncoder {
    pub fn new(config: AudioEncoderConfig) -> Self {
        let asc = build_aac_audio_specific_config(config.sample_rate, config.channels);
        Self {
            id: "mf-audio-encoder".to_string(),
            config,
            audio_specific_config: asc,
            running: false,
            frames_encoded: 0,
            #[cfg(target_os = "windows")]
            session: Mutex::new(None),
            #[cfg(not(target_os = "windows"))]
            _phantom: Mutex::new(()),
        }
    }

    pub fn config(&self) -> &AudioEncoderConfig {
        &self.config
    }

    /// 2-byte (or MFT-supplied) MPEG-4 `AudioSpecificConfig` for MP4 `esds` boxes.
    pub fn audio_specific_config(&self) -> &[u8] {
        &self.audio_specific_config
    }

    /// Encode interleaved 16-bit PCM samples for `track_id` into zero or more AAC-LC packets.
    pub fn encode_pcm_i16(
        &mut self,
        track_id: u8,
        samples: &[i16],
        pts_ms: u64,
    ) -> Result<Vec<EncodedAudioPacket>, MediaError> {
        if !self.running {
            return Err(MediaError::Other(
                "MfAudioEncoder must be started before encoding".to_string(),
            ));
        }
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(target_os = "windows")]
        {
            let mut guard = self
                .session
                .lock()
                .map_err(|_| MediaError::Other("MfAudioEncoder lock poisoned".to_string()))?;
            let session = guard.as_mut().ok_or_else(|| {
                MediaError::Other("MfAudioEncoder session is not initialized".to_string())
            })?;
            let packets = session.encode_pcm_i16(track_id, samples, pts_ms, &self.config)?;
            self.frames_encoded += packets.len() as u64;
            Ok(packets)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (track_id, samples, pts_ms);
            Err(MediaError::Other(
                "Media Foundation AAC encoder is only supported on Windows".to_string(),
            ))
        }
    }

    /// Drain remaining AAC frames queued inside the encoder.
    pub fn flush(&mut self, track_id: u8) -> Result<Vec<EncodedAudioPacket>, MediaError> {
        #[cfg(target_os = "windows")]
        {
            let mut guard = self
                .session
                .lock()
                .map_err(|_| MediaError::Other("MfAudioEncoder lock poisoned".to_string()))?;
            if let Some(session) = guard.as_mut() {
                session.drain(track_id, &self.config)
            } else {
                Ok(Vec::new())
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = track_id;
            Ok(Vec::new())
        }
    }
}

impl PipelineNode for MfAudioEncoder {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        "Media Foundation AAC Audio Encoder"
    }

    fn start(&mut self) -> Result<(), MediaError> {
        #[cfg(target_os = "windows")]
        {
            let (session, asc) = win::MfAudioSession::open(&self.config)?;
            if !asc.is_empty() {
                self.audio_specific_config = asc;
            }
            let mut guard = self
                .session
                .lock()
                .map_err(|_| MediaError::Other("MfAudioEncoder lock poisoned".to_string()))?;
            *guard = Some(session);
            self.running = true;
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(MediaError::Other(
                "Media Foundation AAC encoder is only supported on Windows".to_string(),
            ))
        }
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.running = false;
        #[cfg(target_os = "windows")]
        {
            if let Ok(mut guard) = self.session.lock() {
                *guard = None;
            }
        }
        Ok(())
    }

    fn stats(&self) -> NodeStats {
        let rate = if self.running {
            (self.config.sample_rate as f32) / 1_024.0
        } else {
            0.0
        };
        NodeStats {
            input_fps: rate,
            output_fps: rate,
            dropped_frames: 0,
            queue_depth: if self.running { 1 } else { 0 },
        }
    }
}

impl Encoder for MfAudioEncoder {}

#[cfg(target_os = "windows")]
mod win {
    use std::ptr;

    use windows::Win32::Media::MediaFoundation::{
        AACMFTEncoder, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFAudioFormat_AAC,
        MFAudioFormat_PCM, MFMediaType_Audio, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
        MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
        MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
        MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

    use super::*;
    use crate::encode::mf_video::win_guard_helper;

    pub struct MfAudioSession {
        // Field declaration order matters in Rust: dropped top-to-bottom.
        // Release transform BEFORE _guard (MFShutdown + CoUninitialize).
        transform: IMFTransform,
        output_buf_size: u32,
        last_pts_ms: u64,
        _guard: win_guard_helper::MfGuardToken,
    }

    // SAFETY: Exclusively accessed behind Mutex inside MfAudioEncoder with COINIT_MULTITHREADED.
    unsafe impl Send for MfAudioSession {}

    impl MfAudioSession {
        pub fn open(config: &AudioEncoderConfig) -> Result<(Self, Vec<u8>), MediaError> {
            let guard = win_guard_helper::MfGuardToken::new()?;
            unsafe {
                let transform: IMFTransform =
                    CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| MediaError::Other(format!("CLSID_AACMFTEncoder init failed: {e}")))?;

                let input_type: IMFMediaType = MFCreateMediaType()
                    .map_err(|e| MediaError::Other(format!("MFCreateMediaType audio in failed: {e}")))?;
                let block_align = config.channels.max(1) * 2;
                let avg_bytes_in = config.sample_rate * block_align as u32;
                input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| MediaError::Other(e.to_string()))?;
                input_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).map_err(|e| MediaError::Other(e.to_string()))?;
                input_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(|e| MediaError::Other(e.to_string()))?;
                input_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, config.sample_rate).map_err(|e| MediaError::Other(e.to_string()))?;
                input_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, config.channels as u32).map_err(|e| MediaError::Other(e.to_string()))?;
                input_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align as u32).map_err(|e| MediaError::Other(e.to_string()))?;
                input_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_in).map_err(|e| MediaError::Other(e.to_string()))?;

                transform
                    .SetInputType(0, &input_type, 0)
                    .map_err(|e| MediaError::Other(format!("AAC SetInputType failed: {e}")))?;

                let output_type: IMFMediaType = MFCreateMediaType()
                    .map_err(|e| MediaError::Other(format!("MFCreateMediaType audio out failed: {e}")))?;
                output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| MediaError::Other(e.to_string()))?;
                output_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(|e| MediaError::Other(e.to_string()))?;
                output_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(|e| MediaError::Other(e.to_string()))?;
                output_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, config.sample_rate).map_err(|e| MediaError::Other(e.to_string()))?;
                output_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, config.channels as u32).map_err(|e| MediaError::Other(e.to_string()))?;
                output_type
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, (config.bitrate_bps / 8).max(12_000))
                    .map_err(|e| MediaError::Other(e.to_string()))?;
                output_type
                    .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0) // Raw AAC frames (no ADTS)
                    .map_err(|e| MediaError::Other(e.to_string()))?;

                transform
                    .SetOutputType(0, &output_type, 0)
                    .map_err(|e| MediaError::Other(format!("AAC SetOutputType failed: {e}")))?;

                let mut asc = Vec::new();
                if let Ok(curr_out) = transform.GetOutputCurrentType(0) {
                    if let Ok(blob_size) = curr_out.GetBlobSize(&MF_MT_USER_DATA) {
                        if blob_size >= 14 {
                            // HEAACWAVEINFO header is 12 bytes before AudioSpecificConfig
                            let mut blob = vec![0u8; blob_size as usize];
                            if curr_out.GetBlob(&MF_MT_USER_DATA, &mut blob, None).is_ok() {
                                asc = blob[12..].to_vec();
                            }
                        }
                    }
                }

                let output_buf_size = transform
                    .GetOutputStreamInfo(0)
                    .map(|s| s.cbSize.max(8_192))
                    .unwrap_or(8_192);

                transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                    .map_err(|e| MediaError::Other(format!("AAC BEGIN_STREAMING failed: {e}")))?;
                transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .map_err(|e| MediaError::Other(format!("AAC START_OF_STREAM failed: {e}")))?;

                Ok((
                    Self {
                        _guard: guard,
                        transform,
                        output_buf_size,
                        last_pts_ms: 0,
                    },
                    asc,
                ))
            }
        }

        pub fn encode_pcm_i16(
            &mut self,
            track_id: u8,
            samples: &[i16],
            pts_ms: u64,
            config: &AudioEncoderConfig,
        ) -> Result<Vec<EncodedAudioPacket>, MediaError> {
            unsafe {
                let byte_len = std::mem::size_of_val(samples) as u32;
                let sample: IMFSample = MFCreateSample()
                    .map_err(|e| MediaError::Other(format!("MFCreateSample audio failed: {e}")))?;
                let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(byte_len)
                    .map_err(|e| MediaError::Other(format!("MFCreateMemoryBuffer audio failed: {e}")))?;

                let mut ptr_buf: *mut u8 = ptr::null_mut();
                buffer.Lock(&mut ptr_buf, None, None).map_err(|e| MediaError::Other(e.to_string()))?;
                ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), ptr_buf, byte_len as usize);
                buffer.Unlock().map_err(|e| MediaError::Other(e.to_string()))?;
                buffer.SetCurrentLength(byte_len).map_err(|e| MediaError::Other(e.to_string()))?;

                let frame_count = samples.len() / config.channels.max(1) as usize;
                let dur_100ns = ((frame_count as i64) * 10_000_000) / config.sample_rate.max(1) as i64;

                sample.AddBuffer(&buffer).map_err(|e| MediaError::Other(e.to_string()))?;
                sample.SetSampleTime((pts_ms as i64) * 10_000).map_err(|e| MediaError::Other(e.to_string()))?;
                sample.SetSampleDuration(dur_100ns).map_err(|e| MediaError::Other(e.to_string()))?;
                self.last_pts_ms = pts_ms;

                self.transform
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| MediaError::Other(format!("AAC ProcessInput failed: {e}")))?;

                self.collect_outputs(track_id, config)
            }
        }

        pub fn drain(
            &mut self,
            track_id: u8,
            config: &AudioEncoderConfig,
        ) -> Result<Vec<EncodedAudioPacket>, MediaError> {
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                let packets = self.collect_outputs(track_id, config)?;
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                Ok(packets)
            }
        }

        fn collect_outputs(
            &mut self,
            track_id: u8,
            config: &AudioEncoderConfig,
        ) -> Result<Vec<EncodedAudioPacket>, MediaError> {
            let mut packets = Vec::new();
            let default_dur_ms = ((1_024_u64 * 1_000) / config.sample_rate.max(1) as u64).max(1) as u32;

            loop {
                let out_sample: IMFSample = unsafe {
                    MFCreateSample()
                        .map_err(|e| MediaError::Other(format!("MFCreateSample out audio failed: {e}")))?
                };
                let out_buffer: IMFMediaBuffer = unsafe {
                    MFCreateMemoryBuffer(self.output_buf_size)
                        .map_err(|e| MediaError::Other(format!("MFCreateMemoryBuffer out audio failed: {e}")))?
                };
                unsafe {
                    out_sample.AddBuffer(&out_buffer).map_err(|e| MediaError::Other(e.to_string()))?;
                }

                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(out_sample)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;

                let hr = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };
                let produced = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
                let _ = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

                match hr {
                    Ok(()) => {
                        if let Some(sample) = produced {
                            unsafe {
                                let contig = sample
                                    .ConvertToContiguousBuffer()
                                    .map_err(|e| MediaError::Other(e.to_string()))?;
                                let mut ptr_buf: *mut u8 = ptr::null_mut();
                                let mut len = 0u32;
                                contig.Lock(&mut ptr_buf, None, Some(&mut len)).map_err(|e| MediaError::Other(e.to_string()))?;
                                let data = std::slice::from_raw_parts(ptr_buf, len as usize).to_vec();
                                let _ = contig.Unlock();

                                let pts_ms = sample
                                    .GetSampleTime()
                                    .map(|t| (t.max(0) / 10_000) as u64)
                                    .unwrap_or(self.last_pts_ms);
                                let duration_ms = sample
                                    .GetSampleDuration()
                                    .map(|d| (d.max(0) / 10_000) as u32)
                                    .unwrap_or(default_dur_ms);

                                packets.push(EncodedAudioPacket {
                                    track_id,
                                    pts_ms,
                                    duration_ms,
                                    sample_rate: config.sample_rate,
                                    channels: config.channels,
                                    codec: AudioCodec::Aac,
                                    data,
                                });
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(MediaError::Other(format!("AAC ProcessOutput failed: {e}"))),
                }
            }
            Ok(packets)
        }
    }

    impl Drop for MfAudioSession {
        fn drop(&mut self) {
            unsafe {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            }
        }
    }
}
