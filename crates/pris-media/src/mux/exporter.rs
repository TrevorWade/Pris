use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::buffer::{ClipSlice, PacketRingBuffer};
use crate::mux::mp4_writer::{write_mp4, WriteSummary};
use crate::{ClipExporter, ClipWindow, MediaError};

/// Handle to a background MP4 export job started by `AsyncClipExporter`.
pub struct ExportJob {
    handle: Option<JoinHandle<Result<WriteSummary, MediaError>>>,
    output_path: String,
}

impl ExportJob {
    pub fn output_path(&self) -> &str {
        &self.output_path
    }

    pub fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .map(|h| h.is_finished())
            .unwrap_or(true)
    }

    /// Block until the background mux/write finishes and return its summary.
    pub fn join(mut self) -> Result<WriteSummary, MediaError> {
        let handle = self
            .handle
            .take()
            .ok_or_else(|| MediaError::Other("Export job already joined".to_string()))?;
        handle
            .join()
            .map_err(|_| MediaError::Other("Export worker thread panicked".to_string()))?
    }
}

/// Asynchronous multi-track MP4 exporter that muxes `ClipSlice` snapshots on
/// background worker threads so live capture/ring-buffer ingestion is never stalled.
#[derive(Debug, Default, Clone)]
pub struct AsyncClipExporter;

impl AsyncClipExporter {
    pub fn new() -> Self {
        Self
    }

    /// Spawn a background export of an already extracted `ClipSlice`.
    pub fn export_slice_async(
        &self,
        slice: ClipSlice,
        output_path: impl Into<String>,
    ) -> Result<ExportJob, MediaError> {
        let path_str = output_path.into();
        let path_for_thread = path_str.clone();
        let handle = thread::Builder::new()
            .name("pris-mp4-export".to_string())
            .spawn(move || write_mp4(&slice, &path_for_thread))
            .map_err(|e| MediaError::Other(format!("Failed to spawn MP4 export thread: {e}")))?;

        Ok(ExportJob {
            handle: Some(handle),
            output_path: path_str,
        })
    }

    /// Extract a slice from `buffer` while holding the caller's lock briefly, then
    /// mux and write the MP4 asynchronously on a background thread.
    pub fn export_from_buffer_async<B: PacketRingBuffer>(
        &self,
        buffer: &B,
        window: ClipWindow,
        end_override_ms: Option<u64>,
        output_path: impl Into<String>,
    ) -> Result<ExportJob, MediaError> {
        let slice = buffer.extract_slice(window, end_override_ms)?;
        self.export_slice_async(slice, output_path)
    }
}

/// Synchronous convenience helper extracting a `ClipWindow` slice from `buffer`
/// and writing a multi-track MP4 file.
pub fn export_from_buffer(
    buffer: &impl PacketRingBuffer,
    window: ClipWindow,
    end_override_ms: Option<u64>,
    output_path: impl AsRef<Path>,
) -> Result<WriteSummary, MediaError> {
    let slice = buffer.extract_slice(window, end_override_ms)?;
    write_mp4(&slice, output_path)
}

/// `crate::ClipExporter` adapter backed by a shared `Arc<Mutex<B>>` ring buffer.
pub struct RingBufferClipExporter<B: PacketRingBuffer + 'static> {
    buffer: Arc<Mutex<B>>,
    exporter: AsyncClipExporter,
}

impl<B: PacketRingBuffer + 'static> RingBufferClipExporter<B> {
    pub fn new(buffer: Arc<Mutex<B>>) -> Self {
        Self {
            buffer,
            exporter: AsyncClipExporter::new(),
        }
    }

    /// Start an asynchronous export (releasing the ring-buffer mutex immediately
    /// after extracting the GOP-aligned slice).
    pub fn export_async(
        &self,
        window: ClipWindow,
        end_override_ms: Option<u64>,
        output_path: impl Into<String>,
    ) -> Result<ExportJob, MediaError> {
        let slice = {
            let guard = self
                .buffer
                .lock()
                .map_err(|_| MediaError::Other("Ring buffer lock poisoned".to_string()))?;
            guard.extract_slice(window, end_override_ms)?
        };
        self.exporter.export_slice_async(slice, output_path)
    }
}

impl<B: PacketRingBuffer + 'static> ClipExporter for RingBufferClipExporter<B> {
    fn export(&self, window: ClipWindow, output_path: &str) -> Result<(), MediaError> {
        let job = self.export_async(window, None, output_path)?;
        let _ = job.join()?;
        Ok(())
    }
}
