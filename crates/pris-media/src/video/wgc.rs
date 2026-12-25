//! Windows Graphics Capture (WGC) video source.
//!
//! Uses `Windows.Graphics.Capture` (`Direct3D11CaptureFramePool` +
//! `GraphicsCaptureSession`) with zero DLL injection or hooking.

use std::sync::Mutex;

use crate::{CaptureMode, MediaError, NodeStats, PipelineNode, VideoSource};

use super::{CaptureTarget, VideoFrame, VideoFrameCapture};

#[cfg(windows)]
struct MonitorHdrInfo {
    hdr_enabled: bool,
    sdr_white_scale: f32,
}

#[cfg(windows)]
impl Default for MonitorHdrInfo {
    fn default() -> Self {
        Self {
            hdr_enabled: false,
            sdr_white_scale: 1.0,
        }
    }
}

#[cfg(windows)]
fn utf16_nul_slice(buf: &[u16]) -> &[u16] {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    &buf[..end]
}

#[cfg(windows)]
fn query_monitor_hdr_info(hmon: windows::Win32::Graphics::Gdi::HMONITOR) -> MonitorHdrInfo {
    use std::mem::size_of;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFOEXW};

    if hmon.0.is_null() {
        return MonitorHdrInfo::default();
    }

    let mut mon_info = MONITORINFOEXW::default();
    mon_info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(hmon, &mut mon_info.monitorInfo as *mut _).as_bool() } {
        return MonitorHdrInfo::default();
    }
    let target_device = utf16_nul_slice(&mon_info.szDevice);

    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    } != ERROR_SUCCESS
        || path_count == 0
    {
        return MonitorHdrInfo::default();
    }

    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        return MonitorHdrInfo::default();
    }
    paths.truncate(path_count as usize);

    for path in &paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } != 0 {
            continue;
        }
        if utf16_nul_slice(&src_name.viewGdiDeviceName) != target_device {
            continue;
        }

        let mut ac = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                size: size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut ac.header) } != 0 {
            return MonitorHdrInfo::default();
        }
        let hdr_enabled = unsafe { (ac.Anonymous.value & 0x2) != 0 };
        if !hdr_enabled {
            return MonitorHdrInfo {
                hdr_enabled: false,
                sdr_white_scale: 1.0,
            };
        }

        let mut sw = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let sdr_white_scale = if unsafe { DisplayConfigGetDeviceInfo(&mut sw.header) } == 0 {
            (sw.SDRWhiteLevel as f32 / 1000.0).clamp(1.0, 12.5)
        } else {
            1.0
        };
        return MonitorHdrInfo {
            hdr_enabled: true,
            sdr_white_scale,
        };
    }

    MonitorHdrInfo::default()
}

/// Decodes an IEEE-754 binary16 (half-precision) float bit pattern to `f32`.
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) & 1) as u32;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;

    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign << 31);
        }
        let mut m = frac;
        let mut e = -14i32;
        while (m & 0x0400) == 0 {
            m <<= 1;
            e -= 1;
        }
        m &= 0x03FF;
        let f32_exp = ((e + 127) as u32) << 23;
        let f32_frac = m << 13;
        f32::from_bits((sign << 31) | f32_exp | f32_frac)
    } else if exp == 31 {
        if frac == 0 {
            f32::from_bits((sign << 31) | 0x7F80_0000)
        } else {
            f32::from_bits((sign << 31) | 0x7FC0_0000 | (frac << 13))
        }
    } else {
        let f32_exp = (exp + 127 - 15) << 23;
        let f32_frac = frac << 13;
        f32::from_bits((sign << 31) | f32_exp | f32_frac)
    }
}

/// Builds a 65536-entry LUT mapping scRGB FP16 channel bit patterns to tone-mapped sRGB `u8`.
pub(crate) fn build_scrgb_f16_to_srgb_u8_lut(sdr_white_scale: f32) -> Box<[u8; 65536]> {
    let scale = sdr_white_scale.max(0.1);
    let mut lut = vec![0u8; 65536];
    for (i, slot) in lut.iter_mut().enumerate() {
        let linear = f16_to_f32(i as u16);
        if !linear.is_finite() || linear <= 0.0 {
            *slot = 0;
            continue;
        }
        let x = linear / scale;
        let y = if x <= 0.85 {
            x
        } else {
            let t = (x - 0.85) / 0.15;
            0.85 + 0.15 * (t / (1.0 + t))
        };
        let s = if y <= 0.0031308 {
            12.92 * y
        } else {
            1.055 * y.powf(1.0 / 2.4) - 0.055
        };
        *slot = (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    lut.into_boxed_slice().try_into().unwrap()
}

/// Tone-maps a single row of RGBA16F (`R16G16B16A16_FLOAT`) scRGB pixels to opaque BGRA8.
pub(crate) fn tonemap_rgba16f_row_to_bgra8(
    src_row: &[u8],
    dst_row: &mut [u8],
    width: usize,
    lut: &[u8; 65536],
) {
    for x in 0..width {
        let s = x * 8;
        let d = x * 4;
        let r = u16::from_le_bytes([src_row[s], src_row[s + 1]]);
        let g = u16::from_le_bytes([src_row[s + 2], src_row[s + 3]]);
        let b = u16::from_le_bytes([src_row[s + 4], src_row[s + 5]]);
        dst_row[d] = lut[b as usize];
        dst_row[d + 1] = lut[g as usize];
        dst_row[d + 2] = lut[r as usize];
        dst_row[d + 3] = 255;
    }
}

#[cfg(windows)]
struct WgcSession {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    d3d_winrt_device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice,
    _item: windows::Graphics::Capture::GraphicsCaptureItem,
    frame_pool: windows::Graphics::Capture::Direct3D11CaptureFramePool,
    session: windows::Graphics::Capture::GraphicsCaptureSession,
    pixel_format: windows::Graphics::DirectX::DirectXPixelFormat,
    staging: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    staging_width: u32,
    staging_height: u32,
    staging_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    hdr_lut: Option<Box<[u8; 65536]>>,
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
            use windows::Win32::Graphics::Direct3D11::{
                ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            };
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
            };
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

            if state.staging.is_none()
                || state.staging_width != w
                || state.staging_height != h
                || state.staging_format != src_desc.Format
            {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: src_desc.Format,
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
                state.staging_format = src_desc.Format;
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
            if src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                let lut = state
                    .hdr_lut
                    .get_or_insert_with(|| build_scrgb_f16_to_srgb_u8_lut(1.0));
                let src_ptr = mapped.pData as *const u8;
                let src_row_bytes = w as usize * 8;
                for y in 0..h as usize {
                    let src_row =
                        unsafe { std::slice::from_raw_parts(src_ptr.add(y * pitch), src_row_bytes) };
                    let dst_row = &mut data[y * row_bytes..(y + 1) * row_bytes];
                    tonemap_rgba16f_row_to_bgra8(src_row, dst_row, w as usize, lut);
                }
            } else {
                unsafe {
                    let src_ptr = mapped.pData as *const u8;
                    for y in 0..h as usize {
                        std::ptr::copy_nonoverlapping(
                            src_ptr.add(y * pitch),
                            data.as_mut_ptr().add(y * row_bytes),
                            row_bytes,
                        );
                    }
                }
            }
            unsafe {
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
                state.staging_format = DXGI_FORMAT_UNKNOWN;
                if let Err(e) = state.frame_pool.Recreate(
                    &state.d3d_winrt_device,
                    state.pixel_format,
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
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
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

    let (item, hmon): (GraphicsCaptureItem, windows::Win32::Graphics::Gdi::HMONITOR) = match target {
        CaptureTarget::Synthetic => {
            return Err(MediaError::InvalidWindow(
                "Use SyntheticVideoSource for CaptureTarget::Synthetic".to_string(),
            ));
        }
        CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => {
            let hmon = resolve_monitor_handle(target)?;
            let item = unsafe {
                interop.CreateForMonitor(hmon).map_err(|e| {
                    MediaError::Other(format!("CreateForMonitor failed for {target:?}: {e}"))
                })?
            };
            (item, hmon)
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
            let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let item = unsafe {
                interop.CreateForWindow(hwnd).map_err(|e| {
                    MediaError::Other(format!("CreateForWindow(0x{raw:x}) failed: {e}"))
                })?
            };
            (item, hmon)
        }
    };

    let hdr = query_monitor_hdr_info(hmon);
    tracing::info!(
        hdr_enabled = hdr.hdr_enabled,
        sdr_white_scale = hdr.sdr_white_scale,
        "WGC capture monitor color space detected"
    );
    let (pixel_format, hdr_lut) = if hdr.hdr_enabled {
        (
            DirectXPixelFormat::R16G16B16A16Float,
            Some(build_scrgb_f16_to_srgb_u8_lut(hdr.sdr_white_scale)),
        )
    } else {
        (DirectXPixelFormat::B8G8R8A8UIntNormalized, None)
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
        pixel_format,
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
        pixel_format,
        staging: None,
        staging_width: 0,
        staging_height: 0,
        staging_format: DXGI_FORMAT_UNKNOWN,
        hdr_lut,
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

    #[test]
    fn f16_to_f32_decodes_special_and_normal_values() {
        let pos_zero = f16_to_f32(0x0000);
        assert_eq!(pos_zero, 0.0);
        assert!(pos_zero.is_sign_positive());

        let neg_zero = f16_to_f32(0x8000);
        assert_eq!(neg_zero, 0.0);
        assert!(neg_zero.is_sign_negative());

        assert_eq!(f16_to_f32(0x3C00), 1.0);
        assert_eq!(f16_to_f32(0xBC00), -1.0);
        assert_eq!(f16_to_f32(0x4200), 3.0);

        // Smallest positive subnormal: 2^-24
        assert_eq!(f16_to_f32(0x0001), 2.0_f32.powi(-24));
        // Largest subnormal: 1023 * 2^-24
        assert_eq!(f16_to_f32(0x03FF), 1023.0 * 2.0_f32.powi(-24));

        assert_eq!(f16_to_f32(0x7C00), f32::INFINITY);
        assert!(f16_to_f32(0x7E00).is_nan());
    }

    #[test]
    fn scrgb_lut_preserves_sdr_white_and_soft_rolls_hdr_highlights() {
        let lut = build_scrgb_f16_to_srgb_u8_lut(3.0);
        assert_eq!(lut[0x0000], 0); // 0.0
        assert_eq!(lut[0x8000], 0); // -0.0
        assert_eq!(lut[0xBC00], 0); // -1.0

        let sdr_white = lut[0x4200]; // 3.0
        let hdr_6 = lut[0x4600]; // 6.0
        let hdr_12 = lut[0x4A00]; // 12.0
        assert!(
            (244..=248).contains(&sdr_white),
            "expected SDR white 3.0 near 246, got {sdr_white}"
        );
        assert!(
            sdr_white < hdr_6 && hdr_6 < hdr_12,
            "expected strictly increasing highlights: 3.0={sdr_white}, 6.0={hdr_6}, 12.0={hdr_12}"
        );
        assert!(hdr_12 < 255, "expected HDR 12.0 not clipped to 255, got {hdr_12}");
    }

    #[test]
    fn tonemap_rgba16f_row_swaps_rb_and_forces_opaque_alpha() {
        let lut = build_scrgb_f16_to_srgb_u8_lut(1.0);
        // Pixel 0: R=1.0 (0x3C00), G=0.5 (0x3800), B=0.0 (0x0000), A=0.25 (0x3400)
        // Pixel 1: R=0.0 (0x0000), G=0.0 (0x0000), B=1.0 (0x3C00), A=0.0 (0x0000)
        let mut src = Vec::with_capacity(16);
        for v in [0x3C00u16, 0x3800, 0x0000, 0x3400, 0x0000, 0x0000, 0x3C00, 0x0000] {
            src.extend_from_slice(&v.to_le_bytes());
        }
        let mut dst = vec![0u8; 8];
        tonemap_rgba16f_row_to_bgra8(&src, &mut dst, 2, &lut);
        assert_eq!(
            &dst[0..4],
            &[lut[0x0000], lut[0x3800], lut[0x3C00], 255]
        );
        assert_eq!(
            &dst[4..8],
            &[lut[0x3C00], lut[0x0000], lut[0x0000], 255]
        );
    }
}
