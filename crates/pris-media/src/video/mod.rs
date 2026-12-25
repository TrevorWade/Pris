//! Anti-cheat-safe video capture, GPU enumeration, and frame processing.
//!
//! Uses only documented public Windows APIs (Windows Graphics Capture and
//! DXGI Desktop Duplication) with zero DLL injection or graphics-API hooking.

use serde::{Deserialize, Serialize};

use crate::{MediaError, VideoSource};

pub mod dxgi;
pub mod processor;
pub mod synthetic;
pub mod wgc;

pub use dxgi::DxgiDupCapture;
pub use processor::{
    bgra_to_nv12, resize_bgra_bilinear, CfrStabilizer, CfrStats, VideoScaler,
};
pub use synthetic::{SyntheticVideoConfig, SyntheticVideoSource};
pub use wgc::WgcCapture;

/// Pixel format carried by a [`VideoFrame`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PixelFormat {
    /// 32-bit packed BGRA (4 bytes per pixel).
    Bgra8,
    /// Semi-planar 4:2:0 Y + interleaved UV (1.5 bytes per pixel).
    Nv12,
}

impl PixelFormat {
    /// Minimum row stride in bytes for the luma / packed plane.
    pub fn min_stride(self, width: u32) -> usize {
        match self {
            PixelFormat::Bgra8 => width as usize * 4,
            PixelFormat::Nv12 => width as usize,
        }
    }

    /// Expected byte length for a tightly packed frame with `stride`.
    pub fn expected_buffer_len(self, width: u32, height: u32, stride: usize) -> Option<usize> {
        let min_s = self.min_stride(width);
        if stride < min_s {
            return None;
        }
        match self {
            PixelFormat::Bgra8 => stride.checked_mul(height as usize),
            PixelFormat::Nv12 => {
                if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                    return None;
                }
                let y_bytes = stride.checked_mul(height as usize)?;
                let uv_bytes = stride.checked_mul((height / 2) as usize)?;
                y_bytes.checked_add(uv_bytes)
            }
        }
    }
}

/// Raw uncompressed video frame flowing through capture and processing nodes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub data: Vec<u8>,
    pub pts_ms: u64,
    pub is_duplicate: bool,
}

impl VideoFrame {
    /// Returns true if dimensions, stride, and buffer size are consistent.
    pub fn is_valid(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        match self
            .format
            .expected_buffer_len(self.width, self.height, self.stride)
        {
            Some(expected) => self.data.len() >= expected,
            None => false,
        }
    }

    /// Creates a duplicate frame reusing this frame's pixel data with a new PTS.
    pub fn clone_as_duplicate(&self, pts_ms: u64) -> Self {
        Self {
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: self.format,
            data: self.data.clone(),
            pts_ms,
            is_duplicate: true,
        }
    }
}

/// Target surface to capture.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum CaptureTarget {
    #[default]
    PrimaryMonitor,
    MonitorIndex(usize),
    WindowHandle(isize),
    Synthetic,
}

/// Recognized GPU vendor derived from PCI vendor ID.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
    Other,
}

impl GpuVendor {
    pub fn from_vendor_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 => GpuVendor::Amd,
            0x10DE => GpuVendor::Nvidia,
            0x8086 => GpuVendor::Intel,
            _ => GpuVendor::Other,
        }
    }
}

/// Hardware adapter metadata reported by DXGI (`IDXGIFactory1`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GpuAdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub luid_low: u32,
    pub luid_high: i32,
    pub vendor: GpuVendor,
}

/// Pull-based frame reading interface implemented by Pris video sources.
pub trait VideoFrameCapture: VideoSource {
    /// Returns the next available frame, or `Ok(None)` when no new frame is ready
    /// or the source has stopped / reached its configured end.
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError>;
}

/// Converts a null-terminated UTF-16 buffer into a Rust `String`.
#[cfg(windows)]
pub(crate) fn utf16_array_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Enumerates all GPU adapters visible via DXGI (`IDXGIFactory1`).
///
/// Works identically across AMD, NVIDIA, Intel, and software adapters (WARP).
pub fn enumerate_gpu_adapters() -> Result<Vec<GpuAdapterInfo>, MediaError> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, DXGI_ERROR_NOT_FOUND,
        };

        let factory: IDXGIFactory1 = unsafe {
            CreateDXGIFactory1()
                .map_err(|e| MediaError::Other(format!("CreateDXGIFactory1 failed: {e}")))?
        };

        let mut adapters = Vec::new();
        let mut index: u32 = 0;

        loop {
            let adapter = match unsafe { factory.EnumAdapters1(index) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => {
                    return Err(MediaError::Other(format!(
                        "EnumAdapters1({index}) failed: {e}"
                    )));
                }
            };

            let desc = unsafe {
                adapter.GetDesc1().map_err(|e| {
                    MediaError::Other(format!("IDXGIAdapter1::GetDesc1({index}) failed: {e}"))
                })?
            };

            adapters.push(GpuAdapterInfo {
                name: utf16_array_to_string(&desc.Description),
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                luid_low: desc.AdapterLuid.LowPart,
                luid_high: desc.AdapterLuid.HighPart,
                vendor: GpuVendor::from_vendor_id(desc.VendorId),
            });

            index = index.saturating_add(1);
        }

        Ok(adapters)
    }

    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_vendor_mapping() {
        assert_eq!(GpuVendor::from_vendor_id(0x1002), GpuVendor::Amd);
        assert_eq!(GpuVendor::from_vendor_id(0x10DE), GpuVendor::Nvidia);
        assert_eq!(GpuVendor::from_vendor_id(0x8086), GpuVendor::Intel);
        assert_eq!(GpuVendor::from_vendor_id(0x1414), GpuVendor::Other);
    }

    #[test]
    fn pixel_format_buffer_lengths() {
        assert_eq!(PixelFormat::Bgra8.min_stride(4), 16);
        assert_eq!(PixelFormat::Bgra8.expected_buffer_len(4, 2, 16), Some(32));
        assert_eq!(PixelFormat::Bgra8.expected_buffer_len(4, 2, 12), None);

        assert_eq!(PixelFormat::Nv12.min_stride(4), 4);
        assert_eq!(PixelFormat::Nv12.expected_buffer_len(4, 4, 4), Some(24));
        assert_eq!(PixelFormat::Nv12.expected_buffer_len(3, 4, 3), None);
        assert_eq!(PixelFormat::Nv12.expected_buffer_len(4, 3, 4), None);
    }

    #[test]
    fn enumerate_gpu_adapters_does_not_panic() {
        let res = enumerate_gpu_adapters();
        assert!(res.is_ok(), "enumerate_gpu_adapters failed: {res:?}");
    }
}
