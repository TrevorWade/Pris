use crate::buffer::{ClipSlice, PacketRingBuffer, PinHandle};
use crate::{ClipWindow, MediaError};

/// A clip trigger waiting for post-roll frames to finish arriving.
/// Its `pin` guarantees the pre-roll GOP stays retained inside the ring buffer.
#[derive(Debug, Clone)]
pub struct PendingClip {
    pub id: u64,
    pub window: ClipWindow,
    pub pin: PinHandle,
    pub output_path: String,
    pub label: Option<String>,
    pub created_at_ms: u64,
}

/// A clip trigger whose window is complete (or early-flushed on stop) and ready for export.
#[derive(Debug, Clone)]
pub struct ReadyClip {
    pub id: u64,
    pub window: ClipWindow,
    pub output_path: String,
    pub label: Option<String>,
    pub actual_end_ms: u64,
    pub early_flushed: bool,
}

/// Coordinates immediate (`post_roll_ms == 0`), delayed (`post_roll_ms > 0`),
/// overlapping concurrent triggers, and early flush on stop/exit with automatic
/// ring-buffer read-cursor pinning.
#[derive(Debug, Default)]
pub struct ClipWindowManager {
    next_id: u64,
    pending: Vec<PendingClip>,
}

impl ClipWindowManager {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            pending: Vec::new(),
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_clips(&self) -> &[PendingClip] {
        &self.pending
    }

    /// Submit a clip trigger.
    ///
    /// - If `window.is_immediate()` (`post_roll_ms == 0`), extracts the slice immediately
    ///   without holding a pin and returns `Ok((id, Some((ready, slice))))`.
    /// - If `window.post_roll_ms > 0`, pins the pre-roll start timestamp in `buffer`,
    ///   queues the `PendingClip`, and returns `Ok((id, None))`.
    pub fn trigger(
        &mut self,
        buffer: &mut impl PacketRingBuffer,
        window: ClipWindow,
        output_path: impl Into<String>,
        label: Option<String>,
        current_pts_ms: u64,
    ) -> Result<(u64, Option<(ReadyClip, ClipSlice)>), MediaError> {
        let id = self.next_id;
        self.next_id += 1;
        let output_path = output_path.into();

        if window.is_immediate() || current_pts_ms >= window.end_ms() {
            let end_ms = window.end_ms().min(current_pts_ms.max(window.trigger_at_ms));
            let slice = buffer.extract_slice(window, Some(end_ms))?;
            let ready = ReadyClip {
                id,
                window,
                output_path,
                label,
                actual_end_ms: slice.actual_end_ms,
                early_flushed: false,
            };
            return Ok((id, Some((ready, slice))));
        }

        let pin = buffer.pin(window.start_ms());
        self.pending.push(PendingClip {
            id,
            window,
            pin,
            output_path,
            label,
            created_at_ms: current_pts_ms,
        });
        Ok((id, None))
    }

    /// Poll all pending clips against `current_pts_ms`. Any clip whose `window.end_ms() <= current_pts_ms`
    /// is extracted atomically and then unpinned, returning `(ReadyClip, ClipSlice)`.
    /// Overlapping pending clips remain safely pinned until their own windows finish.
    pub fn poll_and_extract(
        &mut self,
        buffer: &mut impl PacketRingBuffer,
        current_pts_ms: u64,
    ) -> Result<Vec<(ReadyClip, ClipSlice)>, MediaError> {
        let mut ready_out = Vec::new();
        let mut still_pending = Vec::with_capacity(self.pending.len());

        for pending in self.pending.drain(..) {
            if current_pts_ms >= pending.window.end_ms() {
                let slice_res = buffer.extract_slice(pending.window, Some(pending.window.end_ms()));
                // Always release the pin after attempting extraction so memory cannot leak.
                buffer.unpin(pending.pin);
                let slice = slice_res?;
                ready_out.push((
                    ReadyClip {
                        id: pending.id,
                        window: pending.window,
                        output_path: pending.output_path,
                        label: pending.label,
                        actual_end_ms: slice.actual_end_ms,
                        early_flushed: false,
                    },
                    slice,
                ));
            } else {
                still_pending.push(pending);
            }
        }

        self.pending = still_pending;
        Ok(ready_out)
    }

    /// Early-flush all pending clips when recording stops or the daemon exits.
    /// Each clip exports `[t - pre_roll, current_end_ms]` and releases its pin.
    pub fn flush_all(
        &mut self,
        buffer: &mut impl PacketRingBuffer,
        current_end_ms: u64,
    ) -> Result<Vec<(ReadyClip, ClipSlice)>, MediaError> {
        let mut flushed = Vec::with_capacity(self.pending.len());
        let pending_list: Vec<PendingClip> = std::mem::take(&mut self.pending);

        for pending in pending_list {
            let effective_end = current_end_ms.min(pending.window.end_ms());
            let slice_res = buffer.extract_slice(pending.window, Some(effective_end));
            buffer.unpin(pending.pin);
            let slice = slice_res?;
            flushed.push((
                ReadyClip {
                    id: pending.id,
                    window: pending.window,
                    output_path: pending.output_path,
                    label: pending.label,
                    actual_end_ms: slice.actual_end_ms,
                    early_flushed: current_end_ms < pending.window.end_ms(),
                },
                slice,
            ));
        }

        Ok(flushed)
    }
}
