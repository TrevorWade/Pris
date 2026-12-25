pub mod mixer;
pub mod synthetic;
pub mod wasapi_device;
pub mod wasapi_process;

pub use mixer::{MultiTrackAudioProcessor, TrackConfig};
pub use synthetic::SyntheticAudioSource;
pub use wasapi_device::{WasapiDeviceKind, WasapiDeviceSource};
pub use wasapi_process::WasapiProcessLoopbackSource;

use crate::MediaError;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use windows::core::{Interface, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    eAll, eCapture, eConsole, eRender, AudioSessionStateActive, IAudioSessionControl2,
    IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VT_LPWSTR;

/// Semantic role of an audio track inside Pris's multi-track recorder.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum AudioTrackKind {
    GameProcess,
    SystemLoopback,
    Microphone,
}

/// Uncompressed interleaved PCM format description.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
        }
    }
}

impl AudioFormat {
    pub const fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
        }
    }

    /// Number of interleaved `i16` samples representing `duration_ms`.
    pub fn sample_count_for_ms(&self, duration_ms: u64) -> usize {
        let frames = (self.sample_rate as u64 * duration_ms) / 1000;
        (frames * self.channels as u64) as usize
    }

    /// Number of audio frames (samples per channel) in `samples_i16.len()`.
    pub fn frame_count_for_samples(&self, sample_len: usize) -> usize {
        if self.channels == 0 {
            0
        } else {
            sample_len / self.channels as usize
        }
    }

    /// Duration in whole milliseconds for `sample_len` interleaved samples.
    pub fn duration_ms_for_samples(&self, sample_len: usize) -> u64 {
        if self.sample_rate == 0 || self.channels == 0 {
            return 0;
        }
        let frames = self.frame_count_for_samples(sample_len) as u64;
        (frames * 1000) / self.sample_rate as u64
    }
}

/// Timestamped interleaved `i16` PCM audio chunk for one logical track.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioFrame {
    pub track_id: u8,
    pub kind: AudioTrackKind,
    pub format: AudioFormat,
    pub samples_i16: Vec<i16>,
    pub pts_ms: u64,
}

impl AudioFrame {
    pub fn frame_count(&self) -> usize {
        self.format.frame_count_for_samples(self.samples_i16.len())
    }

    pub fn duration_ms(&self) -> u64 {
        self.format.duration_ms_for_samples(self.samples_i16.len())
    }

    /// Converts interleaved `i16` samples into normalized `f32` samples in `[-1.0, 1.0]`.
    pub fn to_f32(&self) -> Vec<f32> {
        self.samples_i16
            .iter()
            .map(|&s| s as f32 / 32768.0)
            .collect()
    }

    /// Constructs an `AudioFrame` from normalized `f32` samples in `[-1.0, 1.0]`.
    pub fn from_f32(
        track_id: u8,
        kind: AudioTrackKind,
        format: AudioFormat,
        samples_f32: &[f32],
        pts_ms: u64,
    ) -> Self {
        let samples_i16 = samples_f32.iter().map(|&s| f32_to_i16(s)).collect();
        Self {
            track_id,
            kind,
            format,
            samples_i16,
            pts_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_input: bool,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioSessionInfo {
    pub pid: u32,
    pub process_name: String,
    pub display_name: String,
    pub active: bool,
}

/// Enumerates active WASAPI capture (microphone) and render (speaker/headset) endpoints.
pub fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, MediaError> {
    let _com = ComGuard::new_mta()?;

    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| MediaError::Other(format!("CoCreateInstance(MMDeviceEnumerator): {e}")))?
    };

    let default_render_id = get_default_endpoint_id(&enumerator, eRender);
    let default_capture_id = get_default_endpoint_id(&enumerator, eCapture);

    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE)
            .map_err(|e| MediaError::Other(format!("EnumAudioEndpoints failed: {e}")))?
    };

    let count = unsafe {
        collection
            .GetCount()
            .map_err(|e| MediaError::Other(format!("IMMDeviceCollection::GetCount failed: {e}")))?
    };

    let mut devices = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let device = match unsafe { collection.Item(idx) } {
            Ok(d) => d,
            Err(_) => continue,
        };
        let id = match get_device_id(&device) {
            Ok(id) => id,
            Err(_) => continue,
        };
        let name = get_device_friendly_name(&device).unwrap_or_else(|_| id.clone());
        let is_capture = is_capture_endpoint(&enumerator, &id);
        let is_default = if is_capture {
            default_capture_id.as_deref() == Some(id.as_str())
        } else {
            default_render_id.as_deref() == Some(id.as_str())
        };

        devices.push(AudioDeviceInfo {
            id,
            name,
            is_input: is_capture,
            is_default,
        });
    }

    Ok(devices)
}

/// Enumerates audio sessions across active render endpoints via `IAudioSessionManager2`.
pub fn list_active_audio_sessions() -> Result<Vec<AudioSessionInfo>, MediaError> {
    let _com = ComGuard::new_mta()?;

    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| MediaError::Other(format!("CoCreateInstance(MMDeviceEnumerator): {e}")))?
    };

    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| MediaError::Other(format!("EnumAudioEndpoints(eRender) failed: {e}")))?
    };

    let device_count = unsafe {
        collection
            .GetCount()
            .map_err(|e| MediaError::Other(format!("IMMDeviceCollection::GetCount failed: {e}")))?
    };

    let mut seen_pids = HashSet::new();
    let mut sessions = Vec::new();

    for d_idx in 0..device_count {
        let device = match unsafe { collection.Item(d_idx) } {
            Ok(d) => d,
            Err(_) => continue,
        };

        let manager: IAudioSessionManager2 = match unsafe { device.Activate(CLSCTX_ALL, None) } {
            Ok(m) => m,
            Err(_) => continue,
        };

        let session_enum = match unsafe { manager.GetSessionEnumerator() } {
            Ok(e) => e,
            Err(_) => continue,
        };

        let count = match unsafe { session_enum.GetCount() } {
            Ok(c) => c,
            Err(_) => continue,
        };

        for s_idx in 0..count {
            let ctrl = match unsafe { session_enum.GetSession(s_idx) } {
                Ok(c) => c,
                Err(_) => continue,
            };

            let state = match unsafe { ctrl.GetState() } {
                Ok(s) => s,
                Err(_) => continue,
            };
            let active = state == AudioSessionStateActive;

            let ctrl2: IAudioSessionControl2 = match ctrl.cast() {
                Ok(c) => c,
                Err(_) => continue,
            };

            let pid = match unsafe { ctrl2.GetProcessId() } {
                Ok(pid) if pid != 0 => pid,
                _ => continue,
            };

            if !seen_pids.insert(pid) {
                continue;
            }

            let raw_display = unsafe { ctrl.GetDisplayName() }
                .map(pwstr_to_string_and_free)
                .unwrap_or_default();
            let process_name = query_process_name(pid).unwrap_or_else(|| format!("pid-{pid}"));
            let display_name = if raw_display.trim().is_empty() {
                process_name.clone()
            } else {
                raw_display
            };

            sessions.push(AudioSessionInfo {
                pid,
                process_name,
                display_name,
                active,
            });
        }
    }

    sessions.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| a.process_name.to_lowercase().cmp(&b.process_name.to_lowercase()))
    });

    Ok(sessions)
}

#[inline]
pub(crate) fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped >= 0.0 {
        (clamped * 32767.0).round() as i16
    } else {
        (clamped * 32768.0).round() as i16
    }
}

/// RAII guard for COM multithreaded apartment initialization.
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn new_mta() -> Result<Self, MediaError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // COM is already initialized on this thread in another apartment; reuse it safely.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(MediaError::Other(format!(
                "CoInitializeEx(COINIT_MULTITHREADED) failed: HRESULT 0x{:08X}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleEncoding {
    Pcm16,
    Pcm24,
    Pcm32,
    Float32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourcePcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub encoding: SampleEncoding,
}

impl SourcePcmFormat {
    pub(crate) fn bytes_per_sample(&self) -> usize {
        match self.encoding {
            SampleEncoding::Pcm16 => 2,
            SampleEncoding::Pcm24 => 3,
            SampleEncoding::Pcm32 | SampleEncoding::Float32 => 4,
        }
    }

    pub(crate) fn block_align(&self) -> usize {
        self.bytes_per_sample() * self.channels as usize
    }
}

pub(crate) fn read_wave_format(fmt_ptr: *const WAVEFORMATEX) -> Result<SourcePcmFormat, MediaError> {
    if fmt_ptr.is_null() {
        return Err(MediaError::Other("WASAPI returned null WAVEFORMATEX".into()));
    }
    let wf = unsafe { &*fmt_ptr };
    let sample_rate = wf.nSamplesPerSec;
    let channels = wf.nChannels;
    let bits = wf.wBitsPerSample;
    let tag = wf.wFormatTag as u32;

    if sample_rate == 0 || channels == 0 {
        return Err(MediaError::Other(format!(
            "Invalid WASAPI format: {sample_rate} Hz, {channels} ch"
        )));
    }

    let encoding = if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        SampleEncoding::Float32
    } else if tag == WAVE_FORMAT_PCM {
        match bits {
            16 => SampleEncoding::Pcm16,
            24 => SampleEncoding::Pcm24,
            32 => SampleEncoding::Pcm32,
            other => {
                return Err(MediaError::Other(format!(
                    "Unsupported WASAPI PCM bit depth: {other}"
                )));
            }
        }
    } else if tag == WAVE_FORMAT_EXTENSIBLE {
        let ext = unsafe { &*(fmt_ptr as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleEncoding::Float32
        } else if sub == windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM {
            match bits {
                16 => SampleEncoding::Pcm16,
                24 => SampleEncoding::Pcm24,
                32 => SampleEncoding::Pcm32,
                other => {
                    return Err(MediaError::Other(format!(
                        "Unsupported extensible PCM bit depth: {other}"
                    )));
                }
            }
        } else {
            return Err(MediaError::Other(format!(
                "Unsupported WASAPI extensible SubFormat {sub:?} ({bits} bits)"
            )));
        }
    } else {
        return Err(MediaError::Other(format!(
            "Unsupported WASAPI format tag {tag} ({bits} bits)"
        )));
    };

    Ok(SourcePcmFormat {
        sample_rate,
        channels,
        encoding,
    })
}

/// Decodes a raw WASAPI buffer into interleaved `i16` PCM matching `target_format`.
pub(crate) fn decode_pcm_to_i16(
    raw: &[u8],
    num_frames: u32,
    src_format: &SourcePcmFormat,
    target_format: AudioFormat,
    is_silent: bool,
) -> Vec<i16> {
    let frames_in = num_frames as usize;
    if frames_in == 0 || target_format.channels == 0 || target_format.sample_rate == 0 {
        return Vec::new();
    }

    let out_frames = if src_format.sample_rate == target_format.sample_rate {
        frames_in
    } else {
        ((frames_in as u64 * target_format.sample_rate as u64) / src_format.sample_rate as u64)
            .max(1) as usize
    };

    if is_silent {
        return vec![0i16; out_frames * target_format.channels as usize];
    }

    let block_align = src_format.block_align();
    let available_frames = raw.len() / block_align.max(1);
    let usable_frames = frames_in.min(available_frames);
    if usable_frames == 0 {
        return vec![0i16; out_frames * target_format.channels as usize];
    }

    let src_ch = src_format.channels as usize;
    let dst_ch = target_format.channels as usize;

    // Decode input frames into normalized f32 adapted to target channel count.
    let mut adapted = vec![0.0f32; usable_frames * dst_ch];
    let bps = src_format.bytes_per_sample();

    for f in 0..usable_frames {
        let frame_base = f * block_align;
        let out_base = f * dst_ch;

        if src_ch == dst_ch {
            for c in 0..dst_ch {
                adapted[out_base + c] =
                    read_sample_f32(&raw[frame_base + c * bps..], src_format.encoding);
            }
        } else if src_ch == 1 && dst_ch == 2 {
            let s = read_sample_f32(&raw[frame_base..], src_format.encoding);
            adapted[out_base] = s;
            adapted[out_base + 1] = s;
        } else if dst_ch == 1 {
            let mut sum = 0.0f32;
            for c in 0..src_ch {
                sum += read_sample_f32(&raw[frame_base + c * bps..], src_format.encoding);
            }
            adapted[out_base] = sum / src_ch as f32;
        } else if dst_ch == 2 && src_ch > 2 {
            // Standard front-left / front-right + center/surround fold-down.
            let fl = read_sample_f32(&raw[frame_base..], src_format.encoding);
            let fr = read_sample_f32(&raw[frame_base + bps..], src_format.encoding);
            let mut l = fl;
            let mut r = fr;
            if src_ch >= 3 {
                let c = read_sample_f32(&raw[frame_base + 2 * bps..], src_format.encoding);
                l += c * 0.707;
                r += c * 0.707;
            }
            if src_ch >= 6 {
                let sl = read_sample_f32(&raw[frame_base + 4 * bps..], src_format.encoding);
                let sr = read_sample_f32(&raw[frame_base + 5 * bps..], src_format.encoding);
                l += sl * 0.5;
                r += sr * 0.5;
            }
            adapted[out_base] = l;
            adapted[out_base + 1] = r;
        } else {
            for c in 0..dst_ch {
                let sc = c.min(src_ch - 1);
                adapted[out_base + c] =
                    read_sample_f32(&raw[frame_base + sc * bps..], src_format.encoding);
            }
        }
    }

    if src_format.sample_rate == target_format.sample_rate && usable_frames == out_frames {
        return adapted.into_iter().map(f32_to_i16).collect();
    }

    // Linear resampling to target_format.sample_rate.
    let mut output = Vec::with_capacity(out_frames * dst_ch);
    let ratio = src_format.sample_rate as f64 / target_format.sample_rate as f64;
    let max_idx = (usable_frames - 1) as f64;

    for out_f in 0..out_frames {
        let src_pos = (out_f as f64 * ratio).min(max_idx);
        let i0 = src_pos.floor() as usize;
        let i1 = (i0 + 1).min(usable_frames - 1);
        let frac = (src_pos - i0 as f64) as f32;

        for c in 0..dst_ch {
            let s0 = adapted[i0 * dst_ch + c];
            let s1 = adapted[i1 * dst_ch + c];
            output.push(f32_to_i16(s0 + (s1 - s0) * frac));
        }
    }

    output
}

#[inline]
fn read_sample_f32(bytes: &[u8], encoding: SampleEncoding) -> f32 {
    match encoding {
        SampleEncoding::Pcm16 => {
            let v = i16::from_le_bytes([bytes[0], bytes[1]]);
            v as f32 / 32768.0
        }
        SampleEncoding::Pcm24 => {
            let raw = (bytes[0] as i32) | ((bytes[1] as i32) << 8) | ((bytes[2] as i32) << 16);
            let signed = if (raw & 0x0080_0000) != 0 {
                raw | !0x00FF_FFFF
            } else {
                raw
            };
            signed as f32 / 8_388_608.0
        }
        SampleEncoding::Pcm32 => {
            let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            v as f32 / 2_147_483_648.0
        }
        SampleEncoding::Float32 => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
    }
}

pub(crate) fn pwstr_to_string_and_free(pwstr: PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    let result = unsafe { pwstr.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void)) };
    result
}

pub(crate) fn get_device_id(device: &IMMDevice) -> Result<String, MediaError> {
    let raw = unsafe {
        device
            .GetId()
            .map_err(|e| MediaError::Other(format!("IMMDevice::GetId failed: {e}")))?
    };
    Ok(pwstr_to_string_and_free(raw))
}

pub(crate) fn get_device_friendly_name(device: &IMMDevice) -> Result<String, MediaError> {
    let store = unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .map_err(|e| MediaError::Other(format!("OpenPropertyStore failed: {e}")))?
    };
    let mut prop = unsafe {
        store
            .GetValue(&PKEY_Device_FriendlyName)
            .map_err(|e| MediaError::Other(format!("GetValue(FriendlyName) failed: {e}")))?
    };

    let name = unsafe {
        let inner = &*prop.Anonymous.Anonymous;
        if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
            inner.Anonymous.pwszVal.to_string().unwrap_or_default()
        } else {
            String::new()
        }
    };

    unsafe {
        let _ = PropVariantClear(&mut prop);
    }

    if name.is_empty() {
        Err(MediaError::Other("Device friendly name was empty".into()))
    } else {
        Ok(name)
    }
}

fn get_default_endpoint_id(
    enumerator: &IMMDeviceEnumerator,
    flow: windows::Win32::Media::Audio::EDataFlow,
) -> Option<String> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole).ok()? };
    get_device_id(&device).ok()
}

fn is_capture_endpoint(enumerator: &IMMDeviceEnumerator, target_id: &str) -> bool {
    let Ok(capture_collection) =
        (unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) })
    else {
        return false;
    };
    let Ok(count) = (unsafe { capture_collection.GetCount() }) else {
        return false;
    };
    for idx in 0..count {
        if let Ok(dev) = unsafe { capture_collection.Item(idx) } {
            if let Ok(id) = get_device_id(&dev) {
                if id == target_id {
                    return true;
                }
            }
        }
    }
    false
}

fn query_process_name(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !ok || len == 0 {
        return None;
    }
    let full = OsString::from_wide(&buf[..len as usize])
        .to_string_lossy()
        .into_owned();
    full.rsplit(['\\', '/']).next().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_format_default_and_counts() {
        let fmt = AudioFormat::default();
        assert_eq!(fmt.sample_rate, 48_000);
        assert_eq!(fmt.channels, 2);
        assert_eq!(fmt.sample_count_for_ms(20), 1_920);
        assert_eq!(fmt.duration_ms_for_samples(1_920), 20);
    }

    #[test]
    fn audio_frame_f32_roundtrip() {
        let fmt = AudioFormat::default();
        let src = vec![0.0, 0.5, -0.5, 1.0, -1.0, 0.25];
        let frame = AudioFrame::from_f32(1, AudioTrackKind::Microphone, fmt, &src, 100);
        assert_eq!(frame.frame_count(), 3);
        let back = frame.to_f32();
        for (a, b) in src.iter().zip(back.iter()) {
            assert!((a - b).abs() < 0.001, "expected ~{a}, got {b}");
        }
    }

    #[test]
    fn decode_silent_produces_zeros() {
        let src = SourcePcmFormat {
            sample_rate: 48_000,
            channels: 2,
            encoding: SampleEncoding::Float32,
        };
        let out = decode_pcm_to_i16(&[], 480, &src, AudioFormat::default(), true);
        assert_eq!(out.len(), 960);
        assert!(out.iter().all(|&s| s == 0));
    }

    #[test]
    fn decode_float32_mono_to_stereo_and_resample() {
        let src = SourcePcmFormat {
            sample_rate: 44_100,
            channels: 1,
            encoding: SampleEncoding::Float32,
        };
        let mut raw = Vec::new();
        for _ in 0..441 {
            raw.extend_from_slice(&0.5f32.to_le_bytes());
        }
        let out = decode_pcm_to_i16(&raw, 441, &src, AudioFormat::default(), false);
        assert_eq!(out.len(), 480 * 2);
        for chunk in out.as_chunks::<2>().0 {
            assert_eq!(chunk[0], chunk[1]);
            assert!((chunk[0] - 16_384).abs() <= 2);
        }
    }

    #[test]
    fn list_devices_and_sessions_do_not_panic() {
        // In headless environments these may return an empty list or clean error.
        let _ = list_audio_devices();
        let _ = list_active_audio_sessions();
    }
}
