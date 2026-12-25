use std::sync::Mutex;

use crate::encode::{
    detect_encoder_backend, EncodedVideoPacket, VideoCodec, VideoEncoderBackend,
    VideoEncoderConfig, VideoEncoderInfo,
};
use crate::{Encoder, MediaError, NodeStats, PipelineNode};

/// Enumerate all available Windows Media Foundation video encoders for `codec`,
/// ordered hardware-first (vendor-agnostic: AMD AMF, NVIDIA NVENC, Intel QSV, etc.)
/// followed by software MFT fallbacks.
pub fn enumerate_video_encoders(codec: VideoCodec) -> Result<Vec<VideoEncoderInfo>, MediaError> {
    #[cfg(target_os = "windows")]
    {
        win::enumerate_encoders(codec)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = codec;
        Ok(Vec::new())
    }
}

/// Vendor-agnostic Windows Media Foundation video encoder.
/// Automatically prefers hardware MFTs (AMD AMF, NVIDIA NVENC, Intel QSV, or any GPU encoder),
/// including async MFTs with optional D3D11 device manager binding, and falls back cleanly to
/// software Media Foundation H.264/HEVC encoding when no hardware encoder is available or fails
/// to initialize.
pub struct MfVideoEncoder {
    id: String,
    config: VideoEncoderConfig,
    selected_info: Option<VideoEncoderInfo>,
    running: bool,
    frames_encoded: u64,
    #[cfg(target_os = "windows")]
    session: Mutex<Option<win::MfVideoSession>>,
    #[cfg(not(target_os = "windows"))]
    _phantom: Mutex<()>,
}

impl MfVideoEncoder {
    pub fn new(config: VideoEncoderConfig) -> Self {
        Self {
            id: "mf-video-encoder".to_string(),
            config,
            selected_info: None,
            running: false,
            frames_encoded: 0,
            #[cfg(target_os = "windows")]
            session: Mutex::new(None),
            #[cfg(not(target_os = "windows"))]
            _phantom: Mutex::new(()),
        }
    }

    /// Select the best available encoder metadata for the given codec without opening a session.
    pub fn select_best_encoder(
        codec: VideoCodec,
        prefer_hardware: bool,
    ) -> Result<VideoEncoderInfo, MediaError> {
        let encoders = enumerate_video_encoders(codec)?;
        if prefer_hardware {
            if let Some(hw) = encoders.iter().find(|e| e.is_hardware) {
                return Ok(hw.clone());
            }
        }
        encoders.into_iter().next().ok_or_else(|| {
            MediaError::Other(format!("No Media Foundation encoder found for {codec:?}"))
        })
    }

    pub fn config(&self) -> &VideoEncoderConfig {
        &self.config
    }

    pub fn selected_encoder(&self) -> Option<&VideoEncoderInfo> {
        self.selected_info.as_ref()
    }

    pub fn backend(&self) -> Option<VideoEncoderBackend> {
        self.selected_info.as_ref().map(|i| i.backend)
    }

    /// Encode a single NV12 video frame into zero or more H.264/HEVC/AV1 packets.
    pub fn encode_nv12(
        &mut self,
        nv12_data: &[u8],
        pts_ms: u64,
        duration_ms: u32,
    ) -> Result<Vec<EncodedVideoPacket>, MediaError> {
        if !self.running {
            return Err(MediaError::Other(
                "MfVideoEncoder must be started before encoding".to_string(),
            ));
        }
        #[cfg(target_os = "windows")]
        {
            let mut guard = self.session.lock().map_err(|_| {
                MediaError::Other("MfVideoEncoder session lock poisoned".to_string())
            })?;
            let session = guard.as_mut().ok_or_else(|| {
                MediaError::Other("MfVideoEncoder session is not initialized".to_string())
            })?;
            let packets = session.encode_nv12(nv12_data, pts_ms, duration_ms, self.config.codec)?;
            self.frames_encoded += 1;
            Ok(packets)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (nv12_data, pts_ms, duration_ms);
            Err(MediaError::Other(
                "Media Foundation video encoder is only supported on Windows".to_string(),
            ))
        }
    }

    /// Drain any buffered packets from the encoder session.
    pub fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, MediaError> {
        #[cfg(target_os = "windows")]
        {
            let mut guard = self.session.lock().map_err(|_| {
                MediaError::Other("MfVideoEncoder session lock poisoned".to_string())
            })?;
            if let Some(session) = guard.as_mut() {
                session.drain(self.config.codec)
            } else {
                Ok(Vec::new())
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(Vec::new())
        }
    }
}

impl PipelineNode for MfVideoEncoder {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        "Media Foundation Video Encoder"
    }

    fn start(&mut self) -> Result<(), MediaError> {
        #[cfg(target_os = "windows")]
        {
            let (session, info) = win::MfVideoSession::open(&self.config)?;
            let mut guard = self.session.lock().map_err(|_| {
                MediaError::Other("MfVideoEncoder session lock poisoned".to_string())
            })?;
            *guard = Some(session);
            self.selected_info = Some(info);
            self.running = true;
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(MediaError::Other(
                "Media Foundation video encoder is only supported on Windows".to_string(),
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
        NodeStats {
            input_fps: if self.running {
                self.config.fps as f32
            } else {
                0.0
            },
            output_fps: if self.running {
                self.config.fps as f32
            } else {
                0.0
            },
            dropped_frames: 0,
            queue_depth: if self.running { 1 } else { 0 },
        }
    }
}

impl Encoder for MfVideoEncoder {}

#[cfg(target_os = "windows")]
pub(crate) mod win_guard_helper {
    use crate::MediaError;

    pub(crate) struct MfGuardToken {
        _guard: super::win::MfGuard,
    }

    impl MfGuardToken {
        pub(crate) fn new() -> Result<Self, MediaError> {
            super::win::MfGuard::new().map(|guard| Self { _guard: guard })
        }
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::collections::{HashSet, VecDeque};
    use std::ptr;

    use windows::core::{GUID, Interface};
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, VARIANT_BOOL, VARIANT_FALSE, VARIANT_TRUE};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
        IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample,
        IMFTransform, MEError, METransformDrainComplete,
        METransformHaveOutput, METransformNeedInput, MFCreateDXGIDeviceManager,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFShutdown,
        MFStartup, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
        MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
        MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_INFO,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
        MFT_TRANSFORM_CLSID_Attribute, MF_EVENT_FLAG_NO_WAIT, MF_E_BUFFERTOOSMALL,
        MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
        MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
        MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
        MF_VERSION, MFSampleExtension_CleanPoint, MFSampleExtension_DecodeTimestamp,
        MFSTARTUP_NOSOCKET,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Variant::{
        VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
    };

    use super::*;
    use crate::encode::is_h264_keyframe;

    const MAX_ASYNC_WAIT_EVENTS: usize = 512;
    const MAX_ASYNC_POLL_EVENTS: usize = 64;
    const MIN_OUTPUT_BUFFER_BYTES: u32 = 1024 * 1024;
    const MAX_OUTPUT_BUFFER_BYTES: u32 = 16 * 1024 * 1024;
    const MAX_STREAM_CHANGE_RETRIES: usize = 4;
    const H264_PROFILE_MAIN: u32 = 77;
    const H264_PROFILE_HIGH: u32 = 100;

    /// RAII guard for COM + Media Foundation initialization.
    pub(crate) struct MfGuard {
        com_initialized: bool,
        mf_started: bool,
    }

    impl MfGuard {
        pub(crate) fn new() -> Result<Self, MediaError> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let com_initialized = if hr.is_ok() {
                true
            } else if hr == RPC_E_CHANGED_MODE {
                false
            } else {
                return Err(MediaError::Other(format!("CoInitializeEx failed: {hr:?}")));
            };

            let mf_res = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) };
            if let Err(err) = mf_res {
                if com_initialized {
                    unsafe { CoUninitialize() };
                }
                return Err(MediaError::Other(format!("MFStartup failed: {err}")));
            }

            Ok(Self {
                com_initialized,
                mf_started: true,
            })
        }
    }

    impl Drop for MfGuard {
        fn drop(&mut self) {
            if self.mf_started {
                let _ = unsafe { MFShutdown() };
            }
            if self.com_initialized {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct D3d11ManagerHolder {
        _device: ID3D11Device,
        manager: IMFDXGIDeviceManager,
    }

    fn create_d3d11_device_manager() -> Result<D3d11ManagerHolder, MediaError> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| MediaError::Other(format!("D3D11CreateDevice failed: {e}")))?;
        }
        let device = device.ok_or_else(|| MediaError::Other("D3D11 device was null".to_string()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)
                .map_err(|e| MediaError::Other(format!("MFCreateDXGIDeviceManager failed: {e}")))?;
        }
        let manager =
            manager.ok_or_else(|| MediaError::Other("IMFDXGIDeviceManager was null".to_string()))?;
        unsafe {
            manager
                .ResetDevice(&device, reset_token)
                .map_err(|e| MediaError::Other(format!("ResetDevice failed: {e}")))?;
        }

        Ok(D3d11ManagerHolder {
            _device: device,
            manager,
        })
    }

    fn codec_to_mf_subtype(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::Av1 => MFVideoFormat_AV1,
        }
    }

    fn read_friendly_name(activate: &IMFActivate) -> String {
        unsafe {
            let mut len = 0u32;
            if activate
                .GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
                .map(|l| len = l)
                .is_err()
            {
                return "Unknown MFT Encoder".to_string();
            }
            let mut buf = vec![0u16; len as usize + 1];
            if activate
                .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
                .is_ok()
            {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                String::from_utf16_lossy(&buf[..end])
            } else {
                "Unknown MFT Encoder".to_string()
            }
        }
    }

    fn read_clsid(activate: &IMFActivate) -> Option<String> {
        unsafe {
            activate
                .GetGUID(&MFT_TRANSFORM_CLSID_Attribute)
                .ok()
                .map(|g| format!("{g:?}"))
        }
    }

    struct EnumeratedActivate {
        activate: IMFActivate,
        info: VideoEncoderInfo,
    }

    fn enum_group(
        codec: VideoCodec,
        flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
        is_hardware: bool,
    ) -> Result<Vec<EnumeratedActivate>, MediaError> {
        let output_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: codec_to_mf_subtype(codec),
        };

        let mut pp_activate: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count = 0u32;

        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&output_type),
                &mut pp_activate,
                &mut count,
            )
            .map_err(|e| MediaError::Other(format!("MFTEnumEx failed: {e}")))?;
        }

        let mut results = Vec::new();
        if !pp_activate.is_null() && count > 0 {
            let slice = unsafe { std::slice::from_raw_parts_mut(pp_activate, count as usize) };
            for slot in slice.iter_mut() {
                if let Some(activate) = slot.take() {
                    let friendly_name = read_friendly_name(&activate);
                    let clsid = read_clsid(&activate);
                    let backend = detect_encoder_backend(&friendly_name, is_hardware);
                    results.push(EnumeratedActivate {
                        activate,
                        info: VideoEncoderInfo {
                            friendly_name,
                            backend,
                            is_hardware,
                            codec,
                            clsid,
                        },
                    });
                }
            }
            unsafe { CoTaskMemFree(Some(pp_activate.cast())) };
        }

        Ok(results)
    }

    fn collect_candidates(
        codec: VideoCodec,
        prefer_hardware: bool,
    ) -> Vec<EnumeratedActivate> {
        let mut list = Vec::new();
        let mut seen_clsids: HashSet<String> = HashSet::new();

        if prefer_hardware {
            // Hardware MFTs (AMD AMF, NVIDIA NVENC, Intel QSV, etc.) are commonly async MFTs.
            if let Ok(hw) = enum_group(
                codec,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                true,
            ) {
                for item in hw {
                    // Only treat items whose backend is actually hardware or discovered in HW pass;
                    // filter out pure "H264 Encoder MFT" software entries if ASYNCMFT surfaced them.
                    let lower = item.info.friendly_name.to_ascii_lowercase();
                    let looks_generic_sw =
                        lower == "h264 encoder mft" || lower == "hevc encoder mft";
                    if looks_generic_sw {
                        continue;
                    }
                    if let Some(ref clsid) = item.info.clsid {
                        if !seen_clsids.insert(clsid.clone()) {
                            continue;
                        }
                    }
                    list.push(item);
                }
            }
        }

        // Software encoders (sync or async) as universal fallback.
        if let Ok(sw) = enum_group(
            codec,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            false,
        ) {
            for item in sw {
                if let Some(ref clsid) = item.info.clsid {
                    if !seen_clsids.insert(clsid.clone()) {
                        continue;
                    }
                }
                list.push(item);
            }
        }

        list
    }

    pub fn enumerate_encoders(codec: VideoCodec) -> Result<Vec<VideoEncoderInfo>, MediaError> {
        let _guard = MfGuard::new()?;
        Ok(collect_candidates(codec, true)
            .into_iter()
            .map(|c| c.info)
            .collect())
    }

    fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
        ((hi as u64) << 32) | (lo as u64)
    }

    fn variant_u32(val: u32) -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_UI4,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 { ulVal: val },
                }),
            },
        }
    }

    fn variant_bool(val: bool) -> VARIANT {
        let b: VARIANT_BOOL = if val { VARIANT_TRUE } else { VARIANT_FALSE };
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_BOOL,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 { boolVal: b },
                }),
            },
        }
    }

    fn configure_codec_api(transform: &IMFTransform, config: &VideoEncoderConfig) {
        let Ok(codec_api) = transform.cast::<ICodecAPI>() else {
            tracing::debug!("Encoder transform does not expose ICodecAPI");
            return;
        };
        unsafe {
            // Disable B-frames so dts == pts monotonically and avoid 16/50ms stts jitter.
            let b_frames = variant_u32(0);
            if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &b_frames) {
                tracing::debug!(error = %e, "ICodecAPI SetValue(DefaultBPictureCount=0) failed");
            }

            let gop_size = variant_u32(config.keyframe_interval_frames.max(1));
            if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop_size) {
                tracing::debug!(error = %e, "ICodecAPI SetValue(GOPSize={}) failed", config.keyframe_interval_frames.max(1));
            }

            let low_latency = variant_bool(true);
            if let Err(e) = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &low_latency) {
                tracing::debug!(error = %e, "ICodecAPI SetValue(LowLatencyMode=true) failed");
            }

            let bitrate = variant_u32(config.bitrate_bps);
            if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate) {
                tracing::debug!(error = %e, "ICodecAPI SetValue(CommonMeanBitRate={}) failed", config.bitrate_bps);
            }
        }
    }

    fn unlock_async_transform(transform: &IMFTransform) -> (Option<IMFMediaEventGenerator>, bool) {
        let mut event_gen = None;
        let mut d3d11_aware = false;

        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            let is_async = unsafe {
                attrs
                    .GetUINT32(&MF_TRANSFORM_ASYNC)
                    .map(|v| v != 0)
                    .unwrap_or(false)
            };
            if is_async {
                unsafe {
                    if let Err(e) = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) {
                        tracing::debug!(error = %e, "Failed to unlock async MFT");
                    }
                }
                event_gen = transform.cast::<IMFMediaEventGenerator>().ok();
            }

            d3d11_aware = unsafe {
                attrs
                    .GetUINT32(&MF_SA_D3D11_AWARE)
                    .map(|v| v != 0)
                    .unwrap_or(false)
            };
        }

        (event_gen, d3d11_aware)
    }

    fn try_bind_d3d_manager(transform: &IMFTransform) -> Option<D3d11ManagerHolder> {
        let holder = match create_d3d11_device_manager() {
            Ok(h) => h,
            Err(e) => {
                tracing::debug!(error = %e, "Failed to create D3D11 device manager");
                return None;
            }
        };
        let raw_ptr = holder.manager.as_raw() as usize;
        let hr = unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_ptr) };
        if let Err(e) = hr {
            tracing::debug!(error = %e, "MFT_MESSAGE_SET_D3D_MANAGER failed");
            return None;
        }
        Some(holder)
    }

    fn output_stream_provides_samples(flags: u32) -> bool {
        let mask =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        (flags & mask) != 0
    }

    fn set_h264_output_type(
        transform: &IMFTransform,
        output_type: &IMFMediaType,
        codec: VideoCodec,
    ) -> Result<(), MediaError> {
        unsafe {
            if codec == VideoCodec::H264 {
                if let Err(e) = output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_MAIN) {
                    tracing::debug!(error = %e, "Failed to set H264 Main profile attribute");
                }
                if transform.SetOutputType(0, output_type, 0).is_ok() {
                    return Ok(());
                }
                tracing::debug!("SetOutputType with H264 Main profile (77) failed; retrying High (100)");
                let _ = output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_HIGH);
                if transform.SetOutputType(0, output_type, 0).is_ok() {
                    return Ok(());
                }
                tracing::debug!("SetOutputType with H264 High profile (100) failed; retrying without profile");
                let _ = output_type.DeleteItem(&MF_MT_MPEG2_PROFILE);
            }
            transform
                .SetOutputType(0, output_type, 0)
                .map_err(|e| MediaError::Other(format!("SetOutputType failed: {e}")))
        }
    }

    fn configure_transform(
        transform: &IMFTransform,
        config: &VideoEncoderConfig,
    ) -> Result<(bool, u32), MediaError> {
        unsafe {
            let output_type: IMFMediaType = MFCreateMediaType()
                .map_err(|e| MediaError::Other(format!("MFCreateMediaType output failed: {e}")))?;
            output_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| MediaError::Other(format!("Set output major type failed: {e}")))?;
            output_type
                .SetGUID(&MF_MT_SUBTYPE, &codec_to_mf_subtype(config.codec))
                .map_err(|e| MediaError::Other(format!("Set output subtype failed: {e}")))?;
            output_type
                .SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps)
                .map_err(|e| MediaError::Other(format!("Set output bitrate failed: {e}")))?;
            output_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(config.width, config.height))
                .map_err(|e| MediaError::Other(format!("Set output frame size failed: {e}")))?;
            output_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps.max(1), 1))
                .map_err(|e| MediaError::Other(format!("Set output frame rate failed: {e}")))?;
            output_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| {
                    MediaError::Other(format!("Set output interlace mode failed: {e}"))
                })?;
            let _ = output_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));

            set_h264_output_type(transform, &output_type, config.codec)?;

            let input_type: IMFMediaType = MFCreateMediaType()
                .map_err(|e| MediaError::Other(format!("MFCreateMediaType input failed: {e}")))?;
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| MediaError::Other(format!("Set input major type failed: {e}")))?;
            input_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| MediaError::Other(format!("Set input subtype failed: {e}")))?;
            input_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(config.width, config.height))
                .map_err(|e| MediaError::Other(format!("Set input frame size failed: {e}")))?;
            input_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps.max(1), 1))
                .map_err(|e| MediaError::Other(format!("Set input frame rate failed: {e}")))?;
            input_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| MediaError::Other(format!("Set input interlace mode failed: {e}")))?;
            if let Err(e) = input_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, config.width) {
                tracing::debug!(error = %e, "Failed to set MF_MT_DEFAULT_STRIDE");
            }
            let _ = input_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));

            transform
                .SetInputType(0, &input_type, 0)
                .map_err(|e| MediaError::Other(format!("SetInputType failed: {e}")))?;

            // Configure ICodecAPI AFTER media types are set and BEFORE BEGIN_STREAMING.
            configure_codec_api(transform, config);

            let stream_info: MFT_OUTPUT_STREAM_INFO = transform
                .GetOutputStreamInfo(0)
                .map_err(|e| MediaError::Other(format!("GetOutputStreamInfo failed: {e}")))?;
            let mft_provides_samples = output_stream_provides_samples(stream_info.dwFlags);
            let output_buf_size = stream_info.cbSize.max(MIN_OUTPUT_BUFFER_BYTES);

            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| MediaError::Other(format!("BEGIN_STREAMING failed: {e}")))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| MediaError::Other(format!("START_OF_STREAM failed: {e}")))?;

            Ok((mft_provides_samples, output_buf_size))
        }
    }

    pub struct MfVideoSession {
        // Field declaration order matters in Rust: dropped top-to-bottom.
        // Release event_gen and transform BEFORE _d3d_manager, and ALWAYS drop _guard
        // (MFShutdown + CoUninitialize) LAST to prevent access violations.
        event_gen: Option<IMFMediaEventGenerator>,
        transform: IMFTransform,
        _d3d_manager: Option<D3d11ManagerHolder>,
        _guard: MfGuard,
        pending_inputs: usize,
        mft_provides_samples: bool,
        output_buf_size: u32,
        default_frame_duration_ms: u32,
        submitted_pts_ms: VecDeque<u64>,
        last_output_dts_ms: Option<u64>,
        streaming_ended: bool,
    }

    // SAFETY: MfVideoSession is exclusively accessed behind a Mutex inside MfVideoEncoder,
    // COM is initialized multithreaded (COINIT_MULTITHREADED), and D3D11 multithread protection
    // is enabled when a D3D11 device manager is attached.
    unsafe impl Send for MfVideoSession {}

    impl MfVideoSession {
        #[cfg(test)]
        pub(crate) fn debug_session_state(&self) -> (bool, bool, u32) {
            (
                self._d3d_manager.is_some(),
                self.mft_provides_samples,
                self.output_buf_size,
            )
        }

        pub fn open(config: &VideoEncoderConfig) -> Result<(Self, VideoEncoderInfo), MediaError> {
            let guard = MfGuard::new()?;
            let candidates = collect_candidates(config.codec, config.prefer_hardware);

            if candidates.is_empty() {
                return Err(MediaError::Other(format!(
                    "No usable Media Foundation video encoder found for {:?}",
                    config.codec
                )));
            }

            let default_frame_duration_ms = (1_000 / config.fps.max(1)).max(1);
            let mut last_err = String::new();

            for candidate in candidates {
                let transform_res: Result<IMFTransform, _> =
                    unsafe { candidate.activate.ActivateObject() };
                let transform = match transform_res {
                    Ok(t) => t,
                    Err(e) => {
                        last_err = format!(
                            "ActivateObject({}) failed: {e}",
                            candidate.info.friendly_name
                        );
                        continue;
                    }
                };

                // Unlock async MFTs BEFORE configuring media types.
                // Do NOT bind MFT_MESSAGE_SET_D3D_MANAGER when feeding CPU MFCreateMemoryBuffer
                // samples; only retry with a D3D11 manager if configuring without it fails.
                let (event_gen, d3d11_aware) = unlock_async_transform(&transform);
                let mut d3d_manager = None;

                let cfg_res = match configure_transform(&transform, config) {
                    Ok(ok) => Ok(ok),
                    Err(err_no_d3d) if d3d11_aware => {
                        tracing::warn!(
                            encoder = %candidate.info.friendly_name,
                            error = %err_no_d3d,
                            "Configuring MFT without D3D11 manager failed; retrying with D3D11 manager"
                        );
                        if let Some(holder) = try_bind_d3d_manager(&transform) {
                            d3d_manager = Some(holder);
                            configure_transform(&transform, config)
                        } else {
                            Err(err_no_d3d)
                        }
                    }
                    Err(err_no_d3d) => Err(err_no_d3d),
                };

                match cfg_res {
                    Ok((mft_provides_samples, output_buf_size)) => {
                        tracing::info!(
                            encoder = %candidate.info.friendly_name,
                            d3d_bound = d3d_manager.is_some(),
                            mft_provides_samples,
                            output_buf_size,
                            "Opened Media Foundation video encoder"
                        );
                        return Ok((
                            Self {
                                event_gen,
                                transform,
                                _d3d_manager: d3d_manager,
                                _guard: guard,
                                pending_inputs: 0,
                                mft_provides_samples,
                                output_buf_size,
                                default_frame_duration_ms,
                                submitted_pts_ms: VecDeque::new(),
                                last_output_dts_ms: None,
                                streaming_ended: false,
                            },
                            candidate.info,
                        ));
                    }
                    Err(e) => {
                        last_err =
                            format!("configure({}) failed: {e}", candidate.info.friendly_name);
                        unsafe {
                            let _ = candidate.activate.ShutdownObject();
                        }
                    }
                }
            }

            Err(MediaError::Other(format!(
                "All Media Foundation video encoders failed to start: {last_err}"
            )))
        }

        pub fn encode_nv12(
            &mut self,
            nv12_data: &[u8],
            pts_ms: u64,
            duration_ms: u32,
            codec: VideoCodec,
        ) -> Result<Vec<EncodedVideoPacket>, MediaError> {
            let safe_duration_ms = duration_ms.max(1);
            let sample = unsafe {
                let sample: IMFSample = MFCreateSample()
                    .map_err(|e| MediaError::Other(format!("MFCreateSample failed: {e}")))?;
                let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(nv12_data.len() as u32)
                    .map_err(|e| MediaError::Other(format!("MFCreateMemoryBuffer failed: {e}")))?;

                let mut ptr_buf: *mut u8 = ptr::null_mut();
                buffer
                    .Lock(&mut ptr_buf, None, None)
                    .map_err(|e| MediaError::Other(format!("Buffer Lock failed: {e}")))?;
                ptr::copy_nonoverlapping(nv12_data.as_ptr(), ptr_buf, nv12_data.len());
                buffer
                    .Unlock()
                    .map_err(|e| MediaError::Other(format!("Buffer Unlock failed: {e}")))?;
                buffer
                    .SetCurrentLength(nv12_data.len() as u32)
                    .map_err(|e| MediaError::Other(format!("SetCurrentLength failed: {e}")))?;

                sample
                    .AddBuffer(&buffer)
                    .map_err(|e| MediaError::Other(format!("AddBuffer failed: {e}")))?;
                sample
                    .SetSampleTime((pts_ms as i64) * 10_000)
                    .map_err(|e| MediaError::Other(format!("SetSampleTime failed: {e}")))?;
                sample
                    .SetSampleDuration((safe_duration_ms as i64) * 10_000)
                    .map_err(|e| MediaError::Other(format!("SetSampleDuration failed: {e}")))?;
                sample
            };

            if self.event_gen.is_some() {
                let mut out_packets = Vec::new();
                self.wait_for_async_need_input(codec, &mut out_packets)?;
                unsafe {
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .map_err(|e| MediaError::Other(format!("Async ProcessInput failed: {e}")))?;
                }
                self.pending_inputs = self.pending_inputs.saturating_sub(1);
                self.submitted_pts_ms.push_back(pts_ms);
                self.poll_async_events(codec, &mut out_packets)?;
                Ok(out_packets)
            } else {
                unsafe {
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .map_err(|e| MediaError::Other(format!("ProcessInput failed: {e}")))?;
                }
                self.submitted_pts_ms.push_back(pts_ms);
                self.collect_outputs_sync(codec)
            }
        }

        pub fn drain(&mut self, codec: VideoCodec) -> Result<Vec<EncodedVideoPacket>, MediaError> {
            let drain_ok = unsafe {
                if let Err(e) = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                {
                    tracing::warn!("MFT_MESSAGE_NOTIFY_END_OF_STREAM failed: {e}");
                }
                match self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::warn!("MFT_MESSAGE_COMMAND_DRAIN failed: {e}");
                        false
                    }
                }
            };

            let packets = if self.event_gen.is_some() {
                if drain_ok {
                    self.drain_async_events(codec)?
                } else {
                    let mut out = Vec::new();
                    let _ = self.poll_async_events(codec, &mut out);
                    out
                }
            } else {
                self.collect_outputs_sync(codec)?
            };

            unsafe {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            }
            self.streaming_ended = true;
            Ok(packets)
        }

        fn wait_for_async_need_input(
            &mut self,
            codec: VideoCodec,
            out_packets: &mut Vec<EncodedVideoPacket>,
        ) -> Result<(), MediaError> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut steps = 0usize;
            while self.pending_inputs == 0 && steps < MAX_ASYNC_WAIT_EVENTS {
                let res = {
                    let event_gen = self.event_gen.as_ref().unwrap();
                    unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) }
                };
                let event = match res {
                    Ok(ev) => ev,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => {
                        return Err(MediaError::Other(format!("Async GetEvent failed: {e}")));
                    }
                };
                steps += 1;
                let event_type = unsafe { event.GetType() }
                    .map_err(|e| MediaError::Other(format!("Event GetType failed: {e}")))?;

                if event_type == METransformNeedInput.0 as u32 {
                    self.pending_inputs += 1;
                } else if event_type == METransformHaveOutput.0 as u32 {
                    self.process_one_output(codec, out_packets)?;
                } else if event_type == METransformDrainComplete.0 as u32 {
                    break;
                } else if event_type == MEError.0 as u32 {
                    let status = unsafe { event.GetStatus() };
                    return Err(MediaError::Other(format!(
                        "Async MFT reported MEError: {status:?}"
                    )));
                }
            }
            if self.pending_inputs == 0 {
                return Err(MediaError::Other(
                    "Timed out waiting for METransformNeedInput from async MFT".to_string(),
                ));
            }
            Ok(())
        }

        fn poll_async_events(
            &mut self,
            codec: VideoCodec,
            out_packets: &mut Vec<EncodedVideoPacket>,
        ) -> Result<(), MediaError> {
            for _ in 0..MAX_ASYNC_POLL_EVENTS {
                let res = {
                    let event_gen = self.event_gen.as_ref().unwrap();
                    unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) }
                };
                let event = match res {
                    Ok(ev) => ev,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => {
                        return Err(MediaError::Other(format!(
                            "Async poll GetEvent failed: {e}"
                        )));
                    }
                };
                let event_type = unsafe { event.GetType() }
                    .map_err(|e| MediaError::Other(format!("Event GetType failed: {e}")))?;

                if event_type == METransformNeedInput.0 as u32 {
                    self.pending_inputs += 1;
                } else if event_type == METransformHaveOutput.0 as u32 {
                    self.process_one_output(codec, out_packets)?;
                } else if event_type == METransformDrainComplete.0 as u32 {
                    break;
                } else if event_type == MEError.0 as u32 {
                    let status = unsafe { event.GetStatus() };
                    return Err(MediaError::Other(format!(
                        "Async MFT reported MEError: {status:?}"
                    )));
                }
            }
            Ok(())
        }

        fn drain_async_events(
            &mut self,
            codec: VideoCodec,
        ) -> Result<Vec<EncodedVideoPacket>, MediaError> {
            let mut out_packets = Vec::new();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            for _ in 0..MAX_ASYNC_WAIT_EVENTS {
                let res = {
                    let event_gen = self.event_gen.as_ref().unwrap();
                    unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) }
                };
                let event = match res {
                    Ok(ev) => ev,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        if std::time::Instant::now() >= deadline {
                            tracing::warn!("Timed out waiting for METransformDrainComplete");
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => {
                        return Err(MediaError::Other(format!(
                            "Async drain GetEvent failed: {e}"
                        )));
                    }
                };
                let event_type = unsafe { event.GetType() }
                    .map_err(|e| MediaError::Other(format!("Event GetType failed: {e}")))?;

                if event_type == METransformHaveOutput.0 as u32 {
                    self.process_one_output(codec, &mut out_packets)?;
                } else if event_type == METransformDrainComplete.0 as u32 {
                    break;
                } else if event_type == MEError.0 as u32 {
                    let status = unsafe { event.GetStatus() };
                    return Err(MediaError::Other(format!(
                        "Async MFT drain reported MEError: {status:?}"
                    )));
                }
            }
            Ok(out_packets)
        }

        fn process_one_output(
            &mut self,
            codec: VideoCodec,
            out_packets: &mut Vec<EncodedVideoPacket>,
        ) -> Result<bool, MediaError> {
            let mut stream_changes = 0usize;

            loop {
                let sample_holder = if self.mft_provides_samples {
                    None
                } else {
                    let s: IMFSample = unsafe {
                        MFCreateSample().map_err(|e| {
                            MediaError::Other(format!("MFCreateSample out failed: {e}"))
                        })?
                    };
                    let b: IMFMediaBuffer = unsafe {
                        MFCreateMemoryBuffer(self.output_buf_size).map_err(|e| {
                            MediaError::Other(format!("MFCreateMemoryBuffer out failed: {e}"))
                        })?
                    };
                    unsafe {
                        s.AddBuffer(&b).map_err(|e| {
                            MediaError::Other(format!("AddBuffer out failed: {e}"))
                        })?;
                    }
                    Some(s)
                };

                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(sample_holder),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;

                let hr = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };
                let produced_sample =
                    unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
                let _ = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

                match hr {
                    Ok(()) => {
                        if let Some(sample) = produced_sample {
                            let fallback_pts_ms = self.submitted_pts_ms.pop_front().unwrap_or(0);
                            let (mut packet, has_dts_ext, has_sample_time) = read_video_sample(
                                &sample,
                                codec,
                                fallback_pts_ms,
                                self.default_frame_duration_ms,
                            )?;
                            self.normalize_packet_timestamps(
                                &mut packet,
                                has_dts_ext,
                                has_sample_time,
                            );
                            out_packets.push(packet);
                        }
                        return Ok(true);
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        stream_changes += 1;
                        match unsafe { self.transform.GetOutputAvailableType(0, 0) } {
                            Ok(new_type) => {
                                if let Err(err) =
                                    unsafe { self.transform.SetOutputType(0, &new_type, 0) }
                                {
                                    tracing::warn!(
                                        error = %err,
                                        "SetOutputType failed during STREAM_CHANGE renegotiation"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "GetOutputAvailableType failed during STREAM_CHANGE renegotiation"
                                );
                            }
                        }
                        match unsafe { self.transform.GetOutputStreamInfo(0) } {
                            Ok(info) => {
                                self.mft_provides_samples =
                                    output_stream_provides_samples(info.dwFlags);
                                self.output_buf_size =
                                    info.cbSize.max(self.output_buf_size).max(MIN_OUTPUT_BUFFER_BYTES);
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "GetOutputStreamInfo failed during STREAM_CHANGE renegotiation"
                                );
                            }
                        }
                        if stream_changes >= MAX_STREAM_CHANGE_RETRIES {
                            return Ok(true);
                        }
                        continue;
                    }
                    Err(e) if e.code() == MF_E_BUFFERTOOSMALL => {
                        if self.output_buf_size >= MAX_OUTPUT_BUFFER_BYTES {
                            return Err(MediaError::Other(format!(
                                "ProcessOutput buffer too small even at {} bytes: {e}",
                                self.output_buf_size
                            )));
                        }
                        self.output_buf_size =
                            (self.output_buf_size * 2).min(MAX_OUTPUT_BUFFER_BYTES);
                        tracing::debug!(
                            new_size = self.output_buf_size,
                            "Growing MF output buffer after MF_E_BUFFERTOOSMALL"
                        );
                        continue;
                    }
                    Err(e) => return Err(MediaError::Other(format!("ProcessOutput failed: {e}"))),
                }
            }
        }

        fn collect_outputs_sync(
            &mut self,
            codec: VideoCodec,
        ) -> Result<Vec<EncodedVideoPacket>, MediaError> {
            let mut out_packets = Vec::new();
            while self.process_one_output(codec, &mut out_packets)? {}
            Ok(out_packets)
        }

        fn normalize_packet_timestamps(
            &mut self,
            packet: &mut EncodedVideoPacket,
            has_dts_ext: bool,
            _has_sample_time: bool,
        ) {
            if packet.duration_ms == 0 {
                packet.duration_ms = self.default_frame_duration_ms;
            }
            if let Some(prev_dts) = self.last_output_dts_ms {
                if packet.dts_ms <= prev_dts {
                    packet.dts_ms = prev_dts.saturating_add(self.default_frame_duration_ms as u64);
                }
            }
            if !has_dts_ext && packet.pts_ms < packet.dts_ms {
                packet.pts_ms = packet.dts_ms;
            }
            self.last_output_dts_ms = Some(packet.dts_ms);
        }
    }

    impl Drop for MfVideoSession {
        fn drop(&mut self) {
            if !self.streaming_ended {
                unsafe {
                    let _ = self
                        .transform
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                }
            }
        }
    }

    fn read_video_sample(
        sample: &IMFSample,
        codec: VideoCodec,
        fallback_pts_ms: u64,
        default_duration_ms: u32,
    ) -> Result<(EncodedVideoPacket, bool, bool), MediaError> {
        unsafe {
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| MediaError::Other(format!("ConvertToContiguousBuffer failed: {e}")))?;
            let mut ptr_buf: *mut u8 = ptr::null_mut();
            let mut cur_len = 0u32;
            buffer
                .Lock(&mut ptr_buf, None, Some(&mut cur_len))
                .map_err(|e| MediaError::Other(format!("Output buffer Lock failed: {e}")))?;
            let data = std::slice::from_raw_parts(ptr_buf, cur_len as usize).to_vec();
            let _ = buffer.Unlock();

            let (pts_100ns, has_sample_time) = match sample.GetSampleTime() {
                Ok(t) => (t, true),
                Err(_) => ((fallback_pts_ms as i64) * 10_000, false),
            };
            let pts_ms = (pts_100ns.max(0) / 10_000) as u64;

            let (dts_ms, has_dts_ext) = match sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) {
                Ok(dts_100ns) => ((dts_100ns as i64).max(0) as u64 / 10_000, true),
                Err(_) => (pts_ms, false),
            };

            let dur_100ns = sample
                .GetSampleDuration()
                .unwrap_or((default_duration_ms as i64) * 10_000);
            let is_keyframe = if codec == VideoCodec::H264 {
                is_h264_keyframe(&data)
            } else {
                sample
                    .GetUINT32(&MFSampleExtension_CleanPoint)
                    .map(|v| v != 0)
                    .unwrap_or(false)
            };

            let raw_duration_ms = (dur_100ns.max(0) / 10_000) as u32;
            let duration_ms = if raw_duration_ms == 0 {
                default_duration_ms
            } else {
                raw_duration_ms
            };

            Ok((
                EncodedVideoPacket {
                    pts_ms,
                    dts_ms,
                    duration_ms,
                    is_keyframe,
                    codec,
                    data,
                },
                has_dts_ext,
                has_sample_time,
            ))
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use crate::encode::extract_sps_pps;

    fn make_moving_nv12(width: u32, height: u32, frame_idx: u64) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let mut buf = vec![24_u8; w * h + (w * h) / 2];

        // Background horizontal gradient that shifts subtly each frame.
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                buf[row + x] = (((x + y + (frame_idx as usize * 3)) % 64) + 20) as u8;
            }
        }

        // High-contrast moving rectangle crossing the frame.
        let box_w = 120usize.min(w);
        let box_h = 90usize.min(h);
        let max_x = w.saturating_sub(box_w).max(1);
        let bx = (frame_idx as usize * 18) % max_x;
        let by = (h / 3 + (frame_idx as usize * 5) % (h / 3).max(1)).min(h.saturating_sub(box_h));
        let luma = 210_u8;
        for y in by..by + box_h {
            let row = y * w;
            for x in bx..bx + box_w {
                buf[row + x] = luma;
            }
        }

        // UV plane with moving chroma block.
        let uv_base = w * h;
        let u_val = (80 + ((frame_idx * 11) % 140)) as u8;
        let v_val = (200 - ((frame_idx * 7) % 120)) as u8;
        for y in (by / 2)..((by + box_h) / 2) {
            let row = uv_base + y * w;
            for x in ((bx / 2) * 2)..(((bx + box_w) / 2) * 2) {
                if x + 1 < w {
                    buf[row + x] = u_val;
                    buf[row + x + 1] = v_val;
                }
            }
        }
        buf
    }

    #[test]
    fn mf_video_encoder_encodes_moving_frames_without_static_freeze() {
        let config = VideoEncoderConfig {
            width: 640,
            height: 360,
            fps: 30,
            bitrate_bps: 2_000_000,
            keyframe_interval_frames: 15,
            codec: VideoCodec::H264,
            prefer_hardware: true,
        };

        let mut enc = MfVideoEncoder::new(config);
        enc.start().expect("MfVideoEncoder should start cleanly");
        let selected = enc.selected_encoder().expect("selected encoder info");
        let (d3d_bound, mft_provides, out_buf_sz) = enc
            .session
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .debug_session_state();
        println!(
            "Selected MF video encoder: backend={:?} is_hardware={} name=\"{}\" d3d_bound={} mft_provides_samples={} output_buf_size={}",
            selected.backend, selected.is_hardware, selected.friendly_name, d3d_bound, mft_provides, out_buf_sz
        );

        let mut packets = Vec::new();
        for i in 0..30_u64 {
            let nv12 = make_moving_nv12(640, 360, i);
            let pts_ms = (i * 1_000) / 30;
            let mut batch = enc
                .encode_nv12(&nv12, pts_ms, 33)
                .expect("encode_nv12 should succeed");
            packets.append(&mut batch);
        }
        let mut flushed = enc.flush().expect("flush should succeed");
        packets.append(&mut flushed);
        enc.stop().expect("stop should succeed");

        println!("Encoded {} packets from 30 moving NV12 frames", packets.len());
        assert!(
            packets.len() >= 20,
            "expected >= 20 packets, got {}",
            packets.len()
        );

        let keyframes = packets.iter().filter(|p| p.is_keyframe).count();
        assert!(keyframes >= 1, "expected at least 1 IDR keyframe");

        let mut found_sps = false;
        let mut found_pps = false;
        for pkt in &packets {
            assert!(pkt.duration_ms > 0, "packet duration_ms must be > 0");
            let (sps, pps) = extract_sps_pps(&pkt.data);
            if sps.is_some() {
                found_sps = true;
            }
            if pps.is_some() {
                found_pps = true;
            }
        }
        assert!(found_sps && found_pps, "expected extractable SPS and PPS");

        for pair in packets.windows(2) {
            let dts_delta = pair[1].dts_ms.saturating_sub(pair[0].dts_ms);
            assert!(
                pair[1].dts_ms > pair[0].dts_ms,
                "dts_ms not strictly monotonic: {} -> {}",
                pair[0].dts_ms,
                pair[1].dts_ms
            );
            assert!(
                dts_delta > 1,
                "unexpected 1ms DTS delta: {} -> {}",
                pair[0].dts_ms,
                pair[1].dts_ms
            );
            if pair[1].pts_ms >= pair[0].pts_ms {
                let pts_delta = pair[1].pts_ms - pair[0].pts_ms;
                assert_ne!(
                    pts_delta, 1,
                    "unexpected 1ms PTS delta: {} -> {}",
                    pair[0].pts_ms, pair[1].pts_ms
                );
            }
        }

        assert!(keyframes >= 2, "expected multiple IDR keyframes respecting GOP=15 over 30 frames, got {keyframes}");

        let max_p_frame = packets
            .iter()
            .filter(|p| !p.is_keyframe)
            .map(|p| p.data.len())
            .max()
            .unwrap_or(0);
        let min_dts_delta = packets
            .windows(2)
            .map(|p| p[1].dts_ms.saturating_sub(p[0].dts_ms))
            .min()
            .unwrap_or(0);
        let max_dts_delta = packets
            .windows(2)
            .map(|p| p[1].dts_ms.saturating_sub(p[0].dts_ms))
            .max()
            .unwrap_or(0);
        println!(
            "Keyframes={keyframes}, max P-frame size={max_p_frame} bytes, dts_delta=[{min_dts_delta}, {max_dts_delta}]ms"
        );
        assert!(
            max_p_frame > 100,
            "expected non-trivial P-frame encoding real motion, got max {max_p_frame} bytes"
        );
    }

    #[test]
    fn mf_video_encoder_encodes_1080p60() {
        let config = VideoEncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 8_000_000,
            keyframe_interval_frames: 30,
            codec: VideoCodec::H264,
            prefer_hardware: true,
        };

        let mut enc = MfVideoEncoder::new(config);
        enc.start().expect("1080p60 MfVideoEncoder should start cleanly");
        let selected = enc.selected_encoder().expect("selected encoder info");
        let (d3d_bound, mft_provides, out_buf_sz) = enc
            .session
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .debug_session_state();
        println!(
            "1080p60 MF video encoder: backend={:?} is_hardware={} name=\"{}\" d3d_bound={} mft_provides_samples={} output_buf_size={}",
            selected.backend, selected.is_hardware, selected.friendly_name, d3d_bound, mft_provides, out_buf_sz
        );

        let mut packets = Vec::new();
        for i in 0..90_u64 {
            let nv12 = make_moving_nv12(1920, 1080, i);
            let pts_ms = (i * 1_000) / 60;
            let mut batch = enc
                .encode_nv12(&nv12, pts_ms, 16)
                .expect("1080p60 encode_nv12 should succeed");
            packets.append(&mut batch);
        }
        let mut flushed = enc.flush().expect("1080p60 flush should succeed");
        packets.append(&mut flushed);
        enc.stop().expect("1080p60 stop should succeed");

        let keyframes = packets.iter().filter(|p| p.is_keyframe).count();
        let max_p_frame = packets
            .iter()
            .filter(|p| !p.is_keyframe)
            .map(|p| p.data.len())
            .max()
            .unwrap_or(0);
        let min_dts_delta = packets
            .windows(2)
            .map(|p| p[1].dts_ms.saturating_sub(p[0].dts_ms))
            .min()
            .unwrap_or(0);
        let max_dts_delta = packets
            .windows(2)
            .map(|p| p[1].dts_ms.saturating_sub(p[0].dts_ms))
            .max()
            .unwrap_or(0);
        println!(
            "1080p60 encoded {} packets, keyframes={keyframes}, max P-frame={max_p_frame} bytes, dts_delta=[{min_dts_delta}, {max_dts_delta}]ms",
            packets.len()
        );
        assert!(packets.len() >= 80, "expected >= 80 packets, got {}", packets.len());
        assert!(keyframes >= 2, "expected >= 2 IDR keyframes, got {keyframes}");
        assert!(max_p_frame > 100, "expected real P-frame motion bytes, got {max_p_frame}");

        for pair in packets.windows(2) {
            let dts_delta = pair[1].dts_ms.saturating_sub(pair[0].dts_ms);
            assert!(
                pair[1].dts_ms > pair[0].dts_ms,
                "1080p60 dts_ms not monotonic: {} -> {}",
                pair[0].dts_ms,
                pair[1].dts_ms
            );
            assert!(
                dts_delta > 1,
                "1080p60 unexpected 1ms DTS delta: {} -> {}",
                pair[0].dts_ms,
                pair[1].dts_ms
            );
            if pair[1].pts_ms >= pair[0].pts_ms {
                let pts_delta = pair[1].pts_ms - pair[0].pts_ms;
                assert_ne!(
                    pts_delta, 1,
                    "1080p60 unexpected 1ms PTS delta: {} -> {}",
                    pair[0].pts_ms, pair[1].pts_ms
                );
            }
        }
    }
}
