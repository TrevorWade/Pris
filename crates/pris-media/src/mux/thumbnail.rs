//! JPEG thumbnail and horizontal storyboard strip generation from MP4 files.
//!
//! On Windows, decodes frames with Media Foundation (`IMFSourceReader` with hardware/software
//! video processing enabled) and encodes JPEGs via Windows Imaging Component (WIC).
//! Falls back cleanly to a dark slate gradient JPEG when a file cannot be decoded
//! (for example, synthetic test fixtures containing dummy H.264 payloads).

use std::fs;
use std::path::{Path, PathBuf};

use crate::mux::inspect_mp4;
use crate::MediaError;

fn ensure_parent_dir(path: &Path) -> Result<(), MediaError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| MediaError::Other(format!("Failed to create thumbnail dir: {e}")))?;
        }
    }
    Ok(())
}

fn even_dim(v: u32) -> u32 {
    let clamped = v.max(2);
    if clamped.is_multiple_of(2) {
        clamped
    } else {
        clamped - 1
    }
}

fn fit_aspect_even(src_w: u32, src_h: u32, max_w: u32, allow_upscale: bool) -> (u32, u32) {
    let sw = src_w.max(1);
    let sh = src_h.max(1);
    let target_w = if allow_upscale {
        max_w.max(2)
    } else {
        max_w.max(2).min(sw)
    };
    let target_h = ((target_w as u64 * sh as u64) / sw as u64) as u32;
    (even_dim(target_w), even_dim(target_h))
}

fn make_slate_gradient_bgra(width: u32, height: u32, phase: u32) -> Vec<u8> {
    let w = width.max(2) as usize;
    let h = height.max(2) as usize;
    let mut buf = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let ny = (y as u32 * 255) / (h.max(2) as u32 - 1);
        for x in 0..w {
            let nx = (x as u32 * 255) / (w.max(2) as u32 - 1);
            let r = (18 + (nx / 12) + ((phase * 7) % 16)).min(255) as u8;
            let g = (24 + (ny / 10) + ((phase * 5) % 14)).min(255) as u8;
            let b = (36 + ((nx + ny) / 14) + ((phase * 9) % 20)).min(255) as u8;
            buf.extend_from_slice(&[b, g, r, 255]);
        }
    }
    buf
}

fn guess_source_dimensions(mp4_path: &Path) -> (u32, u32, u64) {
    if let Ok(info) = inspect_mp4(mp4_path) {
        if let Some(v) = info.video_tracks.first() {
            if v.width > 0 && v.height > 0 {
                return (v.width, v.height, info.duration_ms);
            }
        }
        return (1280, 720, info.duration_ms);
    }
    (1280, 720, 0)
}

/// Generate a single JPEG thumbnail for `mp4_path` and save it to `out_path`.
///
/// When `timestamp_ms` is `None`, seeks to 20% of the video duration (or `1000 ms` when
/// appropriate). Preserves aspect ratio with even output dimensions capped at `max_width`.
pub fn generate_thumbnail_jpeg(
    mp4_path: &Path,
    out_path: &Path,
    timestamp_ms: Option<u64>,
    max_width: u32,
) -> Result<PathBuf, MediaError> {
    ensure_parent_dir(out_path)?;
    let max_w = if max_width == 0 { 640 } else { max_width };

    #[cfg(windows)]
    {
        let (src_w, src_h, duration_ms) = guess_source_dimensions(mp4_path);
        let default_ts = if duration_ms >= 5_000 {
            duration_ms / 5
        } else if duration_ms > 1_000 {
            1_000
        } else {
            duration_ms / 5
        };
        let target_ms = timestamp_ms.unwrap_or(default_ts);

        let (bgra, w, h) = match win::decode_frame_bgra(mp4_path, target_ms) {
            Ok((frame_bgra, fw, fh)) => {
                let (dw, dh) = fit_aspect_even(fw, fh, max_w, false);
                let resized = if dw != fw || dh != fh {
                    crate::video::processor::resize_bgra_bilinear(
                        &frame_bgra,
                        fw,
                        fh,
                        fw as usize * 4,
                        dw,
                        dh,
                    )?
                } else {
                    frame_bgra
                };
                (resized, dw, dh)
            }
            Err(err) => {
                tracing::warn!(
                    "MF thumbnail decode failed for {:?} ({err}); using fallback gradient",
                    mp4_path
                );
                let (dw, dh) = fit_aspect_even(src_w, src_h, max_w, false);
                (make_slate_gradient_bgra(dw, dh, 0), dw, dh)
            }
        };

        win::encode_bgra_to_jpeg_wic(&bgra, w, h, out_path)?;
        Ok(out_path.to_path_buf())
    }

    #[cfg(not(windows))]
    {
        let _ = (mp4_path, timestamp_ms, max_w);
        write_minimal_jpeg_placeholder(out_path)?;
        Ok(out_path.to_path_buf())
    }
}

/// Generate a horizontal JPEG storyboard strip with `columns` evenly spaced frames
/// (clamped to `[2, 16]`), each scaled to `thumb_width`.
pub fn generate_storyboard_jpeg(
    mp4_path: &Path,
    out_path: &Path,
    columns: u32,
    thumb_width: u32,
) -> Result<PathBuf, MediaError> {
    ensure_parent_dir(out_path)?;
    let cols = columns.clamp(2, 16);
    let tw = even_dim(if thumb_width == 0 { 320 } else { thumb_width });

    #[cfg(windows)]
    {
        let (src_w, src_h, meta_duration_ms) = guess_source_dimensions(mp4_path);
        let (canvas, canvas_w, canvas_h) = match win::decode_storyboard_bgra(
            mp4_path,
            cols,
            tw,
            meta_duration_ms,
        ) {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!(
                    "MF storyboard decode failed for {:?} ({err}); using fallback gradient strip",
                    mp4_path
                );
                let (tile_w, tile_h) = fit_aspect_even(src_w, src_h, tw, true);
                let canvas_w = tile_w * cols;
                let mut canvas = vec![0u8; canvas_w as usize * tile_h as usize * 4];
                for c in 0..cols {
                    let tile = make_slate_gradient_bgra(tile_w, tile_h, c);
                    blit_tile(&mut canvas, canvas_w, &tile, tile_w, tile_h, c * tile_w);
                }
                (canvas, canvas_w, tile_h)
            }
        };

        win::encode_bgra_to_jpeg_wic(&canvas, canvas_w, canvas_h, out_path)?;
        Ok(out_path.to_path_buf())
    }

    #[cfg(not(windows))]
    {
        let _ = (mp4_path, cols, tw);
        write_minimal_jpeg_placeholder(out_path)?;
        Ok(out_path.to_path_buf())
    }
}

#[cfg(windows)]
fn blit_tile(
    canvas: &mut [u8],
    canvas_w: u32,
    tile: &[u8],
    tile_w: u32,
    tile_h: u32,
    x_offset: u32,
) {
    let canvas_stride = canvas_w as usize * 4;
    let tile_stride = tile_w as usize * 4;
    let dst_x = x_offset as usize * 4;
    for y in 0..tile_h as usize {
        let src_start = y * tile_stride;
        let dst_start = y * canvas_stride + dst_x;
        canvas[dst_start..dst_start + tile_stride]
            .copy_from_slice(&tile[src_start..src_start + tile_stride]);
    }
}

#[cfg(not(windows))]
fn write_minimal_jpeg_placeholder(out_path: &Path) -> Result<(), MediaError> {
    // Minimal 1x1 black baseline JPEG (SOI + APP0 + DQT + SOF0 + DHT + SOS + data + EOI).
    const MIN_JPEG: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x01, 0x00,
        0x48, 0x00, 0x48, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00,
        0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x09, 0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08,
        0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x37, 0xFF, 0xD9,
    ];
    fs::write(out_path, MIN_JPEG)
        .map_err(|e| MediaError::Other(format!("Failed to write placeholder JPEG: {e}")))
}

#[cfg(windows)]
mod win {
    use std::mem::ManuallyDrop;
    use std::ptr;

    use windows::core::{GUID, HSTRING, Interface};
    use windows::Win32::Foundation::GENERIC_WRITE;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
        IWICImagingFactory, WICBitmapEncoderNoCache,
    };
    use windows::Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFAttributes, IMFMediaType, IMFSourceReader, MFCreateAttributes,
        MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Video, MFVideoFormat_RGB32,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
        MF_MT_SUBTYPE, MF_PD_DURATION, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
        MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
        MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::System::Variant::{VT_I8, VT_UI8};

    use super::*;
    use crate::encode::mf_video::win_guard_helper::MfGuardToken;

    #[derive(Clone, Copy)]
    struct VideoTypeMetrics {
        visible_w: u32,
        visible_h: u32,
        coded_w: u32,
        coded_h: u32,
        default_stride: i32,
    }

    fn read_video_type_metrics(mt: &IMFMediaType) -> Result<VideoTypeMetrics, MediaError> {
        let frame_size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map_err(|e| MediaError::Other(format!("GetUINT64 frame size failed: {e}")))?;
        let coded_w = (frame_size >> 32) as u32;
        let coded_h = (frame_size & 0xFFFF_FFFF) as u32;
        if coded_w == 0 || coded_h == 0 {
            return Err(MediaError::Other(
                "Decoded video frame dimensions are zero".into(),
            ));
        }

        let mut visible_w = coded_w;
        let mut visible_h = coded_h;
        // MFVideoArea is 16 bytes: OffsetX (4), OffsetY (4), Area.cx (i32, 4), Area.cy (i32, 4).
        let mut area_blob = [0u8; 16];
        let mut blob_len = 0u32;
        if unsafe {
            mt.GetBlob(
                &MF_MT_MINIMUM_DISPLAY_APERTURE,
                &mut area_blob,
                Some(&mut blob_len),
            )
        }
        .is_ok()
            && blob_len >= 16
        {
            let cx = i32::from_le_bytes([
                area_blob[8],
                area_blob[9],
                area_blob[10],
                area_blob[11],
            ]);
            let cy = i32::from_le_bytes([
                area_blob[12],
                area_blob[13],
                area_blob[14],
                area_blob[15],
            ]);
            if cx > 0 && cy > 0 {
                visible_w = (cx as u32).min(coded_w);
                visible_h = (cy as u32).min(coded_h);
            }
        }

        let default_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|v| v as i32)
            .unwrap_or((coded_w as i32) * 4);

        Ok(VideoTypeMetrics {
            visible_w,
            visible_h,
            coded_w,
            coded_h,
            default_stride,
        })
    }

    fn open_video_reader(
        mp4_path: &Path,
    ) -> Result<(MfGuardToken, IMFSourceReader, VideoTypeMetrics, u64), MediaError> {
        let guard = MfGuardToken::new()?;
        let mut attrs: Option<IMFAttributes> = None;
        unsafe {
            MFCreateAttributes(&mut attrs, 1)
                .map_err(|e| MediaError::Other(format!("MFCreateAttributes failed: {e}")))?;
        }
        let attrs = attrs.ok_or_else(|| MediaError::Other("IMFAttributes was null".into()))?;
        unsafe {
            attrs
                .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(|e| MediaError::Other(e.to_string()))?;
        }

        let url = HSTRING::from(mp4_path.as_os_str());
        let reader = unsafe { MFCreateSourceReaderFromURL(&url, Some(&attrs)) }
            .map_err(|e| MediaError::Other(format!("MFCreateSourceReaderFromURL failed: {e}")))?;

        let rgb_type: IMFMediaType = unsafe { MFCreateMediaType() }
            .map_err(|e| MediaError::Other(format!("MFCreateMediaType failed: {e}")))?;
        unsafe {
            rgb_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            rgb_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                .map_err(|e| MediaError::Other(e.to_string()))?;
            reader
                .SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    None,
                    &rgb_type,
                )
                .map_err(|e| MediaError::Other(format!("SetCurrentMediaType RGB32 failed: {e}")))?;
        }

        let curr_type =
            unsafe { reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) }
                .map_err(|e| MediaError::Other(format!("GetCurrentMediaType failed: {e}")))?;
        let metrics = read_video_type_metrics(&curr_type)?;

        let duration_ms = unsafe {
            match reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            {
                Ok(mut pv) => {
                    let inner = &*pv.Anonymous.Anonymous;
                    let dur_100ns = if inner.vt == VT_UI8 {
                        inner.Anonymous.uhVal
                    } else if inner.vt == VT_I8 {
                        inner.Anonymous.hVal.max(0) as u64
                    } else {
                        0
                    };
                    let _ = PropVariantClear(&mut pv);
                    dur_100ns / 10_000
                }
                Err(_) => 0,
            }
        };

        Ok((guard, reader, metrics, duration_ms))
    }

    fn read_frame_at_ms(
        reader: &IMFSourceReader,
        metrics: &mut VideoTypeMetrics,
        timestamp_ms: u64,
    ) -> Result<(Vec<u8>, u32, u32), MediaError> {
        let pos_100ns = (timestamp_ms as i64).saturating_mul(10_000);
        let prop = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_I8,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 { hVal: pos_100ns },
                }),
            },
        });
        unsafe {
            let _ = reader.SetCurrentPosition(&GUID::zeroed(), &*prop);
        }

        for _ in 0..30 {
            let mut flags = 0u32;
            let mut sample = None;
            unsafe {
                reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        None,
                        Some(&mut sample),
                    )
                    .map_err(|e| MediaError::Other(format!("ReadSample video failed: {e}")))?;
            }

            if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                if let Ok(curr_type) = unsafe {
                    reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                } {
                    if let Ok(updated) = read_video_type_metrics(&curr_type) {
                        *metrics = updated;
                    }
                }
            }

            if let Some(s) = sample {
                let w = metrics.visible_w as usize;
                let h = metrics.visible_h as usize;
                let row_bytes = w * 4;
                let mut bgra = vec![0u8; row_bytes * h];
                let mut copied = false;

                // Prefer GetBufferByIndex(0) -> IMF2DBuffer::Lock2D FIRST so GPU/decoder pitch is preserved.
                let buf_count = unsafe { s.GetBufferCount().unwrap_or(0) };
                if buf_count == 1 {
                    if let Ok(buf0) = unsafe { s.GetBufferByIndex(0) } {
                        if let Ok(buf2d) = buf0.cast::<IMF2DBuffer>() {
                            let mut scan0: *mut u8 = ptr::null_mut();
                            let mut pitch = 0i32;
                            if unsafe { buf2d.Lock2D(&mut scan0, &mut pitch) }.is_ok() {
                                copy_rows_to_top_down(&mut bgra, scan0, pitch, w, h);
                                unsafe {
                                    let _ = buf2d.Unlock2D();
                                }
                                copied = true;
                            }
                        }
                    }
                }

                if !copied {
                    let buffer = unsafe { s.ConvertToContiguousBuffer() }
                        .map_err(|e| MediaError::Other(e.to_string()))?;

                    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
                        let mut scan0: *mut u8 = ptr::null_mut();
                        let mut pitch = 0i32;
                        unsafe {
                            buf2d
                                .Lock2D(&mut scan0, &mut pitch)
                                .map_err(|e| MediaError::Other(e.to_string()))?;
                        }
                        copy_rows_to_top_down(&mut bgra, scan0, pitch, w, h);
                        unsafe {
                            let _ = buf2d.Unlock2D();
                        }
                    } else {
                        let mut ptr_buf: *mut u8 = ptr::null_mut();
                        let mut len = 0u32;
                        unsafe {
                            buffer
                                .Lock(&mut ptr_buf, None, Some(&mut len))
                                .map_err(|e| MediaError::Other(e.to_string()))?;
                        }
                        let coded_h = metrics.coded_h as usize;
                        let coded_stride = (metrics.coded_w as usize) * 4;
                        let stride = if metrics.default_stride != 0 {
                            metrics.default_stride
                        } else if coded_h > 0 && (len as usize) >= coded_h * coded_stride {
                            (len as usize / coded_h) as i32
                        } else {
                            coded_stride as i32
                        };
                        if stride < 0 {
                            let abs_stride = stride.unsigned_abs() as usize;
                            for y in 0..h {
                                let src_y = h - 1 - y;
                                let src_off = src_y * abs_stride;
                                if src_off + row_bytes <= len as usize {
                                    unsafe {
                                        ptr::copy_nonoverlapping(
                                            ptr_buf.add(src_off),
                                            bgra.as_mut_ptr().add(y * row_bytes),
                                            row_bytes,
                                        );
                                    }
                                }
                            }
                        } else {
                            let abs_stride = stride as usize;
                            for y in 0..h {
                                let src_off = y * abs_stride;
                                if src_off + row_bytes <= len as usize {
                                    unsafe {
                                        ptr::copy_nonoverlapping(
                                            ptr_buf.add(src_off),
                                            bgra.as_mut_ptr().add(y * row_bytes),
                                            row_bytes,
                                        );
                                    }
                                }
                            }
                        }
                        unsafe {
                            let _ = buffer.Unlock();
                        }
                    }
                }

                // Ensure alpha is opaque (RGB32 alpha byte can be undefined).
                for px in bgra.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
                return Ok((bgra, metrics.visible_w, metrics.visible_h));
            }

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
        }

        Err(MediaError::Other(format!(
            "No video frame decoded at {timestamp_ms}ms"
        )))
    }

    fn copy_rows_to_top_down(dst: &mut [u8], scan0: *const u8, pitch: i32, w: usize, h: usize) {
        let row_bytes = w * 4;
        if scan0.is_null() {
            return;
        }
        unsafe {
            for y in 0..h {
                let src_row = if pitch >= 0 {
                    scan0.add(y * pitch as usize)
                } else {
                    scan0.offset((y as isize) * (pitch as isize))
                };
                ptr::copy_nonoverlapping(src_row, dst.as_mut_ptr().add(y * row_bytes), row_bytes);
            }
        }
    }

    pub fn decode_frame_bgra(
        mp4_path: &Path,
        timestamp_ms: u64,
    ) -> Result<(Vec<u8>, u32, u32), MediaError> {
        let (_guard, reader, mut metrics, _) = open_video_reader(mp4_path)?;
        read_frame_at_ms(&reader, &mut metrics, timestamp_ms)
    }

    pub fn decode_storyboard_bgra(
        mp4_path: &Path,
        columns: u32,
        thumb_width: u32,
        meta_duration_ms: u64,
    ) -> Result<(Vec<u8>, u32, u32), MediaError> {
        let (_guard, reader, mut metrics, mf_duration_ms) = open_video_reader(mp4_path)?;
        let duration_ms = if mf_duration_ms > 0 {
            mf_duration_ms
        } else {
            meta_duration_ms
        };
        let (tile_w, tile_h) = fit_aspect_even(metrics.visible_w, metrics.visible_h, thumb_width, true);
        let canvas_w = tile_w * columns;
        let mut canvas = vec![0u8; canvas_w as usize * tile_h as usize * 4];
        let mut last_tile: Option<Vec<u8>> = None;
        let mut decoded_any = false;

        for i in 0..columns {
            let ts_ms = if duration_ms > 0 {
                (duration_ms * (i as u64 * 2 + 1)) / (columns as u64 * 2)
            } else {
                0
            };
            let tile = match read_frame_at_ms(&reader, &mut metrics, ts_ms) {
                Ok((frame, fw, fh)) => {
                    decoded_any = true;
                    crate::video::processor::resize_bgra_bilinear(
                        &frame,
                        fw,
                        fh,
                        fw as usize * 4,
                        tile_w,
                        tile_h,
                    )?
                }
                Err(_) => match &last_tile {
                    Some(prev) => prev.clone(),
                    None => make_slate_gradient_bgra(tile_w, tile_h, i),
                },
            };
            blit_tile(&mut canvas, canvas_w, &tile, tile_w, tile_h, i * tile_w);
            last_tile = Some(tile);
        }

        if !decoded_any {
            return Err(MediaError::Other(
                "Could not decode any video frames for storyboard".into(),
            ));
        }

        Ok((canvas, canvas_w, tile_h))
    }

    pub fn encode_bgra_to_jpeg_wic(
        bgra: &[u8],
        width: u32,
        height: u32,
        out_path: &Path,
    ) -> Result<(), MediaError> {
        let _guard = MfGuardToken::new()?;
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| MediaError::Other(format!("CLSID_WICImagingFactory failed: {e}")))?;

        let stream = unsafe { factory.CreateStream() }
            .map_err(|e| MediaError::Other(format!("WIC CreateStream failed: {e}")))?;
        let out_hstr = HSTRING::from(out_path.as_os_str());
        unsafe {
            stream
                .InitializeFromFilename(&out_hstr, GENERIC_WRITE.0)
                .map_err(|e| MediaError::Other(format!("WIC InitializeFromFilename failed: {e}")))?;
        }

        let encoder = unsafe { factory.CreateEncoder(&GUID_ContainerFormatJpeg, ptr::null()) }
            .map_err(|e| MediaError::Other(format!("WIC CreateEncoder JPEG failed: {e}")))?;
        unsafe {
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .map_err(|e| MediaError::Other(format!("WIC encoder Initialize failed: {e}")))?;
        }

        let mut frame = None;
        unsafe {
            encoder
                .CreateNewFrame(&mut frame, ptr::null_mut())
                .map_err(|e| MediaError::Other(format!("WIC CreateNewFrame failed: {e}")))?;
        }
        let frame = frame.ok_or_else(|| MediaError::Other("WIC frame was null".into()))?;

        unsafe {
            frame
                .Initialize(None)
                .map_err(|e| MediaError::Other(format!("WIC frame Initialize failed: {e}")))?;
            frame
                .SetSize(width, height)
                .map_err(|e| MediaError::Other(format!("WIC SetSize failed: {e}")))?;
            let mut pixel_format = GUID_WICPixelFormat24bppBGR;
            frame
                .SetPixelFormat(&mut pixel_format)
                .map_err(|e| MediaError::Other(format!("WIC SetPixelFormat failed: {e}")))?;
        }

        // Convert BGRA32 -> DWORD-aligned packed BGR24 for universal WIC JPEG compatibility.
        let w = width as usize;
        let h = height as usize;
        let bgr_stride = (w * 3 + 3) & !3;
        let mut bgr = vec![0u8; bgr_stride * h];
        for y in 0..h {
            let src_row = &bgra[y * w * 4..(y + 1) * w * 4];
            let dst_row = &mut bgr[y * bgr_stride..y * bgr_stride + w * 3];
            for (dst_px, src_px) in dst_row
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src_row.as_chunks::<4>().0)
            {
                dst_px[0] = src_px[0];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[2];
            }
        }

        unsafe {
            frame
                .WritePixels(height, bgr_stride as u32, &bgr)
                .map_err(|e| MediaError::Other(format!("WIC WritePixels failed: {e}")))?;
            frame
                .Commit()
                .map_err(|e| MediaError::Other(format!("WIC frame Commit failed: {e}")))?;
            encoder
                .Commit()
                .map_err(|e| MediaError::Other(format!("WIC encoder Commit failed: {e}")))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{AudioTrack, ClipSlice};
    use crate::encode::{AudioCodec, SyntheticMediaEncoder};
    use crate::mux::build_mp4_bytes;
    use crate::ClipWindow;

    fn write_synthetic_mp4(path: &Path) {
        let mut enc = SyntheticMediaEncoder::new(640, 360, 30, 30);
        let (video_packets, audio_packets) = enc.generate_sequence(3_000, &[1]);
        let mut audio_track = AudioTrack::new(
            1,
            "Mixed Audio",
            enc.sample_rate(),
            enc.channels(),
            AudioCodec::Aac,
            enc.audio_specific_config().to_vec(),
        );
        audio_track.packets = audio_packets;
        let slice = ClipSlice {
            window: ClipWindow::new(3_000, 3_000, 0),
            actual_start_ms: 0,
            actual_end_ms: 3_000,
            width: enc.width(),
            height: enc.height(),
            sps: Some(enc.sps().to_vec()),
            pps: Some(enc.pps().to_vec()),
            video_packets,
            audio_tracks: vec![audio_track],
        };
        let bytes = build_mp4_bytes(&slice).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn generates_valid_jpeg_thumbnail_and_storyboard() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("sample.mp4");
        let thumb = dir.path().join("nested").join("thumb.jpg");
        let board = dir.path().join("nested").join("storyboard.jpg");
        write_synthetic_mp4(&mp4);

        let thumb_out = generate_thumbnail_jpeg(&mp4, &thumb, None, 320).unwrap();
        assert_eq!(thumb_out, thumb);
        let thumb_bytes = fs::read(&thumb).unwrap();
        assert!(
            thumb_bytes.len() > 3 && &thumb_bytes[0..3] == b"\xFF\xD8\xFF",
            "thumbnail must start with JPEG SOI+marker FF D8 FF"
        );

        let board_out = generate_storyboard_jpeg(&mp4, &board, 6, 160).unwrap();
        assert_eq!(board_out, board);
        let board_bytes = fs::read(&board).unwrap();
        assert!(
            board_bytes.len() > 3 && &board_bytes[0..3] == b"\xFF\xD8\xFF",
            "storyboard must start with JPEG SOI+marker FF D8 FF"
        );
    }

    #[cfg(windows)]
    #[test]
    fn wic_jpeg_handles_non_dword_aligned_width() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("odd_width.jpg");
        // 478 * 3 = 1434 (not divisible by 4) — catches unaligned WIC stride shear.
        let w = 478u32;
        let h = 270u32;
        let bgra = make_slate_gradient_bgra(w, h, 2);
        win::encode_bgra_to_jpeg_wic(&bgra, w, h, &out).unwrap();
        let bytes = fs::read(&out).unwrap();
        assert!(
            bytes.len() > 3 && &bytes[0..3] == b"\xFF\xD8\xFF",
            "non-aligned width JPEG must start with FF D8 FF"
        );
    }
}
