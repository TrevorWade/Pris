use super::{
    decode_pcm_to_i16, read_wave_format, AudioFormat, AudioFrame, AudioTrackKind, ComGuard,
};
use crate::{AudioSource, MediaError, NodeStats, PipelineNode};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const MAX_QUEUED_FRAMES: usize = 2048;
const BUFFER_DURATION_HNS: i64 = 1_000_000; // 100 ms in 100-ns units
const WAIT_TIMEOUT_MS: u32 = 20;
const MAX_SILENCE_CHUNKS_PER_TICK: usize = 25; // cap catch-up burst at 500 ms per tick

/// Direction for [`WasapiDeviceSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasapiDeviceKind {
    Microphone,
    SystemLoopback,
}

impl WasapiDeviceKind {
    pub fn track_kind(self) -> AudioTrackKind {
        match self {
            Self::Microphone => AudioTrackKind::Microphone,
            Self::SystemLoopback => AudioTrackKind::SystemLoopback,
        }
    }
}

/// Live WASAPI audio capture node supporting microphone input and default/selected output loopback.
pub struct WasapiDeviceSource {
    id: String,
    name: String,
    track_id: u8,
    device_kind: WasapiDeviceKind,
    device_id: Option<String>,
    format: AudioFormat,
    clock_start: Option<Instant>,
    running: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<AudioFrame>>>,
    stats: Arc<Mutex<NodeStats>>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiDeviceSource {
    pub fn new_microphone(track_id: u8, device_id: Option<String>, format: AudioFormat) -> Self {
        Self {
            id: format!("wasapi-mic-{track_id}"),
            name: "WASAPI Microphone Capture".to_string(),
            track_id,
            device_kind: WasapiDeviceKind::Microphone,
            device_id,
            format,
            clock_start: None,
            running: Arc::new(AtomicBool::new(false)),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            stats: Arc::new(Mutex::new(NodeStats::default())),
            worker: None,
        }
    }

    pub fn new_system_loopback(
        track_id: u8,
        device_id: Option<String>,
        format: AudioFormat,
    ) -> Self {
        Self {
            id: format!("wasapi-loopback-{track_id}"),
            name: "WASAPI System Loopback Capture".to_string(),
            track_id,
            device_kind: WasapiDeviceKind::SystemLoopback,
            device_id,
            format,
            clock_start: None,
            running: Arc::new(AtomicBool::new(false)),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            stats: Arc::new(Mutex::new(NodeStats::default())),
            worker: None,
        }
    }

    /// Configures a shared session start `Instant` so audio PTS aligns with video capture.
    pub fn with_clock(mut self, start_instant: Instant) -> Self {
        self.clock_start = Some(start_instant);
        self
    }

    pub fn track_id(&self) -> u8 {
        self.track_id
    }

    pub fn device_kind(&self) -> WasapiDeviceKind {
        self.device_kind
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn try_recv_frame(&self) -> Option<AudioFrame> {
        let mut queue = self.queue.lock().ok()?;
        let frame = queue.pop_front();
        if let Ok(mut stats) = self.stats.lock() {
            stats.queue_depth = queue.len();
        }
        frame
    }

    pub fn drain_frames(&self) -> Vec<AudioFrame> {
        let Ok(mut queue) = self.queue.lock() else {
            return Vec::new();
        };
        let frames: Vec<AudioFrame> = queue.drain(..).collect();
        if let Ok(mut stats) = self.stats.lock() {
            stats.queue_depth = 0;
        }
        frames
    }
}

impl PipelineNode for WasapiDeviceSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<(), MediaError> {
        if self.running.load(Ordering::SeqCst) {
            return Ok(());
        }

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), MediaError>>(1);
        let running = Arc::clone(&self.running);
        running.store(true, Ordering::SeqCst);

        let queue = Arc::clone(&self.queue);
        let stats = Arc::clone(&self.stats);
        let track_id = self.track_id;
        let device_kind = self.device_kind;
        let device_id = self.device_id.clone();
        let target_format = self.format;
        let clock_start = self.clock_start;

        let handle = thread::Builder::new()
            .name(format!("pris-wasapi-dev-{track_id}"))
            .spawn(move || {
                if let Err(err) = run_device_capture_loop(
                    track_id,
                    device_kind,
                    device_id.as_deref(),
                    target_format,
                    clock_start,
                    &running,
                    &queue,
                    &stats,
                    init_tx.clone(),
                ) {
                    let _ = init_tx.send(Err(err));
                }
                running.store(false, Ordering::SeqCst);
            })
            .map_err(|e| MediaError::Other(format!("Failed to spawn WASAPI thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => {
                self.worker = Some(handle);
                Ok(())
            }
            Ok(Err(err)) => {
                self.running.store(false, Ordering::SeqCst);
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                self.running.store(false, Ordering::SeqCst);
                let _ = handle.join();
                Err(MediaError::Other(
                    "WASAPI capture thread exited before completing initialization".into(),
                ))
            }
        }
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        Ok(())
    }

    fn stats(&self) -> NodeStats {
        self.stats.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl AudioSource for WasapiDeviceSource {}

impl Drop for WasapiDeviceSource {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_device_capture_loop(
    track_id: u8,
    device_kind: WasapiDeviceKind,
    device_id: Option<&str>,
    target_format: AudioFormat,
    clock_start: Option<Instant>,
    running: &AtomicBool,
    queue: &Mutex<VecDeque<AudioFrame>>,
    stats: &Mutex<NodeStats>,
    init_tx: mpsc::SyncSender<Result<(), MediaError>>,
) -> Result<(), MediaError> {
    let _com = ComGuard::new_mta()?;

    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| MediaError::Other(format!("CoCreateInstance(MMDeviceEnumerator): {e}")))?
    };

    let flow = match device_kind {
        WasapiDeviceKind::Microphone => eCapture,
        WasapiDeviceKind::SystemLoopback => eRender,
    };

    let device: IMMDevice = match device_id {
        Some(id) if !id.is_empty() => {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                enumerator
                    .GetDevice(PCWSTR(wide.as_ptr()))
                    .map_err(|e| MediaError::Other(format!("GetDevice({id}) failed: {e}")))?
            }
        }
        _ => unsafe {
            enumerator
                .GetDefaultAudioEndpoint(flow, eConsole)
                .map_err(|e| {
                    MediaError::Other(format!("GetDefaultAudioEndpoint({device_kind:?}) failed: {e}"))
                })?
        },
    };

    let audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| MediaError::Other(format!("IMMDevice::Activate(IAudioClient): {e}")))?
    };

    let mix_fmt_ptr = unsafe {
        audio_client
            .GetMixFormat()
            .map_err(|e| MediaError::Other(format!("IAudioClient::GetMixFormat failed: {e}")))?
    };
    let src_format_res = read_wave_format(mix_fmt_ptr);

    let is_loopback = matches!(device_kind, WasapiDeviceKind::SystemLoopback);
    let stream_flags = if is_loopback {
        // Per Microsoft WASAPI docs, loopback mode does not reliably support EVENTCALLBACK
        // across drivers; poll every 10 ms instead.
        AUDCLNT_STREAMFLAGS_LOOPBACK
    } else {
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
    };

    let init_res = unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            stream_flags,
            BUFFER_DURATION_HNS,
            0,
            mix_fmt_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(mix_fmt_ptr as *const core::ffi::c_void)) };

    let src_format = src_format_res?;
    init_res.map_err(|e| MediaError::Other(format!("IAudioClient::Initialize failed: {e}")))?;

    let _event_guard = if is_loopback {
        None
    } else {
        let event = unsafe {
            CreateEventW(None, false, false, None)
                .map_err(|e| MediaError::Other(format!("CreateEventW failed: {e}")))?
        };
        unsafe {
            audio_client
                .SetEventHandle(event)
                .map_err(|e| MediaError::Other(format!("IAudioClient::SetEventHandle failed: {e}")))?;
        }
        Some(HandleGuard(event))
    };

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .map_err(|e| MediaError::Other(format!("GetService(IAudioCaptureClient) failed: {e}")))?
    };

    let endpoint_name = super::get_device_friendly_name(&device)
        .unwrap_or_else(|_| device_id.unwrap_or("<default>").to_string());

    unsafe {
        audio_client
            .Start()
            .map_err(|e| MediaError::Other(format!("IAudioClient::Start failed: {e}")))?;
    }

    tracing::info!(
        track_id,
        kind = ?device_kind,
        endpoint = %endpoint_name,
        sample_rate = src_format.sample_rate,
        channels = src_format.channels,
        encoding = ?src_format.encoding,
        polling_loopback = is_loopback,
        "WASAPI audio capture started"
    );

    let _ = init_tx.send(Ok(()));

    let started = clock_start.unwrap_or_else(Instant::now);
    let mut frames_emitted: u64 = 0;
    let mut emitted_samples_per_ch: u64 = 0;

    while running.load(Ordering::SeqCst) {
        if is_loopback {
            thread::sleep(std::time::Duration::from_millis(10));
            let real_samples_per_ch = drain_capture_packets_counted(
                &capture_client,
                track_id,
                device_kind.track_kind(),
                &src_format,
                target_format,
                started,
                queue,
                stats,
                &mut frames_emitted,
            );
            if real_samples_per_ch > 0 {
                let elapsed_samples_per_ch = elapsed_samples_for_us(
                    started.elapsed().as_micros() as u64,
                    target_format.sample_rate,
                );
                advance_emitted_samples(
                    &mut emitted_samples_per_ch,
                    real_samples_per_ch,
                    elapsed_samples_per_ch,
                );
            } else {
                let elapsed_us = started.elapsed().as_micros() as u64;
                emit_silence_fill_if_behind(
                    track_id,
                    device_kind.track_kind(),
                    target_format,
                    started,
                    elapsed_us,
                    &mut emitted_samples_per_ch,
                    queue,
                    stats,
                    &mut frames_emitted,
                );
            }
            continue;
        }

        let wait = unsafe { WaitForSingleObject(_event_guard.as_ref().unwrap().0, WAIT_TIMEOUT_MS) };
        if wait != WAIT_OBJECT_0 {
            continue;
        }

        let _ = drain_capture_packets_counted(
            &capture_client,
            track_id,
            device_kind.track_kind(),
            &src_format,
            target_format,
            started,
            queue,
            stats,
            &mut frames_emitted,
        );
    }

    let _ = unsafe { audio_client.Stop() };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn drain_capture_packets(
    capture_client: &IAudioCaptureClient,
    track_id: u8,
    kind: AudioTrackKind,
    src_format: &super::SourcePcmFormat,
    target_format: AudioFormat,
    started: Instant,
    queue: &Mutex<VecDeque<AudioFrame>>,
    stats: &Mutex<NodeStats>,
    frames_emitted: &mut u64,
) {
    let _ = drain_capture_packets_counted(
        capture_client,
        track_id,
        kind,
        src_format,
        target_format,
        started,
        queue,
        stats,
        frames_emitted,
    );
}

#[allow(clippy::too_many_arguments)]
fn drain_capture_packets_counted(
    capture_client: &IAudioCaptureClient,
    track_id: u8,
    kind: AudioTrackKind,
    src_format: &super::SourcePcmFormat,
    target_format: AudioFormat,
    started: Instant,
    queue: &Mutex<VecDeque<AudioFrame>>,
    stats: &Mutex<NodeStats>,
    frames_emitted: &mut u64,
) -> u64 {
    let mut total_samples_per_ch: u64 = 0;
    loop {
        let packet_len = match unsafe { capture_client.GetNextPacketSize() } {
            Ok(len) if len > 0 => len,
            _ => break,
        };

        let mut data_ptr = std::ptr::null_mut();
        let mut num_frames = 0u32;
        let mut flags = 0u32;

        if unsafe {
            capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
        }
        .is_err()
        {
            break;
        }

        let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
        let byte_len = num_frames as usize * src_format.block_align();
        let raw_slice = if is_silent {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(data_ptr, byte_len) }
        };

        let samples_i16 =
            decode_pcm_to_i16(raw_slice, num_frames, src_format, target_format, is_silent);

        let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };

        if !samples_i16.is_empty() || packet_len > 0 {
            total_samples_per_ch = total_samples_per_ch
                .saturating_add(target_format.frame_count_for_samples(samples_i16.len()) as u64);
            let pts_ms = started.elapsed().as_millis() as u64;
            let frame = AudioFrame {
                track_id,
                kind,
                format: target_format,
                samples_i16,
                pts_ms,
            };

            push_audio_frame(frame, started, queue, stats, frames_emitted);
        }
    }
    total_samples_per_ch
}

fn elapsed_samples_for_us(elapsed_us: u64, sample_rate: u32) -> u64 {
    ((elapsed_us as u128 * sample_rate.max(1) as u128) / 1_000_000) as u64
}

fn advance_emitted_samples(
    emitted_samples_per_ch: &mut u64,
    real_samples_per_ch: u64,
    elapsed_samples_per_ch: u64,
) {
    *emitted_samples_per_ch = emitted_samples_per_ch.saturating_add(real_samples_per_ch);
    if *emitted_samples_per_ch < elapsed_samples_per_ch {
        *emitted_samples_per_ch = elapsed_samples_per_ch;
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_silence_fill_if_behind(
    track_id: u8,
    kind: AudioTrackKind,
    target_format: AudioFormat,
    started: Instant,
    elapsed_us: u64,
    emitted_samples_per_ch: &mut u64,
    queue: &Mutex<VecDeque<AudioFrame>>,
    stats: &Mutex<NodeStats>,
    frames_emitted: &mut u64,
) -> usize {
    let sr = target_format.sample_rate.max(1);
    let chunk_frames = (sr as u64 / 50).max(1); // 20 ms
    let channels = target_format.channels.max(1) as usize;
    let expected = elapsed_samples_for_us(elapsed_us, sr);
    let mut emitted_chunks = 0usize;

    while expected.saturating_sub(*emitted_samples_per_ch) >= chunk_frames
        && emitted_chunks < MAX_SILENCE_CHUNKS_PER_TICK
    {
        let pts_ms = (*emitted_samples_per_ch * 1000) / sr as u64;
        let frame = AudioFrame {
            track_id,
            kind,
            format: target_format,
            samples_i16: vec![0i16; chunk_frames as usize * channels],
            pts_ms,
        };
        *emitted_samples_per_ch = emitted_samples_per_ch.saturating_add(chunk_frames);
        push_audio_frame(frame, started, queue, stats, frames_emitted);
        emitted_chunks += 1;
    }

    emitted_chunks
}

fn push_audio_frame(
    frame: AudioFrame,
    started: Instant,
    queue: &Mutex<VecDeque<AudioFrame>>,
    stats: &Mutex<NodeStats>,
    frames_emitted: &mut u64,
) {
    *frames_emitted += 1;
    let elapsed_s = started.elapsed().as_secs_f32().max(0.001);
    if let Ok(mut q) = queue.lock() {
        let mut dropped = false;
        if q.len() >= MAX_QUEUED_FRAMES {
            q.pop_front();
            dropped = true;
        }
        q.push_back(frame);
        let depth = q.len();
        drop(q);

        if let Ok(mut st) = stats.lock() {
            st.input_fps = *frames_emitted as f32 / elapsed_s;
            st.output_fps = st.input_fps;
            st.queue_depth = depth;
            if dropped {
                st.dropped_frames += 1;
            }
        }
    }
}

pub(crate) struct HandleGuard(pub(crate) HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_source_constructors_and_metadata() {
        let mic = WasapiDeviceSource::new_microphone(1, None, AudioFormat::default());
        assert_eq!(mic.id(), "wasapi-mic-1");
        assert_eq!(mic.track_id(), 1);
        assert_eq!(mic.device_kind(), WasapiDeviceKind::Microphone);
        assert_eq!(mic.format(), AudioFormat::default());
        assert!(mic.try_recv_frame().is_none());

        let loopb = WasapiDeviceSource::new_system_loopback(0, None, AudioFormat::default());
        assert_eq!(loopb.id(), "wasapi-loopback-0");
        assert_eq!(loopb.device_kind(), WasapiDeviceKind::SystemLoopback);
    }

    #[test]
    fn invalid_device_id_returns_clean_error() {
        let mut src = WasapiDeviceSource::new_microphone(
            2,
            Some("{00000000-0000-0000-0000-000000000000}".into()),
            AudioFormat::default(),
        );
        let res = src.start();
        assert!(res.is_err());
    }

    #[test]
    fn with_clock_and_queue_headroom() {
        let clock = Instant::now();
        let src = WasapiDeviceSource::new_system_loopback(0, None, AudioFormat::default())
            .with_clock(clock);
        assert_eq!(src.clock_start, Some(clock));
        assert_eq!(MAX_QUEUED_FRAMES, 2048);
    }

    #[test]
    fn silence_fill_pacing_and_monotonic_timestamps() {
        let fmt = AudioFormat::default(); // 48 kHz stereo -> 960 frames/ch per 20 ms
        let started = Instant::now();
        let queue = Mutex::new(VecDeque::new());
        let stats = Mutex::new(NodeStats::default());
        let mut frames_emitted = 0u64;
        let mut emitted_samples = 0u64;

        // Before 20 ms: nothing emitted.
        assert_eq!(
            emit_silence_fill_if_behind(
                0,
                AudioTrackKind::SystemLoopback,
                fmt,
                started,
                15_000,
                &mut emitted_samples,
                &queue,
                &stats,
                &mut frames_emitted,
            ),
            0
        );
        assert_eq!(emitted_samples, 0);

        // At 20 ms: exactly 1 silent 20 ms chunk (960 frames/ch, 1920 i16 samples).
        assert_eq!(
            emit_silence_fill_if_behind(
                0,
                AudioTrackKind::SystemLoopback,
                fmt,
                started,
                20_000,
                &mut emitted_samples,
                &queue,
                &stats,
                &mut frames_emitted,
            ),
            1
        );
        assert_eq!(emitted_samples, 960);

        // At 35 ms: gap is only 15 ms, so still no extra chunk.
        assert_eq!(
            emit_silence_fill_if_behind(
                0,
                AudioTrackKind::SystemLoopback,
                fmt,
                started,
                35_000,
                &mut emitted_samples,
                &queue,
                &stats,
                &mut frames_emitted,
            ),
            0
        );

        // At 80 ms: emits 3 chunks covering 20, 40, 60 ms.
        assert_eq!(
            emit_silence_fill_if_behind(
                0,
                AudioTrackKind::SystemLoopback,
                fmt,
                started,
                80_000,
                &mut emitted_samples,
                &queue,
                &stats,
                &mut frames_emitted,
            ),
            3
        );
        assert_eq!(emitted_samples, 3_840);

        // Real packet arrives at 90 ms (10 ms = 480 samples/ch): advances cleanly without drift.
        advance_emitted_samples(&mut emitted_samples, 480, elapsed_samples_for_us(90_000, 48_000));
        assert_eq!(emitted_samples, 4_320);

        // If behind wall clock (e.g., 150 ms elapsed), resyncs forward so no duplicate silence.
        advance_emitted_samples(
            &mut emitted_samples,
            480,
            elapsed_samples_for_us(150_000, 48_000),
        );
        assert_eq!(emitted_samples, 7_200);
        assert_eq!(
            emit_silence_fill_if_behind(
                0,
                AudioTrackKind::SystemLoopback,
                fmt,
                started,
                160_000,
                &mut emitted_samples,
                &queue,
                &stats,
                &mut frames_emitted,
            ),
            0
        );

        let frames: Vec<AudioFrame> = queue.lock().unwrap().drain(..).collect();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames_emitted, 4);
        let pts: Vec<u64> = frames.iter().map(|f| f.pts_ms).collect();
        assert_eq!(pts, vec![0, 20, 40, 60]);
        for frame in &frames {
            assert_eq!(frame.samples_i16.len(), 1_920);
            assert!(frame.samples_i16.iter().all(|&s| s == 0));
        }
    }
}
