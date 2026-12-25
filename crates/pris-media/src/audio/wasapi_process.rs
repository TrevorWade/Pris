use super::wasapi_device::{
    advance_emitted_samples, drain_capture_packets_counted, elapsed_samples_for_us,
    emit_silence_fill_if_behind, HandleGuard,
};
use super::{AudioFormat, AudioFrame, AudioTrackKind, ComGuard, SampleEncoding, SourcePcmFormat};
use crate::{AudioSource, MediaError, NodeStats, PipelineNode};
use std::collections::VecDeque;
use std::mem::{size_of, ManuallyDrop};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::core::{implement, Interface, Ref, HRESULT};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{IAgileObject, IAgileObject_Impl, BLOB};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

const BUFFER_DURATION_HNS: i64 = 1_000_000; // 100 ms
const ACTIVATE_TIMEOUT_MS: u32 = 5_000;
const WAIT_TIMEOUT_MS: u32 = 50;

/// Isolated per-process loopback capture using Windows 10 2004+/11 `ActivateAudioInterfaceAsync`
/// with `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
///
/// Captures only audio emitted by `target_pid` and its child process tree (ideal for clean game
/// audio without Discord/browser bleed). Returns a descriptive [`MediaError`] on unsupported OS
/// versions or headless environments.
pub struct WasapiProcessLoopbackSource {
    id: String,
    name: String,
    track_id: u8,
    target_pid: u32,
    format: AudioFormat,
    clock_start: Option<Instant>,
    running: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<AudioFrame>>>,
    stats: Arc<Mutex<NodeStats>>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiProcessLoopbackSource {
    pub fn new(track_id: u8, target_pid: u32, format: AudioFormat) -> Self {
        Self {
            id: format!("wasapi-proc-{target_pid}-t{track_id}"),
            name: format!("WASAPI Process Loopback (PID {target_pid})"),
            track_id,
            target_pid,
            format,
            clock_start: None,
            running: Arc::new(AtomicBool::new(false)),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            stats: Arc::new(Mutex::new(NodeStats::default())),
            worker: None,
        }
    }

    /// Configures a shared session start `Instant` so audio PTS aligns with video and mic capture.
    pub fn with_clock(mut self, start_instant: Instant) -> Self {
        self.clock_start = Some(start_instant);
        self
    }

    pub fn track_id(&self) -> u8 {
        self.track_id
    }

    pub fn target_pid(&self) -> u32 {
        self.target_pid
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

impl PipelineNode for WasapiProcessLoopbackSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<(), MediaError> {
        if self.target_pid == 0 {
            return Err(MediaError::Other(
                "Process loopback target_pid must be non-zero".into(),
            ));
        }
        if self.running.load(Ordering::SeqCst) {
            return Ok(());
        }

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), MediaError>>(1);
        let running = Arc::clone(&self.running);
        running.store(true, Ordering::SeqCst);

        let queue = Arc::clone(&self.queue);
        let stats = Arc::clone(&self.stats);
        let track_id = self.track_id;
        let target_pid = self.target_pid;
        let target_format = self.format;
        let clock_start = self.clock_start;

        let handle = thread::Builder::new()
            .name(format!("pris-wasapi-pid-{target_pid}"))
            .spawn(move || {
                if let Err(err) = run_process_loopback_loop(
                    track_id,
                    target_pid,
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
            .map_err(|e| {
                MediaError::Other(format!("Failed to spawn process loopback thread: {e}"))
            })?;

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
                    "WASAPI process loopback thread exited before completing initialization".into(),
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

impl AudioSource for WasapiProcessLoopbackSource {}

impl Drop for WasapiProcessLoopbackSource {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct SharedEvent(Mutex<Option<isize>>);

impl SharedEvent {
    fn new(handle: HANDLE) -> Self {
        Self(Mutex::new(Some(handle.0 as isize)))
    }

    fn signal(&self) -> windows::core::Result<()> {
        let Ok(guard) = self.0.lock() else {
            return Ok(());
        };
        if let Some(raw) = *guard {
            let event = HANDLE(raw as *mut core::ffi::c_void);
            unsafe { SetEvent(event)? };
        }
        Ok(())
    }

    fn close(&self) {
        if let Ok(mut guard) = self.0.lock() {
            if let Some(raw) = guard.take() {
                let _guard = HandleGuard(HANDLE(raw as *mut core::ffi::c_void));
            }
        }
    }
}

impl Drop for SharedEvent {
    fn drop(&mut self) {
        self.close();
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationCompletionHandler {
    done_event: Arc<SharedEvent>,
}

impl IAgileObject_Impl for ActivationCompletionHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationCompletionHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        self.done_event.signal()
    }
}

fn activate_process_loopback_client(target_pid: u32) -> Result<IAudioClient, MediaError> {
    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    // Borrowed stack pointer valid until after WaitForSingleObject completes.
    // Wrap the entire PROPVARIANT in ManuallyDrop so Drop NEVER invokes PropVariantClear /
    // CoTaskMemFree on the stack-allocated `activation_params` pointer (which causes
    // STATUS_HEAP_CORRUPTION 0xC0000374).
    let prop_variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                            as *mut u8,
                    },
                },
            }),
        },
    });

    let done_event = unsafe {
        CreateEventW(None, true, false, None)
            .map_err(|e| MediaError::Other(format!("CreateEventW failed: {e}")))?
    };
    let shared_event = Arc::new(SharedEvent::new(done_event));

    let handler: IActivateAudioInterfaceCompletionHandler = ActivationCompletionHandler {
        done_event: Arc::clone(&shared_event),
    }
    .into();

    let async_op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop_variant),
            &handler,
        )
        .map_err(|e| {
            shared_event.close();
            MediaError::Other(format!(
                "ActivateAudioInterfaceAsync(process loopback) unsupported or failed (requires Windows 10 2004+): {e}"
            ))
        })?
    };

    let wait_res = unsafe { WaitForSingleObject(done_event, ACTIVATE_TIMEOUT_MS) };
    // Clear and close the handle under mutex so a late ActivateCompleted callback cannot touch a reused handle.
    shared_event.close();
    if wait_res != WAIT_OBJECT_0 {
        return Err(MediaError::Other(format!(
            "Timed out waiting for process loopback activation for PID {target_pid}"
        )));
    }

    let mut activate_hr = HRESULT(0);
    let mut activated_unknown = None;
    unsafe {
        async_op
            .GetActivateResult(&mut activate_hr, &mut activated_unknown)
            .map_err(|e| MediaError::Other(format!("GetActivateResult failed: {e}")))?;
    }

    if activate_hr.is_err() {
        return Err(MediaError::Other(format!(
            "Process loopback activation returned HRESULT 0x{:08X} for PID {target_pid}",
            activate_hr.0 as u32
        )));
    }

    let unknown = activated_unknown.ok_or_else(|| {
        MediaError::Other("Process loopback activation returned null interface".into())
    })?;

    unknown.cast::<IAudioClient>().map_err(|e| {
        MediaError::Other(format!(
            "Failed to cast process loopback interface to IAudioClient: {e}"
        ))
    })
}

#[allow(clippy::too_many_arguments)]
fn run_process_loopback_loop(
    track_id: u8,
    target_pid: u32,
    target_format: AudioFormat,
    clock_start: Option<Instant>,
    running: &AtomicBool,
    queue: &Mutex<VecDeque<AudioFrame>>,
    stats: &Mutex<NodeStats>,
    init_tx: mpsc::SyncSender<Result<(), MediaError>>,
) -> Result<(), MediaError> {
    let _com = ComGuard::new_mta()?;

    let audio_client = activate_process_loopback_client(target_pid)?;

    // Note: GetMixFormat returns E_NOTIMPL on process loopback clients, so request target PCM directly.
    let block_align = target_format.channels * 2;
    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: target_format.channels,
        nSamplesPerSec: target_format.sample_rate,
        nAvgBytesPerSec: target_format.sample_rate * block_align as u32,
        nBlockAlign: block_align,
        wBitsPerSample: 16,
        cbSize: 0,
    };

    let stream_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

    unsafe {
        audio_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                BUFFER_DURATION_HNS,
                0,
                &wfx,
                None,
            )
            .map_err(|e| {
                MediaError::Other(format!("Process loopback IAudioClient::Initialize failed: {e}"))
            })?;
    }

    let event = unsafe {
        CreateEventW(None, false, false, None)
            .map_err(|e| MediaError::Other(format!("CreateEventW failed: {e}")))?
    };
    let _event_guard = HandleGuard(event);

    unsafe {
        audio_client
            .SetEventHandle(event)
            .map_err(|e| MediaError::Other(format!("SetEventHandle failed: {e}")))?;
    }

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .map_err(|e| MediaError::Other(format!("GetService(IAudioCaptureClient) failed: {e}")))?
    };

    unsafe {
        audio_client
            .Start()
            .map_err(|e| MediaError::Other(format!("IAudioClient::Start failed: {e}")))?;
    }

    let _ = init_tx.send(Ok(()));

    let src_format = SourcePcmFormat {
        sample_rate: target_format.sample_rate,
        channels: target_format.channels,
        encoding: SampleEncoding::Pcm16,
    };

    let started = clock_start.unwrap_or_else(Instant::now);
    let mut frames_emitted: u64 = 0;
    let mut emitted_samples_per_ch: u64 = 0;

    while running.load(Ordering::SeqCst) {
        let wait = unsafe { WaitForSingleObject(event, WAIT_TIMEOUT_MS) };
        if wait != WAIT_OBJECT_0 {
            let elapsed_us = started.elapsed().as_micros() as u64;
            emit_silence_fill_if_behind(
                track_id,
                AudioTrackKind::GameProcess,
                target_format,
                started,
                elapsed_us,
                &mut emitted_samples_per_ch,
                queue,
                stats,
                &mut frames_emitted,
            );
            continue;
        }

        let real_samples_per_ch = drain_capture_packets_counted(
            &capture_client,
            track_id,
            AudioTrackKind::GameProcess,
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
                AudioTrackKind::GameProcess,
                target_format,
                started,
                elapsed_us,
                &mut emitted_samples_per_ch,
                queue,
                stats,
                &mut frames_emitted,
            );
        }
    }

    let _ = unsafe { audio_client.Stop() };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_loopback_zero_pid_rejected_cleanly() {
        let mut src = WasapiProcessLoopbackSource::new(0, 0, AudioFormat::default());
        assert!(src.start().is_err());
    }

    #[test]
    fn process_loopback_metadata() {
        let src = WasapiProcessLoopbackSource::new(3, 1234, AudioFormat::default());
        assert_eq!(src.id(), "wasapi-proc-1234-t3");
        assert_eq!(src.track_id(), 3);
        assert_eq!(src.target_pid(), 1234);
        assert_eq!(src.format(), AudioFormat::default());
    }

    #[cfg(windows)]
    #[test]
    fn process_loopback_start_and_stop_does_not_corrupt_heap() {
        let mut src = WasapiProcessLoopbackSource::new(2, std::process::id(), AudioFormat::default());
        match src.start() {
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let _ = src.stop();
            }
            Err(err) => {
                println!("Process loopback unavailable in this environment: {err}");
            }
        }
    }
}
