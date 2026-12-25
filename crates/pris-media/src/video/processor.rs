//! Video color conversion, bilinear scaling, and constant-frame-rate pacing.
//!
//! [`VideoScaler`] performs hardware-accelerated scaling and `BGRA8 -> NV12`
//! conversion via D3D11 (`ID3D11VideoDevice` + `ID3D11VideoContext::VideoProcessorBlt`)
//! across AMD, NVIDIA, and Intel GPUs, with a transparent fixed-point pure-Rust
//! CPU fallback so headless environments and unit tests always pass.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::{MediaError, NodeStats, PipelineNode, VideoProcessor};

use super::{PixelFormat, VideoFrame};

/// Converts a BGRA8 image into tightly packed BT.601 limited-range NV12.
pub fn bgra_to_nv12(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Result<Vec<u8>, MediaError> {
    if width == 0 || height == 0 {
        return Err(MediaError::Other(
            "bgra_to_nv12 requires non-zero dimensions".to_string(),
        ));
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(MediaError::Other(format!(
            "bgra_to_nv12 requires even dimensions, got {width}x{height}"
        )));
    }
    let min_stride = width as usize * 4;
    if stride < min_stride {
        return Err(MediaError::Other(format!(
            "bgra_to_nv12 stride {stride} smaller than minimum {min_stride}"
        )));
    }
    let needed = stride
        .checked_mul(height as usize)
        .ok_or_else(|| MediaError::Other("bgra_to_nv12 buffer size overflow".to_string()))?;
    if src.len() < needed {
        return Err(MediaError::Other(format!(
            "bgra_to_nv12 buffer too short: {} < {needed}",
            src.len()
        )));
    }

    let w = width as usize;
    let h = height as usize;
    let y_plane_len = w * h;
    let mut out = vec![0u8; y_plane_len + y_plane_len / 2];

    // Y plane
    for y in 0..h {
        let src_row = &src[y * stride..y * stride + min_stride];
        let y_row = &mut out[y * w..(y + 1) * w];
        for (y_px, src_px) in y_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
            let b = src_px[0] as i32;
            let g = src_px[1] as i32;
            let r = src_px[2] as i32;
            let y_val = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            *y_px = y_val.clamp(16, 235) as u8;
        }
    }

    // Interleaved UV plane (2x2 box average)
    let uv_plane = &mut out[y_plane_len..];
    for by in 0..(h / 2) {
        let row0 = &src[(by * 2) * stride..(by * 2) * stride + min_stride];
        let row1 = &src[(by * 2 + 1) * stride..(by * 2 + 1) * stride + min_stride];
        let uv_row = &mut uv_plane[by * w..(by + 1) * w];

        for bx in 0..(w / 2) {
            let p0 = bx * 8;
            let p1 = p0 + 4;

            let b = (row0[p0] as i32
                + row0[p1] as i32
                + row1[p0] as i32
                + row1[p1] as i32
                + 2)
                >> 2;
            let g = (row0[p0 + 1] as i32
                + row0[p1 + 1] as i32
                + row1[p0 + 1] as i32
                + row1[p1 + 1] as i32
                + 2)
                >> 2;
            let r = (row0[p0 + 2] as i32
                + row0[p1 + 2] as i32
                + row1[p0 + 2] as i32
                + row1[p1 + 2] as i32
                + 2)
                >> 2;

            let u_val = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v_val = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            uv_row[bx * 2] = u_val.clamp(16, 240) as u8;
            uv_row[bx * 2 + 1] = v_val.clamp(16, 240) as u8;
        }
    }

    Ok(out)
}

/// Resizes a BGRA8 buffer using fixed-point bilinear interpolation into a
/// tightly packed `dst_w * 4` stride buffer.
pub fn resize_bgra_bilinear(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, MediaError> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Err(MediaError::Other(
            "resize_bgra_bilinear requires non-zero dimensions".to_string(),
        ));
    }
    let min_src_stride = src_w as usize * 4;
    if src_stride < min_src_stride {
        return Err(MediaError::Other(format!(
            "resize_bgra_bilinear stride {src_stride} smaller than minimum {min_src_stride}"
        )));
    }
    let needed = src_stride
        .checked_mul(src_h as usize)
        .ok_or_else(|| MediaError::Other("resize_bgra_bilinear size overflow".to_string()))?;
    if src.len() < needed {
        return Err(MediaError::Other(format!(
            "resize_bgra_bilinear buffer too short: {} < {needed}",
            src.len()
        )));
    }

    let dst_stride = dst_w as usize * 4;
    let mut dst = vec![0u8; dst_stride * dst_h as usize];

    if src_w == dst_w && src_h == dst_h {
        for y in 0..src_h as usize {
            let s = &src[y * src_stride..y * src_stride + dst_stride];
            let d = &mut dst[y * dst_stride..(y + 1) * dst_stride];
            d.copy_from_slice(s);
        }
        return Ok(dst);
    }

    // 16.16 fixed-point coordinate stepping with 8-bit interpolation weights
    // (inv_f + f == 256, max weighted sum = 255 * 65536 + 32768 < u32::MAX).
    let step_x: u64 = if dst_w > 1 {
        ((src_w as u64 - 1) << 16) / (dst_w as u64 - 1)
    } else {
        0
    };
    let step_y: u64 = if dst_h > 1 {
        ((src_h as u64 - 1) << 16) / (dst_h as u64 - 1)
    } else {
        0
    };

    let max_x = src_w as usize - 1;
    let max_y = src_h as usize - 1;

    let mut x_table: Vec<(usize, usize, u32, u32)> = Vec::with_capacity(dst_w as usize);
    for dx in 0..dst_w as u64 {
        let sx_fp = dx * step_x;
        let x0 = (sx_fp >> 16) as usize;
        let x1 = (x0 + 1).min(max_x);
        let fx = ((sx_fp >> 8) & 0xFF) as u32;
        let inv_fx = 256 - fx;
        x_table.push((x0 * 4, x1 * 4, inv_fx, fx));
    }

    for dy in 0..dst_h as u64 {
        let sy_fp = dy * step_y;
        let y0 = (sy_fp >> 16) as usize;
        let y1 = (y0 + 1).min(max_y);
        let fy = ((sy_fp >> 8) & 0xFF) as u32;
        let inv_fy = 256 - fy;

        let row0 = &src[y0 * src_stride..y0 * src_stride + min_src_stride];
        let row1 = &src[y1 * src_stride..y1 * src_stride + min_src_stride];
        let out_row = &mut dst[dy as usize * dst_stride..(dy as usize + 1) * dst_stride];

        for (out_px, &(i0, i1, inv_fx, fx)) in out_row.as_chunks_mut::<4>().0.iter_mut().zip(&x_table)
        {
            let w00 = inv_fx * inv_fy;
            let w10 = fx * inv_fy;
            let w01 = inv_fx * fy;
            let w11 = fx * fy;

            for c in 0..4 {
                let p = row0[i0 + c] as u32 * w00
                    + row0[i1 + c] as u32 * w10
                    + row1[i0 + c] as u32 * w01
                    + row1[i1 + c] as u32 * w11;
                out_px[c] = ((p + 32_768) >> 16) as u8;
            }
        }
    }

    Ok(dst)
}

#[cfg(windows)]
struct D3d11VideoProcessor {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    video_device: windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice,
    video_context: windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    dst_width: u32,
    dst_height: u32,
    src_width: u32,
    src_height: u32,
    enumerator: Option<windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorEnumerator>,
    processor: Option<windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor>,
    input_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    input_view: Option<windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorInputView>,
    output_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    output_view: Option<windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorOutputView>,
    staging_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
}

// Guarded by a Mutex inside VideoScaler so all D3D11 accesses are serialized.
#[cfg(windows)]
unsafe impl Send for D3d11VideoProcessor {}

#[cfg(windows)]
impl D3d11VideoProcessor {
    fn try_new(dst_width: u32, dst_height: u32) -> Result<Self, MediaError> {
        use windows::core::Interface;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
            ID3D11VideoContext, ID3D11VideoDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
        };

        if dst_width == 0
            || dst_height == 0
            || !dst_width.is_multiple_of(2)
            || !dst_height.is_multiple_of(2)
        {
            return Err(MediaError::Other(
                "D3D11 NV12 processor requires non-zero even target dimensions".to_string(),
            ));
        }

        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut actual_feature_level = D3D_FEATURE_LEVEL_11_0;

        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut actual_feature_level),
                Some(&mut context),
            )
            .map_err(|e| MediaError::Other(format!("D3D11CreateDevice (video) failed: {e}")))?;
        }

        let device =
            device.ok_or_else(|| MediaError::Other("D3D11 video device was null".to_string()))?;
        let context =
            context.ok_or_else(|| MediaError::Other("D3D11 video context was null".to_string()))?;

        match device.cast::<ID3D11Multithread>() {
            Ok(multithread) => unsafe {
                let _ = multithread.SetMultithreadProtected(true);
            },
            Err(e) => {
                tracing::warn!("D3D11 video processor ID3D11Multithread unavailable: {e}");
            }
        }

        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| MediaError::Other(format!("cast ID3D11VideoDevice failed: {e}")))?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|e| MediaError::Other(format!("cast ID3D11VideoContext failed: {e}")))?;

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            dst_width,
            dst_height,
            src_width: 0,
            src_height: 0,
            enumerator: None,
            processor: None,
            input_tex: None,
            input_view: None,
            output_tex: None,
            output_view: None,
            staging_tex: None,
        })
    }

    fn ensure_pipeline(&mut self, src_width: u32, src_height: u32) -> Result<(), MediaError> {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Texture2D, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
            D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
        };

        if self.src_width == src_width
            && self.src_height == src_height
            && self.processor.is_some()
            && self.input_view.is_some()
            && self.output_view.is_some()
            && self.staging_tex.is_some()
        {
            return Ok(());
        }

        // Clear cached resources before recreating for the new input dimensions.
        self.processor = None;
        self.enumerator = None;
        self.input_view = None;
        self.input_tex = None;
        self.output_view = None;
        self.output_tex = None;
        self.staging_tex = None;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: self.dst_width,
            OutputHeight: self.dst_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| {
                    MediaError::Other(format!("CreateVideoProcessorEnumerator failed: {e}"))
                })?
        };
        let processor = unsafe {
            self.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| MediaError::Other(format!("CreateVideoProcessor failed: {e}")))?
        };

        // BGRA8 GPU input texture
        let in_desc = D3D11_TEXTURE2D_DESC {
            Width: src_width,
            Height: src_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut input_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&in_desc, None, Some(&mut input_tex))
                .map_err(|e| MediaError::Other(format!("CreateTexture2D (BGRA in) failed: {e}")))?;
        }
        let input_tex =
            input_tex.ok_or_else(|| MediaError::Other("D3D11 input texture was null".into()))?;

        // NV12 GPU render-target output texture
        let out_desc = D3D11_TEXTURE2D_DESC {
            Width: self.dst_width,
            Height: self.dst_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&out_desc, None, Some(&mut output_tex))
                .map_err(|e| {
                    MediaError::Other(format!("CreateTexture2D (NV12 out) failed: {e}"))
                })?;
        }
        let output_tex =
            output_tex.ok_or_else(|| MediaError::Other("D3D11 output texture was null".into()))?;

        // NV12 CPU-readable staging texture
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: self.dst_width,
            Height: self.dst_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                .map_err(|e| {
                    MediaError::Other(format!("CreateTexture2D (NV12 staging) failed: {e}"))
                })?;
        }
        let staging_tex =
            staging_tex.ok_or_else(|| MediaError::Other("D3D11 staging texture was null".into()))?;

        let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    &input_tex,
                    &enumerator,
                    &vpiv_desc,
                    Some(&mut input_view),
                )
                .map_err(|e| {
                    MediaError::Other(format!("CreateVideoProcessorInputView failed: {e}"))
                })?;
        }
        let input_view =
            input_view.ok_or_else(|| MediaError::Other("D3D11 input view was null".into()))?;

        let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(
                    &output_tex,
                    &enumerator,
                    &vpov_desc,
                    Some(&mut output_view),
                )
                .map_err(|e| {
                    MediaError::Other(format!("CreateVideoProcessorOutputView failed: {e}"))
                })?;
        }
        let output_view =
            output_view.ok_or_else(|| MediaError::Other("D3D11 output view was null".into()))?;

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_width as i32,
            bottom: src_height as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: self.dst_width as i32,
            bottom: self.dst_height as i32,
        };

        unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            self.video_context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        self.src_width = src_width;
        self.src_height = src_height;
        self.enumerator = Some(enumerator);
        self.processor = Some(processor);
        self.input_tex = Some(input_tex);
        self.input_view = Some(input_view);
        self.output_tex = Some(output_tex);
        self.output_view = Some(output_view);
        self.staging_tex = Some(staging_tex);
        Ok(())
    }

    fn scale_bgra_to_nv12(&mut self, input: &VideoFrame) -> Result<Vec<u8>, MediaError> {
        use std::mem::ManuallyDrop;
        use windows::core::BOOL;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_VIDEO_PROCESSOR_STREAM,
        };

        self.ensure_pipeline(input.width, input.height)?;

        let processor = self
            .processor
            .as_ref()
            .ok_or_else(|| MediaError::Other("D3D11 processor missing".into()))?;
        let input_tex = self
            .input_tex
            .as_ref()
            .ok_or_else(|| MediaError::Other("D3D11 input texture missing".into()))?;
        let input_view = self
            .input_view
            .as_ref()
            .ok_or_else(|| MediaError::Other("D3D11 input view missing".into()))?;
        let output_tex = self
            .output_tex
            .as_ref()
            .ok_or_else(|| MediaError::Other("D3D11 output texture missing".into()))?;
        let output_view = self
            .output_view
            .as_ref()
            .ok_or_else(|| MediaError::Other("D3D11 output view missing".into()))?;
        let staging_tex = self
            .staging_tex
            .as_ref()
            .ok_or_else(|| MediaError::Other("D3D11 staging texture missing".into()))?;

        unsafe {
            self.context.UpdateSubresource(
                input_tex,
                0,
                None,
                input.data.as_ptr() as *const _,
                input.stride as u32,
                0,
            );
        }

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(input_view.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };

        let blt_res = unsafe {
            self.video_context.VideoProcessorBlt(
                processor,
                output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe {
            ManuallyDrop::drop(&mut stream.pInputSurface);
        }
        blt_res.map_err(|e| MediaError::Other(format!("VideoProcessorBlt failed: {e}")))?;

        unsafe {
            self.context.CopyResource(staging_tex, output_tex);
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| MediaError::Other(format!("Map NV12 staging failed: {e}")))?;
        }

        let dst_w = self.dst_width as usize;
        let dst_h = self.dst_height as usize;
        let pitch = mapped.RowPitch as usize;
        let y_plane_len = dst_w * dst_h;
        let mut out = vec![0u8; y_plane_len + y_plane_len / 2];

        unsafe {
            let src_ptr = mapped.pData as *const u8;
            // Y plane
            for y in 0..dst_h {
                std::ptr::copy_nonoverlapping(
                    src_ptr.add(y * pitch),
                    out.as_mut_ptr().add(y * dst_w),
                    dst_w,
                );
            }
            // Interleaved UV plane immediately after pitch * dst_h bytes
            let uv_src = src_ptr.add(dst_h * pitch);
            let uv_dst = out.as_mut_ptr().add(y_plane_len);
            for y in 0..(dst_h / 2) {
                std::ptr::copy_nonoverlapping(
                    uv_src.add(y * pitch),
                    uv_dst.add(y * dst_w),
                    dst_w,
                );
            }
            self.context.Unmap(staging_tex, 0);
        }

        Ok(out)
    }
}

/// Video scaler & color-space converter (`BGRA8 -> NV12`, bilinear resize).
///
/// Uses D3D11 `VideoProcessorBlt` when available on Windows (vendor-agnostic:
/// AMD, NVIDIA, Intel) and always provides a deterministic fixed-point
/// pure-Rust CPU fallback so headless tests pass on any host.
pub struct VideoScaler {
    id: String,
    name: String,
    dst_width: u32,
    dst_height: u32,
    dst_format: PixelFormat,
    prefer_gpu: bool,
    gpu_available: bool,
    running: bool,
    stats: NodeStats,
    #[cfg(windows)]
    gpu: Mutex<Option<D3d11VideoProcessor>>,
    #[cfg(not(windows))]
    _gpu: Mutex<()>,
}

impl VideoScaler {
    /// Creates a scaler that initializes D3D11 `VideoProcessorBlt` on `start()`
    /// and transparently falls back to CPU if unavailable.
    pub fn new(dst_width: u32, dst_height: u32, dst_format: PixelFormat) -> Self {
        Self {
            id: "video-scaler".to_string(),
            name: "Video Scaler (D3D11/CPU)".to_string(),
            dst_width,
            dst_height,
            dst_format,
            prefer_gpu: true,
            gpu_available: false,
            running: false,
            stats: NodeStats::default(),
            #[cfg(windows)]
            gpu: Mutex::new(None),
            #[cfg(not(windows))]
            _gpu: Mutex::new(()),
        }
    }

    /// Creates a scaler pinned to the pure-Rust CPU path.
    pub fn with_cpu_only(dst_width: u32, dst_height: u32, dst_format: PixelFormat) -> Self {
        Self {
            prefer_gpu: false,
            name: "Video Scaler (CPU)".to_string(),
            ..Self::new(dst_width, dst_height, dst_format)
        }
    }

    pub fn dst_width(&self) -> u32 {
        self.dst_width
    }

    pub fn dst_height(&self) -> u32 {
        self.dst_height
    }

    pub fn dst_format(&self) -> PixelFormat {
        self.dst_format
    }

    /// Returns true if the D3D11 GPU video processor is active.
    pub fn using_gpu(&self) -> bool {
        self.gpu_available
    }

    fn try_gpu_bgra_to_nv12(&mut self, input: &VideoFrame) -> Option<Vec<u8>> {
        #[cfg(windows)]
        {
            if !self.gpu_available {
                return None;
            }
            let mut guard = self.gpu.lock().ok()?;
            let proc = guard.as_mut()?;
            match proc.scale_bgra_to_nv12(input) {
                Ok(nv12) => Some(nv12),
                Err(e) => {
                    tracing::warn!("D3D11 VideoProcessorBlt failed, falling back to CPU: {e}");
                    // Driver rejected blit/texture; cleanly drop GPU state and fall back to CPU.
                    *guard = None;
                    self.gpu_available = false;
                    None
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = input;
            None
        }
    }

    /// Processes a single frame into `(dst_width, dst_height, dst_format)`.
    pub fn process(&mut self, input: &VideoFrame) -> Result<VideoFrame, MediaError> {
        if !input.is_valid() {
            return Err(MediaError::Other(
                "VideoScaler received invalid input frame".to_string(),
            ));
        }
        if self.dst_width == 0 || self.dst_height == 0 {
            return Err(MediaError::Other(
                "VideoScaler target dimensions must be non-zero".to_string(),
            ));
        }
        if self.dst_format == PixelFormat::Nv12
            && (!self.dst_width.is_multiple_of(2) || !self.dst_height.is_multiple_of(2))
        {
            return Err(MediaError::Other(
                "VideoScaler NV12 output requires even dimensions".to_string(),
            ));
        }

        // Fast path: identical format and dimensions, tightly packed.
        if input.format == self.dst_format
            && input.width == self.dst_width
            && input.height == self.dst_height
        {
            let tight_stride = self.dst_format.min_stride(self.dst_width);
            if input.stride == tight_stride {
                return Ok(input.clone());
            }
        }

        match (input.format, self.dst_format) {
            (PixelFormat::Bgra8, PixelFormat::Bgra8) => {
                let data = resize_bgra_bilinear(
                    &input.data,
                    input.width,
                    input.height,
                    input.stride,
                    self.dst_width,
                    self.dst_height,
                )?;
                Ok(VideoFrame {
                    width: self.dst_width,
                    height: self.dst_height,
                    stride: self.dst_width as usize * 4,
                    format: PixelFormat::Bgra8,
                    data,
                    pts_ms: input.pts_ms,
                    is_duplicate: input.is_duplicate,
                })
            }
            (PixelFormat::Bgra8, PixelFormat::Nv12) => {
                if let Some(nv12) = self.try_gpu_bgra_to_nv12(input) {
                    return Ok(VideoFrame {
                        width: self.dst_width,
                        height: self.dst_height,
                        stride: self.dst_width as usize,
                        format: PixelFormat::Nv12,
                        data: nv12,
                        pts_ms: input.pts_ms,
                        is_duplicate: input.is_duplicate,
                    });
                }

                let nv12 = if input.width == self.dst_width && input.height == self.dst_height {
                    bgra_to_nv12(&input.data, self.dst_width, self.dst_height, input.stride)?
                } else {
                    let resized = resize_bgra_bilinear(
                        &input.data,
                        input.width,
                        input.height,
                        input.stride,
                        self.dst_width,
                        self.dst_height,
                    )?;
                    bgra_to_nv12(
                        &resized,
                        self.dst_width,
                        self.dst_height,
                        self.dst_width as usize * 4,
                    )?
                };
                Ok(VideoFrame {
                    width: self.dst_width,
                    height: self.dst_height,
                    stride: self.dst_width as usize,
                    format: PixelFormat::Nv12,
                    data: nv12,
                    pts_ms: input.pts_ms,
                    is_duplicate: input.is_duplicate,
                })
            }
            (PixelFormat::Nv12, PixelFormat::Nv12)
                if input.width == self.dst_width && input.height == self.dst_height =>
            {
                let w = self.dst_width as usize;
                let h = self.dst_height as usize;
                let mut out = vec![0u8; w * h + (w * h) / 2];
                for y in 0..h {
                    out[y * w..(y + 1) * w]
                        .copy_from_slice(&input.data[y * input.stride..y * input.stride + w]);
                }
                let src_uv = input.stride * h;
                let dst_uv = w * h;
                for y in 0..(h / 2) {
                    out[dst_uv + y * w..dst_uv + (y + 1) * w].copy_from_slice(
                        &input.data[src_uv + y * input.stride..src_uv + y * input.stride + w],
                    );
                }
                Ok(VideoFrame {
                    width: self.dst_width,
                    height: self.dst_height,
                    stride: w,
                    format: PixelFormat::Nv12,
                    data: out,
                    pts_ms: input.pts_ms,
                    is_duplicate: input.is_duplicate,
                })
            }
            (src, dst) => Err(MediaError::Other(format!(
                "Unsupported VideoScaler conversion: {src:?} {}x{} -> {dst:?} {}x{}",
                input.width, input.height, self.dst_width, self.dst_height
            ))),
        }
    }
}

impl PipelineNode for VideoScaler {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<(), MediaError> {
        if self.dst_width == 0 || self.dst_height == 0 {
            return Err(MediaError::Other(
                "VideoScaler target dimensions must be non-zero".to_string(),
            ));
        }
        if self.dst_format == PixelFormat::Nv12
            && (!self.dst_width.is_multiple_of(2) || !self.dst_height.is_multiple_of(2))
        {
            return Err(MediaError::Other(
                "VideoScaler NV12 output requires even dimensions".to_string(),
            ));
        }

        self.gpu_available = false;
        #[cfg(windows)]
        {
            if self.prefer_gpu && self.dst_format == PixelFormat::Nv12 {
                match D3d11VideoProcessor::try_new(self.dst_width, self.dst_height) {
                    Ok(proc) => {
                        if let Ok(mut guard) = self.gpu.lock() {
                            *guard = Some(proc);
                            self.gpu_available = true;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "D3D11 VideoProcessor init failed, falling back to CPU: {e}"
                        );
                    }
                }
            }
        }
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.running = false;
        self.gpu_available = false;
        #[cfg(windows)]
        {
            if let Ok(mut guard) = self.gpu.lock() {
                *guard = None;
            }
        }
        Ok(())
    }

    fn stats(&self) -> NodeStats {
        self.stats.clone()
    }
}

impl VideoProcessor for VideoScaler {}

/// Counters tracked by [`CfrStabilizer`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CfrStats {
    pub input_frames: u64,
    pub output_frames: u64,
    pub duplicate_frames: u64,
    pub dropped_frames: u64,
    pub target_fps: u32,
}

/// Constant-frame-rate pacer converting variable-rate input into steady slots.
///
/// Tracks duplicated frames (gaps/stalls) and dropped frames (excess rate or
/// non-monotonic timestamps) using exact integer slot timing to prevent drift.
pub struct CfrStabilizer {
    id: String,
    name: String,
    target_fps: u32,
    max_gap_frames: usize,
    advance_grace_ms: u64,
    base_pts_ms: Option<u64>,
    last_input_pts_ms: u64,
    next_slot: u64,
    last_frame: Option<VideoFrame>,
    cfr_stats: CfrStats,
    running: bool,
}

impl CfrStabilizer {
    pub fn new(target_fps: u32) -> Result<Self, MediaError> {
        if target_fps == 0 {
            return Err(MediaError::Other(
                "CfrStabilizer target_fps must be greater than zero".to_string(),
            ));
        }
        Ok(Self {
            id: "video-cfr-stabilizer".to_string(),
            name: format!("CFR Stabilizer ({target_fps} fps)"),
            target_fps,
            max_gap_frames: 5,
            advance_grace_ms: 0,
            base_pts_ms: None,
            last_input_pts_ms: 0,
            next_slot: 0,
            last_frame: None,
            cfr_stats: CfrStats {
                target_fps,
                ..CfrStats::default()
            },
            running: false,
        })
    }

    pub fn with_max_gap_frames(mut self, max_gap_frames: usize) -> Self {
        self.max_gap_frames = max_gap_frames.max(1);
        self
    }

    pub fn with_advance_grace_ms(mut self, grace_ms: u64) -> Self {
        self.advance_grace_ms = grace_ms;
        self
    }

    pub fn target_fps(&self) -> u32 {
        self.target_fps
    }

    pub fn cfr_stats(&self) -> CfrStats {
        self.cfr_stats.clone()
    }

    pub fn reset(&mut self) {
        self.base_pts_ms = None;
        self.last_input_pts_ms = 0;
        self.next_slot = 0;
        self.last_frame = None;
        self.cfr_stats = CfrStats {
            target_fps: self.target_fps,
            ..CfrStats::default()
        };
    }

    fn slot_pts(&self, base_pts_ms: u64, slot_index: u64) -> u64 {
        base_pts_ms.saturating_add((slot_index.saturating_mul(1000)) / self.target_fps as u64)
    }

    fn half_slot_ms(&self) -> u64 {
        1000u64 / (self.target_fps as u64 * 2).max(1)
    }

    /// Feeds one input frame and emits zero, one, or more CFR-paced frames.
    pub fn ingest(&mut self, frame: VideoFrame) -> Vec<VideoFrame> {
        self.cfr_stats.input_frames = self.cfr_stats.input_frames.saturating_add(1);

        let base_pts = match self.base_pts_ms {
            Some(base) => base,
            None => {
                let base = frame.pts_ms;
                self.base_pts_ms = Some(base);
                self.last_input_pts_ms = base;
                self.next_slot = 1;
                self.last_frame = Some(frame.clone());
                self.cfr_stats.output_frames = self.cfr_stats.output_frames.saturating_add(1);
                let mut first = frame;
                first.is_duplicate = false;
                return vec![first];
            }
        };

        // Drop non-monotonic frames.
        if frame.pts_ms < self.last_input_pts_ms {
            self.cfr_stats.dropped_frames = self.cfr_stats.dropped_frames.saturating_add(1);
            return Vec::new();
        }
        self.last_input_pts_ms = frame.pts_ms;

        let half = self.half_slot_ms();
        let next_pts = self.slot_pts(base_pts, self.next_slot);

        // Frame arrived too early for the next CFR slot -> keep latest image so
        // future duplicates never freeze on an older frame, then drop emission.
        if frame.pts_ms.saturating_add(half) < next_pts {
            self.last_frame = Some(frame);
            self.cfr_stats.dropped_frames = self.cfr_stats.dropped_frames.saturating_add(1);
            return Vec::new();
        }

        let mut emitted = Vec::new();
        let mut duplicates_added = 0usize;

        // Fill any skipped slots with duplicates of the previous frame (capped).
        if let Some(prev) = self.last_frame.clone() {
            while self.slot_pts(base_pts, self.next_slot).saturating_add(half) < frame.pts_ms {
                if duplicates_added >= self.max_gap_frames {
                    // Resync slot pointer after an excessive gap to avoid duplicate floods.
                    let rel_ms = frame.pts_ms.saturating_sub(base_pts);
                    self.next_slot = (rel_ms.saturating_mul(self.target_fps as u64)) / 1000;
                    break;
                }
                let dup_pts = self.slot_pts(base_pts, self.next_slot);
                emitted.push(prev.clone_as_duplicate(dup_pts));
                self.cfr_stats.duplicate_frames = self.cfr_stats.duplicate_frames.saturating_add(1);
                self.cfr_stats.output_frames = self.cfr_stats.output_frames.saturating_add(1);
                self.next_slot = self.next_slot.saturating_add(1);
                duplicates_added += 1;
            }
        }

        let out_pts = self.slot_pts(base_pts, self.next_slot);
        let mut out_frame = frame;
        out_frame.pts_ms = out_pts;
        out_frame.is_duplicate = false;
        self.last_frame = Some(out_frame.clone());
        emitted.push(out_frame);
        self.cfr_stats.output_frames = self.cfr_stats.output_frames.saturating_add(1);
        self.next_slot = self.next_slot.saturating_add(1);

        emitted
    }

    /// Emits duplicate frames up to `now_pts_ms` when capture has stalled on a
    /// static screen, capping bursts at `max_gap_frames` and resyncing.
    pub fn advance_to(&mut self, now_pts_ms: u64) -> Vec<VideoFrame> {
        let (Some(base_pts), Some(prev)) = (self.base_pts_ms, self.last_frame.clone()) else {
            return Vec::new();
        };

        let mut emitted = Vec::new();
        while self
            .slot_pts(base_pts, self.next_slot)
            .saturating_add(self.advance_grace_ms)
            <= now_pts_ms
        {
            if emitted.len() >= self.max_gap_frames {
                let rel_ms = now_pts_ms.saturating_sub(base_pts);
                self.next_slot = ((rel_ms.saturating_mul(self.target_fps as u64)) / 1000)
                    .saturating_add(1);
                break;
            }
            let dup_pts = self.slot_pts(base_pts, self.next_slot);
            emitted.push(prev.clone_as_duplicate(dup_pts));
            self.cfr_stats.duplicate_frames = self.cfr_stats.duplicate_frames.saturating_add(1);
            self.cfr_stats.output_frames = self.cfr_stats.output_frames.saturating_add(1);
            self.next_slot = self.next_slot.saturating_add(1);
        }

        emitted
    }
}

impl PipelineNode for CfrStabilizer {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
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
            input_fps: self.target_fps as f32,
            output_fps: self.target_fps as f32,
            dropped_frames: self.cfr_stats.dropped_frames,
            queue_depth: 0,
        }
    }
}

impl VideoProcessor for CfrStabilizer {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::SyntheticVideoSource;

    fn solid_bgra_frame(w: u32, h: u32, r: u8, g: u8, b: u8, pts_ms: u64) -> VideoFrame {
        let mut data = vec![0u8; (w * h * 4) as usize];
        for px in data.as_chunks_mut::<4>().0 {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 255;
        }
        VideoFrame {
            width: w,
            height: h,
            stride: w as usize * 4,
            format: PixelFormat::Bgra8,
            data,
            pts_ms,
            is_duplicate: false,
        }
    }

    #[test]
    fn bgra_to_nv12_primary_colors_bt601() {
        // White
        let white = solid_bgra_frame(4, 4, 255, 255, 255, 0);
        let nv12 = bgra_to_nv12(&white.data, 4, 4, white.stride).unwrap();
        assert_eq!(nv12.len(), 24);
        assert_eq!(nv12[0], 235);
        assert_eq!(nv12[16], 128);
        assert_eq!(nv12[17], 128);

        // Black
        let black = solid_bgra_frame(4, 4, 0, 0, 0, 0);
        let nv12 = bgra_to_nv12(&black.data, 4, 4, black.stride).unwrap();
        assert_eq!(nv12[0], 16);
        assert_eq!(nv12[16], 128);
        assert_eq!(nv12[17], 128);

        // Pure red: Y~81, U~90, V~240
        let red = solid_bgra_frame(4, 4, 255, 0, 0, 0);
        let nv12 = bgra_to_nv12(&red.data, 4, 4, red.stride).unwrap();
        assert!((nv12[0] as i32 - 81).abs() <= 2);
        assert!((nv12[16] as i32 - 90).abs() <= 2);
        assert!((nv12[17] as i32 - 240).abs() <= 2);
    }

    #[test]
    fn video_scaler_resizes_and_converts_bgra_to_nv12() {
        let mut src_data = Vec::with_capacity(8 * 8 * 4);
        for y in 0..8u8 {
            for x in 0..8u8 {
                src_data.extend_from_slice(&[x * 32, y * 32, 128, 255]);
            }
        }
        let src = VideoFrame {
            width: 8,
            height: 8,
            stride: 32,
            format: PixelFormat::Bgra8,
            data: src_data,
            pts_ms: 42,
            is_duplicate: false,
        };

        let mut scaler = VideoScaler::with_cpu_only(4, 4, PixelFormat::Nv12);
        scaler.start().unwrap();
        assert!(!scaler.using_gpu());

        let dst = scaler.process(&src).unwrap();
        assert_eq!(dst.width, 4);
        assert_eq!(dst.height, 4);
        assert_eq!(dst.format, PixelFormat::Nv12);
        assert_eq!(dst.stride, 4);
        assert_eq!(dst.pts_ms, 42);
        assert!(dst.is_valid());
    }

    #[test]
    fn video_scaler_produces_distinct_nv12_for_moving_frames() {
        let mut scaler = VideoScaler::new(320, 180, PixelFormat::Nv12);
        scaler.start().unwrap();
        println!("VideoScaler using_gpu={}", scaler.using_gpu());

        let f0 = SyntheticVideoSource::generate_frame(640, 360, PixelFormat::Bgra8, 0, 0).unwrap();
        let f1 = SyntheticVideoSource::generate_frame(640, 360, PixelFormat::Bgra8, 1, 33).unwrap();
        let f2 = SyntheticVideoSource::generate_frame(640, 360, PixelFormat::Bgra8, 2, 66).unwrap();

        let out0 = scaler.process(&f0).unwrap();
        println!("VideoScaler using_gpu_after_blit={}", scaler.using_gpu());
        let out1 = scaler.process(&f1).unwrap();
        let out2 = scaler.process(&f2).unwrap();

        assert_eq!(out0.format, PixelFormat::Nv12);
        assert_eq!(out0.width, 320);
        assert_eq!(out0.height, 180);
        assert_eq!(out0.stride, 320);
        assert!(out0.is_valid());
        assert!(out1.is_valid());
        assert!(out2.is_valid());
        assert_ne!(out0.data, out1.data);
        assert_ne!(out1.data, out2.data);
    }

    #[test]
    fn cfr_stabilizer_drops_excess_and_duplicates_gaps() {
        let mut pacer = CfrStabilizer::new(30).unwrap();
        pacer.start().unwrap();

        let f0 = solid_bgra_frame(2, 2, 10, 0, 0, 0);
        let out0 = pacer.ingest(f0);
        assert_eq!(out0.len(), 1);
        assert_eq!(out0[0].pts_ms, 0);
        assert!(!out0[0].is_duplicate);

        // Too early (15 ms < 33 ms slot) -> dropped.
        let out_early = pacer.ingest(solid_bgra_frame(2, 2, 20, 0, 0, 15));
        assert!(out_early.is_empty());

        // Right on slot 1 (33 ms).
        let out1 = pacer.ingest(solid_bgra_frame(2, 2, 30, 0, 0, 33));
        assert_eq!(out1.len(), 1);
        assert_eq!(out1[0].pts_ms, 33);
        assert!(!out1[0].is_duplicate);

        // Jump to slot 4 (133 ms) -> expect duplicates at 66 ms and 100 ms, real at 133 ms.
        let out_gap = pacer.ingest(solid_bgra_frame(2, 2, 40, 0, 0, 133));
        assert_eq!(out_gap.len(), 3);
        assert_eq!(out_gap[0].pts_ms, 66);
        assert!(out_gap[0].is_duplicate);
        assert_eq!(out_gap[1].pts_ms, 100);
        assert!(out_gap[1].is_duplicate);
        assert_eq!(out_gap[2].pts_ms, 133);
        assert!(!out_gap[2].is_duplicate);

        let stats = pacer.cfr_stats();
        assert_eq!(stats.input_frames, 4);
        assert_eq!(stats.dropped_frames, 1);
        assert_eq!(stats.duplicate_frames, 2);
        assert_eq!(stats.output_frames, 5);
    }

    #[test]
    fn cfr_stabilizer_advance_to_emits_static_duplicates() {
        let mut pacer = CfrStabilizer::new(30).unwrap();
        let _ = pacer.ingest(solid_bgra_frame(2, 2, 0, 255, 0, 1000));
        let dups = pacer.advance_to(1100);
        assert_eq!(dups.len(), 3);
        assert!(dups.iter().all(|f| f.is_duplicate));
        assert_eq!(dups[0].pts_ms, 1033);
        assert_eq!(dups[1].pts_ms, 1066);
        assert_eq!(dups[2].pts_ms, 1100);
    }

    #[test]
    fn cfr_stabilizer_caps_huge_stall_without_duplicate_flood() {
        let mut pacer = CfrStabilizer::new(60).unwrap();
        let _ = pacer.ingest(solid_bgra_frame(2, 2, 10, 20, 30, 0));

        // 10-second stall via advance_to -> capped at default max_gap_frames (5), then resynced.
        let stalled = pacer.advance_to(10_000);
        assert_eq!(stalled.len(), 5);
        assert!(stalled.iter().all(|f| f.is_duplicate));

        // Calling advance_to at the same timestamp again must NOT flood more duplicates.
        let after_resync = pacer.advance_to(10_000);
        assert!(after_resync.is_empty());

        // Huge jump via ingest -> capped at 5 duplicates + 1 real frame.
        let jumped = pacer.ingest(solid_bgra_frame(2, 2, 40, 50, 60, 20_000));
        assert_eq!(jumped.len(), 6);
        assert_eq!(jumped.iter().filter(|f| f.is_duplicate).count(), 5);
        assert!(!jumped.last().unwrap().is_duplicate);
        assert_eq!(jumped.last().unwrap().pts_ms, 20_000);
    }

    #[test]
    fn cfr_stabilizer_grace_prevents_phase_lock_freeze() {
        let mut pacer = CfrStabilizer::new(60)
            .unwrap()
            .with_advance_grace_ms(16)
            .with_max_gap_frames(2);

        let mut emitted = Vec::new();
        let mut unique_ids = Vec::new();
        let mut last_seen_r = 0u8;

        // Frame 0 establishes the base PTS.
        let out0 = pacer.ingest(solid_bgra_frame(2, 2, 0, 0, 0, 0));
        for f in out0 {
            if !f.is_duplicate {
                unique_ids.push(f.data[2]);
            }
            emitted.push(f);
        }

        // Simulate 120 frames at 60 fps polled with ~15.6 ms timer jitter, where
        // advance_to() fires a few ms past the ideal slot boundary before ingest().
        for i in 1u64..120 {
            let slot_pts = (i * 1000) / 60;
            // Deterministic jitter: 1..=6 ms poll drift around the 15.6 ms cadence.
            let poll_jitter = ((i * 156) / 10) % 6 + 1;
            let poll_pts = slot_pts + poll_jitter;

            let dups = pacer.advance_to(poll_pts);
            emitted.extend(dups);

            let frame_pts = slot_pts + poll_jitter;
            let r = i as u8;
            let out = pacer.ingest(solid_bgra_frame(2, 2, r, 0, 0, frame_pts));
            for f in out {
                if !f.is_duplicate {
                    unique_ids.push(f.data[2]);
                }
                emitted.push(f);
            }

            // Verify last_frame advances continuously even if an early frame is dropped.
            let current_last_r = pacer.last_frame.as_ref().unwrap().data[2];
            assert!(
                current_last_r >= last_seen_r,
                "last_frame regressed: {current_last_r} < {last_seen_r}"
            );
            last_seen_r = current_last_r;
        }

        assert!(
            !emitted.is_empty(),
            "expected emitted frames during 60 fps jitter simulation"
        );
        let unique_ratio = unique_ids.len() as f64 / emitted.len() as f64;
        assert!(
            unique_ratio > 0.90,
            "expected >90% unique frames, got {:.1}% ({}/{})",
            unique_ratio * 100.0,
            unique_ids.len(),
            emitted.len()
        );
        assert_eq!(last_seen_r, 119);
    }
}
