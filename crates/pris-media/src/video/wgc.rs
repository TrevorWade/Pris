//! Windows Graphics Capture (WGC) video source.
//!
//! Uses `Windows.Graphics.Capture` (`Direct3D11CaptureFramePool` +
//! `GraphicsCaptureSession`) with zero DLL injection or hooking.

use std::sync::Mutex;

use crate::{CaptureMode, MediaError, NodeStats, PipelineNode, VideoSource};

use super::{CaptureTarget, VideoFrame, VideoFrameCapture};

#[cfg(windows)]
struct WgcSession {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    d3d_winrt_device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice,
    _item: windows::Graphics::Capture::GraphicsCaptureItem,
    frame_pool: windows::Graphics::Capture::Direct3D11CaptureFramePool,
    session: windows::Graphics::Capture::GraphicsCaptureSession,
    staging: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    staging_width: u32,
    staging_height: u32,
    content_width: i32,
    content_height: i32,
    start_instant: std::time::Instant,
}

// WGC COM/WinRT objects are confined behind a Mutex so only one thread accesses
// them at any time and they are torn down deterministically on stop().
#[cfg(windows)]
unsafe impl Send for WgcSession {}

#[cfg(windows)]
impl Drop for WgcSession {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

/// Anti-cheat-safe Windows Graphics Capture source (`CaptureMode::Wgc`).
pub struct WgcCapture {
    id: String,
    name: String,
    target: CaptureTarget,
    running: bool,
    stats: NodeStats,
    #[cfg(windows)]
    inner: Mutex<Option<WgcSession>>,
    #[cfg(not(windows))]
    _inner: Mutex<()>,
}

impl WgcCapture {
    pub fn new(target: CaptureTarget) -> Self {
        Self::with_id("video-wgc", target)
    }

    pub fn with_id(id: impl Into<String>, target: CaptureTarget) -> Self {
        Self {
            id: id.into(),
            name: "Windows Graphics Capture".to_string(),
            target,
            running: false,
            stats: NodeStats::default(),
            #[cfg(windows)]
            inner: Mutex::new(None),
            #[cfg(not(windows))]
            _inner: Mutex::new(()),
        }
    }

    pub fn target(&self) -> CaptureTarget {
        self.target
    }

    /// Returns true if Windows Graphics Capture is supported on this OS/session.
    pub fn is_supported() -> bool {
        #[cfg(windows)]
        {
            windows::Graphics::Capture::GraphicsCaptureSession::IsSupported().unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Returns the most recently observed capture content dimensions, if started.
    pub fn content_size(&self) -> Option<(u32, u32)> {
        #[cfg(windows)]
        {
            let guard = self.inner.lock().ok()?;
            let state = guard.as_ref()?;
            let w = if state.content_width > 0 {
                state.content_width as u32
            } else {
                state.staging_width
            };
            let h = if state.content_height > 0 {
                state.content_height as u32
            } else {
                state.staging_height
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

    /// Reads the newest captured BGRA8 frame if one is ready, draining any
    /// older queued frames so capture never stalls on stale buffers.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        if !self.running {
            return Ok(None);
        }

        #[cfg(windows)]
        {
            use windows::core::Interface;
            use windows::Graphics::DirectX::DirectXPixelFormat;
            use windows::Win32::Graphics::Direct3D11::{
                ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            };
            use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
            use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;

            struct FrameCloseGuard(windows::Graphics::Capture::Direct3D11CaptureFrame);
            impl Drop for FrameCloseGuard {
                fn drop(&mut self) {
                    let _ = self.0.Close();
                }
            }

            let mut guard = self
                .inner
                .lock()
                .map_err(|_| MediaError::Other("WgcCapture mutex poisoned".to_string()))?;
            let Some(state) = guard.as_mut() else {
                return Ok(None);
            };

            let mut latest_frame: Option<FrameCloseGuard> = None;
            loop {
                match state.frame_pool.TryGetNextFrame() {
                    Ok(f) => {
                        // Replacing drops any previous FrameCloseGuard, closing it immediately.
                        latest_frame = Some(FrameCloseGuard(f));
                    }
                    Err(e) if e.code().is_ok() => break,
                    Err(e) => {
                        tracing::warn!("WGC TryGetNextFrame failed: {e}");
                        drop(latest_frame);
                        return Err(MediaError::Other(format!("WGC TryGetNextFrame failed: {e}")));
                    }
                }
            }
            let Some(frame_guard) = latest_frame else {
                return Ok(None);
            };

            let size = frame_guard
                .0
                .ContentSize()
                .map_err(|e| MediaError::Other(format!("WGC ContentSize failed: {e}")))?;
            if size.Width <= 0 || size.Height <= 0 {
                return Ok(None);
            }

            let needs_recreate =
                size.Width != state.content_width || size.Height != state.content_height;

            let surface = frame_guard
                .0
                .Surface()
                .map_err(|e| MediaError::Other(format!("WGC Surface failed: {e}")))?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
                MediaError::Other(format!("WGC cast IDirect3DDxgiInterfaceAccess failed: {e}"))
            })?;
            let src_tex: ID3D11Texture2D = unsafe {
                access
                    .GetInterface()
                    .map_err(|e| MediaError::Other(format!("WGC GetInterface failed: {e}")))?
            };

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
                            MediaError::Other(format!("WGC CreateTexture2D staging failed: {e}"))
                        })?;
                }
                state.staging = staging;
                state.staging_width = w;
                state.staging_height = h;
            }

            let staging = state
                .staging
                .as_ref()
                .ok_or_else(|| MediaError::Other("WGC staging texture missing".to_string()))?;

            unsafe {
                state.context.CopyResource(staging, &src_tex);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                state
                    .context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| MediaError::Other(format!("WGC Map staging failed: {e}")))?;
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

            // Release surface references and close the current frame BEFORE Recreate().
            drop(src_tex);
            drop(access);
            drop(surface);
            drop(frame_guard);

            if needs_recreate {
                state.content_width = size.Width;
                state.content_height = size.Height;
                state.staging = None;
                state.staging_width = 0;
                state.staging_height = 0;
                if let Err(e) = state.frame_pool.Recreate(
                    &state.d3d_winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    3,
                    size,
                ) {
                    tracing::warn!(
                        "WGC frame_pool.Recreate({}x{}) failed: {e}",
                        size.Width,
                        size.Height
                    );
                }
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
fn resolve_monitor_handle(target: CaptureTarget) -> Result<windows::Win32::Graphics::Gdi::HMONITOR, MediaError> {
    use windows::Win32::Foundation::{LPARAM, POINT, RECT};
    use windows_core::BOOL;
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, MonitorFromPoint, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY,
    };

    match target {
        CaptureTarget::PrimaryMonitor => {
            let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
            if hmon.0.is_null() {
                return Err(MediaError::Other(
                    "No primary monitor available for WGC capture".to_string(),
                ));
            }
            Ok(hmon)
        }
        CaptureTarget::MonitorIndex(idx) => {
            unsafe extern "system" fn collect_monitors(
                hmon: HMONITOR,
                _hdc: HDC,
                _rect: *mut RECT,
                data: LPARAM,
            ) -> BOOL {
                let list = &mut *(data.0 as *mut Vec<HMONITOR>);
                list.push(hmon);
                BOOL(1)
            }

            let mut monitors: Vec<HMONITOR> = Vec::new();
            let _ = unsafe {
                EnumDisplayMonitors(
                    None,
                    None,
                    Some(collect_monitors),
                    LPARAM(&mut monitors as *mut Vec<HMONITOR> as isize),
                )
            };
            monitors.get(idx).copied().ok_or_else(|| {
                MediaError::InvalidWindow(format!(
                    "MonitorIndex({idx}) not available (found {} monitor(s))",
                    monitors.len()
                ))
            })
        }
        _ => Err(MediaError::InvalidWindow(format!(
            "Target {target:?} is not a monitor target"
        ))),
    }
}

#[cfg(windows)]
fn start_wgc_session(target: CaptureTarget) -> Result<WgcSession, MediaError> {
    use windows::core::{factory, Interface};
    use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Win32::Foundation::{HMODULE, HWND};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    if !WgcCapture::is_supported() {
        return Err(MediaError::Other(
            "Windows Graphics Capture is not supported in this environment".to_string(),
        ));
    }

    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| {
        MediaError::Other(format!("IGraphicsCaptureItemInterop unavailable: {e}"))
    })?;

    let item: GraphicsCaptureItem = match target {
        CaptureTarget::Synthetic => {
            return Err(MediaError::InvalidWindow(
                "Use SyntheticVideoSource for CaptureTarget::Synthetic".to_string(),
            ));
        }
        CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => {
            let hmon = resolve_monitor_handle(target)?;
            unsafe {
                interop.CreateForMonitor(hmon).map_err(|e| {
                    MediaError::Other(format!("CreateForMonitor failed for {target:?}: {e}"))
                })?
            }
        }
        CaptureTarget::WindowHandle(raw) => {
            if raw == 0 {
                return Err(MediaError::InvalidWindow(
                    "WindowHandle(0) is not a valid HWND".to_string(),
                ));
            }
            let hwnd = HWND(raw as *mut _);
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Err(MediaError::InvalidWindow(format!(
                    "WindowHandle(0x{raw:x}) is not an existing window"
                )));
            }
            unsafe {
                interop.CreateForWindow(hwnd).map_err(|e| {
                    MediaError::Other(format!("CreateForWindow(0x{raw:x}) failed: {e}"))
                })?
            }
        }
    };

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| MediaError::Other(format!("WGC D3D11CreateDevice failed: {e}")))?;
    }

    let device = device.ok_or_else(|| MediaError::Other("WGC D3D11 device was null".to_string()))?;
    let context =
        context.ok_or_else(|| MediaError::Other("WGC D3D11 context was null".to_string()))?;

    match device.cast::<ID3D11Multithread>() {
        Ok(multithread) => unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        },
        Err(e) => {
            tracing::warn!("WGC ID3D11Multithread unavailable: {e}");
        }
    }

    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|e| MediaError::Other(format!("WGC cast IDXGIDevice failed: {e}")))?;
    let inspectable = unsafe {
        CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device).map_err(|e| {
            MediaError::Other(format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))
        })?
    };
    let d3d_winrt_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|e| MediaError::Other(format!("WGC cast IDirect3DDevice failed: {e}")))?;

    let size = item
        .Size()
        .map_err(|e| MediaError::Other(format!("WGC item.Size() failed: {e}")))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(MediaError::InvalidWindow(format!(
            "WGC capture target has invalid dimensions: {}x{}",
            size.Width, size.Height
        )));
    }

    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &d3d_winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        3,
        size,
    )
    .map_err(|e| MediaError::Other(format!("CreateFreeThreaded failed: {e}")))?;

    let session = frame_pool
        .CreateCaptureSession(&item)
        .map_err(|e| MediaError::Other(format!("CreateCaptureSession failed: {e}")))?;

    // Best-effort borderless capture; older Windows 10 builds return errors safely.
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(true);

    session
        .StartCapture()
        .map_err(|e| MediaError::Other(format!("WGC StartCapture failed: {e}")))?;

    Ok(WgcSession {
        device,
        context,
        d3d_winrt_device,
        _item: item,
        frame_pool,
        session,
        staging: None,
        staging_width: 0,
        staging_height: 0,
        content_width: size.Width,
        content_height: size.Height,
        start_instant: std::time::Instant::now(),
    })
}

impl PipelineNode for WgcCapture {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<(), MediaError> {
        if self.target == CaptureTarget::Synthetic {
            return Err(MediaError::InvalidWindow(
                "Use SyntheticVideoSource for CaptureTarget::Synthetic".to_string(),
            ));
        }

        #[cfg(windows)]
        {
            let session = start_wgc_session(self.target)?;
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| MediaError::Other("WgcCapture mutex poisoned".to_string()))?;
            *guard = Some(session);
            self.running = true;
            Ok(())
        }

        #[cfg(not(windows))]
        {
            Err(MediaError::Other(
                "Windows Graphics Capture is only available on Windows".to_string(),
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
                .map_err(|_| MediaError::Other("WgcCapture mutex poisoned".to_string()))?;
            *guard = None;
        }
        Ok(())
    }

    fn stats(&self) -> NodeStats {
        self.stats.clone()
    }
}

impl VideoSource for WgcCapture {
    fn capture_mode(&self) -> CaptureMode {
        CaptureMode::Wgc
    }
}

impl VideoFrameCapture for WgcCapture {
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        WgcCapture::next_frame(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wgc_reports_mode_and_rejects_synthetic_or_null_hwnd() {
        let mut synth = WgcCapture::new(CaptureTarget::Synthetic);
        assert_eq!(synth.capture_mode(), CaptureMode::Wgc);
        assert!(synth.start().is_err());

        let mut null_hwnd = WgcCapture::new(CaptureTarget::WindowHandle(0));
        assert!(null_hwnd.content_size().is_none());
        assert!(null_hwnd.start().is_err());
        assert!(null_hwnd.next_frame().unwrap().is_none());
        assert!(null_hwnd.stop().is_ok());
    }
}
