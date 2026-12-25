//! DXGI Desktop Duplication video source (`IDXGIOutputDuplication`).
//!
//! Pure public Windows DXGI API — zero DLL injection or hooking.

use std::sync::Mutex;

use crate::{CaptureMode, MediaError, NodeStats, PipelineNode, VideoSource};

use super::{CaptureTarget, VideoFrame, VideoFrameCapture};

#[cfg(windows)]
struct DxgiSession {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    duplication: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    output_width: u32,
    output_height: u32,
    staging: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    staging_width: u32,
    staging_height: u32,
    start_instant: std::time::Instant,
}

// Guarded by Mutex so only one thread accesses the DXGI/D3D11 interfaces at once.
#[cfg(windows)]
unsafe impl Send for DxgiSession {}

/// Anti-cheat-safe DXGI Desktop Duplication capture source (`CaptureMode::DxgiDuplication`).
pub struct DxgiDupCapture {
    id: String,
    name: String,
    target: CaptureTarget,
    acquire_timeout_ms: u32,
    running: bool,
    stats: NodeStats,
    #[cfg(windows)]
    inner: Mutex<Option<DxgiSession>>,
    #[cfg(windows)]
    last_recovery_attempt: Mutex<Option<std::time::Instant>>,
    #[cfg(not(windows))]
    _inner: Mutex<()>,
}

impl DxgiDupCapture {
    pub fn new(target: CaptureTarget) -> Self {
        Self::with_timeout(target, 4)
    }

    pub fn with_timeout(target: CaptureTarget, acquire_timeout_ms: u32) -> Self {
        Self {
            id: "video-dxgi".to_string(),
            name: "DXGI Desktop Duplication".to_string(),
            target,
            acquire_timeout_ms,
            running: false,
            stats: NodeStats::default(),
            #[cfg(windows)]
            inner: Mutex::new(None),
            #[cfg(windows)]
            last_recovery_attempt: Mutex::new(None),
            #[cfg(not(windows))]
            _inner: Mutex::new(()),
        }
    }

    pub fn target(&self) -> CaptureTarget {
        self.target
    }

    pub fn acquire_timeout_ms(&self) -> u32 {
        self.acquire_timeout_ms
    }

    /// Returns the known output or staging dimensions of the active duplication session.
    pub fn content_size(&self) -> Option<(u32, u32)> {
        #[cfg(windows)]
        {
            let guard = self.inner.lock().ok()?;
            let state = guard.as_ref()?;
            let (w, h) = if state.staging_width > 0 && state.staging_height > 0 {
                (state.staging_width, state.staging_height)
            } else {
                (state.output_width, state.output_height)
            };
            if w > 0 && h > 0 {
                Some((w, h))
            } else {
                None
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Acquires the next desktop frame as tightly packed BGRA8.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if !self.running {
            return Ok(None);
        }

        #[cfg(windows)]
        {
            use windows::core::Interface;
            use windows::Win32::Graphics::Direct3D11::{
                ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            };
            use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
            use windows::Win32::Graphics::Dxgi::{
                IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
                DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
            };

            struct ReleaseFrameGuard<'a>(&'a IDXGIOutputDuplication);
            impl Drop for ReleaseFrameGuard<'_> {
                fn drop(&mut self) {
                    let _ = unsafe { self.0.ReleaseFrame() };
                }
            }

            let mut guard = self
                .inner
                .lock()
                .map_err(|_| MediaError::Other("DxgiDupCapture mutex poisoned".to_string()))?;
            let Some(state) = guard.as_mut() else {
                // Previous DXGI_ERROR_ACCESS_LOST recovery may have failed mid-modeswitch;
                // retry periodically so capture cannot stay permanently frozen at Ok(None).
                let should_retry = self
                    .last_recovery_attempt
                    .lock()
                    .map(|last| {
                        last.is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(250))
                    })
                    .unwrap_or(false);
                if !should_retry {
                    return Ok(None);
                }
                if let Ok(mut last) = self.last_recovery_attempt.lock() {
                    *last = Some(std::time::Instant::now());
                }
                match start_dxgi_session(self.target) {
                    Ok(new_session) => {
                        tracing::info!(
                            "DXGI Desktop Duplication recovered for {:?}",
                            self.target
                        );
                        *guard = Some(new_session);
                        if let Ok(mut last) = self.last_recovery_attempt.lock() {
                            *last = None;
                        }
                        return Ok(None);
                    }
                    Err(reinit_err) => {
                        return Err(MediaError::Other(format!(
                            "DXGI Desktop Duplication recovery retry failed: {reinit_err}"
                        )));
                    }
                }
            };

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            let acquire_res = unsafe {
                state.duplication.AcquireNextFrame(
                    self.acquire_timeout_ms,
                    &mut frame_info,
                    &mut resource,
                )
            };

            if let Err(e) = acquire_res {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None);
                }
                if e.code() == DXGI_ERROR_ACCESS_LOST {
                    tracing::warn!(
                        "DXGI Desktop Duplication access lost for {:?}; attempting recovery",
                        self.target
                    );
                    *guard = None;
                    if let Ok(mut last) = self.last_recovery_attempt.lock() {
                        *last = Some(std::time::Instant::now());
                    }
                    match start_dxgi_session(self.target) {
                        Ok(new_session) => {
                            *guard = Some(new_session);
                            if let Ok(mut last) = self.last_recovery_attempt.lock() {
                                *last = None;
                            }
                            return Ok(None);
                        }
                        Err(reinit_err) => {
                            tracing::warn!(
                                "DXGI Desktop Duplication recovery failed: {reinit_err}"
                            );
                            return Err(MediaError::Other(format!(
                                "DXGI Desktop Duplication access lost and recovery failed: {reinit_err}"
                            )));
                        }
                    }
                }
                return Err(MediaError::Other(format!(
                    "DXGI AcquireNextFrame failed: {e}"
                )));
            }

            let _release_guard = ReleaseFrameGuard(&state.duplication);
            if frame_info.LastPresentTime == 0 && frame_info.AccumulatedFrames == 0 {
                return Ok(None);
            }
            let Some(resource) = resource else {
                return Ok(None);
            };

            let src_tex: ID3D11Texture2D = resource.cast().map_err(|e| {
                MediaError::Other(format!("DXGI cast ID3D11Texture2D failed: {e}"))
            })?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };

            let w = src_desc.Width;
            let h = src_desc.Height;
            if w == 0 || h == 0 {
                return Ok(None);
            }

            if state.staging.is_none() || state.staging_width != w || state.staging_height != h {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                unsafe {
                    state
                        .device
                        .CreateTexture2D(&desc, None, Some(&mut staging))
                        .map_err(|e| {
                            MediaError::Other(format!("DXGI CreateTexture2D staging failed: {e}"))
                        })?;
                }
                state.staging = staging;
                state.staging_width = w;
                state.staging_height = h;
            }

            let staging = state
                .staging
                .as_ref()
                .ok_or_else(|| MediaError::Other("DXGI staging texture missing".to_string()))?;

            unsafe {
                state.context.CopyResource(staging, &src_tex);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                state
                    .context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| MediaError::Other(format!("DXGI Map staging failed: {e}")))?;
            }

            let row_bytes = w as usize * 4;
            let pitch = mapped.RowPitch as usize;
            let mut data = vec![0u8; row_bytes * h as usize];
            unsafe {
                let src_ptr = mapped.pData as *const u8;
                for y in 0..h as usize {
                    std::ptr::copy_nonoverlapping(
                        src_ptr.add(y * pitch),
                        data.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
                state.context.Unmap(staging, 0);
            }

            let pts_ms = state.start_instant.elapsed().as_millis() as u64;
            Ok(Some(VideoFrame {
                width: w,
                height: h,
                stride: row_bytes,
                format: super::PixelFormat::Bgra8,
                data,
                pts_ms,
                is_duplicate: false,
            }))
        }

        #[cfg(not(windows))]
        {
            Ok(None)
        }
    }
}

#[cfg(windows)]
fn start_dxgi_session(target: CaptureTarget) -> Result<DxgiSession, MediaError> {
    use windows::core::Interface;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
        DXGI_ERROR_NOT_FOUND, DXGI_OUTPUT_DESC,
    };

    let desired_index = match target {
        CaptureTarget::PrimaryMonitor => None,
        CaptureTarget::MonitorIndex(idx) => Some(idx),
        CaptureTarget::WindowHandle(_) => {
            return Err(MediaError::InvalidWindow(
                "DXGI Desktop Duplication supports monitor targets only; use WgcCapture for windows"
                    .to_string(),
            ));
        }
        CaptureTarget::Synthetic => {
            return Err(MediaError::InvalidWindow(
                "Use SyntheticVideoSource for CaptureTarget::Synthetic".to_string(),
            ));
        }
    };

    let factory: IDXGIFactory1 = unsafe {
        CreateDXGIFactory1()
            .map_err(|e| MediaError::Other(format!("CreateDXGIFactory1 failed: {e}")))?
    };

    let mut seen_outputs = 0usize;
    let mut adapter_index = 0u32;
    let mut fallback_primary: Option<(IDXGIAdapter1, IDXGIOutput, Option<DXGI_OUTPUT_DESC>, usize)> =
        None;
    let mut selected: Option<(IDXGIAdapter1, IDXGIOutput, Option<DXGI_OUTPUT_DESC>, usize)> = None;

    'enumerate: loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => {
                return Err(MediaError::Other(format!(
                    "EnumAdapters1({adapter_index}) failed: {e}"
                )));
            }
        };

        let mut output_index = 0u32;
        loop {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => {
                    return Err(MediaError::Other(format!(
                        "EnumOutputs({output_index}) failed: {e}"
                    )));
                }
            };

            let output_desc = unsafe { output.GetDesc() }.ok();

            match desired_index {
                Some(idx) => {
                    if seen_outputs == idx {
                        selected = Some((adapter.clone(), output, output_desc, seen_outputs));
                        break 'enumerate;
                    }
                }
                None => {
                    if seen_outputs == 0 {
                        fallback_primary =
                            Some((adapter.clone(), output.clone(), output_desc, seen_outputs));
                    }
                    if let Some(desc) = output_desc {
                        let r = desc.DesktopCoordinates;
                        if r.left <= 0 && r.right > 0 && r.top <= 0 && r.bottom > 0 {
                            selected = Some((adapter.clone(), output, Some(desc), seen_outputs));
                            break 'enumerate;
                        }
                    }
                }
            }

            seen_outputs += 1;
            output_index += 1;
        }

        adapter_index += 1;
    }

    let Some((adapter, output, output_desc, chosen_index)) = selected.or(fallback_primary) else {
        return Err(MediaError::InvalidWindow(format!(
            "MonitorIndex({}) not found (enumerated {seen_outputs} output(s))",
            desired_index.unwrap_or(0)
        )));
    };

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| MediaError::Other(format!("DXGI D3D11CreateDevice failed: {e}")))?;
    }

    let device = device.ok_or_else(|| MediaError::Other("DXGI D3D11 device was null".to_string()))?;
    let context =
        context.ok_or_else(|| MediaError::Other("DXGI D3D11 context was null".to_string()))?;

    let output1: IDXGIOutput1 = output
        .cast()
        .map_err(|e| MediaError::Other(format!("DXGI cast IDXGIOutput1 failed: {e}")))?;

    let (output_width, output_height) = output_desc
        .map(|d| {
            let r = d.DesktopCoordinates;
            (
                r.right.saturating_sub(r.left).max(0) as u32,
                r.bottom.saturating_sub(r.top).max(0) as u32,
            )
        })
        .unwrap_or((0, 0));

    let duplication = unsafe { output1.DuplicateOutput(&device) }.map_err(|e| {
        MediaError::Other(format!(
            "DXGI DuplicateOutput failed for monitor {chosen_index}: {e}"
        ))
    })?;

    Ok(DxgiSession {
        device,
        context,
        duplication,
        output_width,
        output_height,
        staging: None,
        staging_width: 0,
        staging_height: 0,
        start_instant: std::time::Instant::now(),
    })
}

impl PipelineNode for DxgiDupCapture {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<(), MediaError> {
        #[cfg(windows)]
        {
            let session = start_dxgi_session(self.target)?;
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| MediaError::Other("DxgiDupCapture mutex poisoned".to_string()))?;
            *guard = Some(session);
            self.running = true;
            Ok(())
        }

        #[cfg(not(windows))]
        {
            Err(MediaError::Other(
                "DXGI Desktop Duplication is only available on Windows".to_string(),
            ))
        }
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.running = false;
        #[cfg(windows)]
        {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| MediaError::Other("DxgiDupCapture mutex poisoned".to_string()))?;
            *guard = None;
        }
        Ok(())
    }

    fn stats(&self) -> NodeStats {
        self.stats.clone()
    }
}

impl VideoSource for DxgiDupCapture {
    fn capture_mode(&self) -> CaptureMode {
        CaptureMode::DxgiDuplication
    }
}

impl VideoFrameCapture for DxgiDupCapture {
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        DxgiDupCapture::next_frame(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_reports_mode_and_rejects_window_or_synthetic() {
        let mut win = DxgiDupCapture::new(CaptureTarget::WindowHandle(1234));
        assert_eq!(win.capture_mode(), CaptureMode::DxgiDuplication);
        assert!(win.start().is_err());

        let mut synth = DxgiDupCapture::new(CaptureTarget::Synthetic);
        assert!(synth.content_size().is_none());
        assert!(synth.start().is_err());
        assert!(synth.next_frame().unwrap().is_none());
        assert!(synth.stop().is_ok());
    }
}
