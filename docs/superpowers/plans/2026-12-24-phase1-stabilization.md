# Phase 1 Stabilization Implementation Plan

**Goal:** Fix the root causes making live clips appear stuck on a single frame or move super slowly, eliminate silent error swallowing across capture/encode/mux/daemon/UI, make RPC/hotkey handling non-blocking, and clarify the Phase 1 Replay Buffer UX.

**Architecture:** Three strictly disjoint parallel tracks execute after Step 0 shared setup (`tracing` + `HighResTimerGuard` in `pris-media`, roadmap update in `PLAN.md`):
- **Track A (`pris-media/src/video/*`)**: WGC multithread protection, RAII frame close, error propagation, resize-recreate ordering; DXGI primary monitor lookup, cursor-only skip, `ACCESS_LOST` recovery, 4ms timeout; `CfrStabilizer` advance grace + `last_frame` update on early drop; `D3d11VideoProcessor` feature levels, multithread flag, matching `OutputFrame = 0`, warning logs on GPU fallback.
- **Track B (`pris-media/src/{encode,buffer,mux}/*`)**: Annex-B leading/trailing zero handling, `avc1` sample SPS/PPS/AUD stripping, High-profile `avcC` extension bytes; `MfVideoEncoder` D3D11 manager vs CPU buffer fix, `ICodecAPI` ordering & profile, `STREAM_CHANGE` retry + `BUFFERTOOSMALL` resize, input PTS queue & DTS preservation without `prev + 1` mangling, true IDR keyframe check; `MfAudioSession` drop order; `MmapRingBuffer` single-GOP eviction & Windows temp cleanup; `MemoryRingBuffer`/`MmapRingBuffer` max `actual_end_ms`; `mp4_writer` `avc1` stripping, signed v1 `ctts`, 64-bit `mdat` header, ~1s interleaved chunks; `inspector` `stts`, `avcc_valid`, and in-band SPS/PPS validation.
- **Track C (`pris-daemon/src/*`, `apps/desktop/*`)**: Live capture/scaler/encoder init inside `pris-live-recorder` thread with `HighResTimerGuard` and `CfrStabilizer` grace/cap; comprehensive error logging & 5s health logs; audio thread cleanup on video spawn error; poisoned-mutex guard; non-blocking `save_clip` export; `spawn_blocking` RPC dispatch in `server.rs`; debounced off-thread hotkey trigger + safe `daemon.json` removal; resilient logging + panic hook; async single-flight `ensure_daemon_running` with early-exit reporting; Replay Buffer UI copy, persisted pre/post-roll settings, and disconnect handling.

## Verification Checklist
1. `cargo test --workspace` (including moving-frame `MfVideoEncoder` + 1080p@60fps + real MP4 writer/inspector tests)
2. `cargo clippy --workspace --all-targets`
3. `npm.cmd run build` in `apps/desktop`
4. `cargo build -p pris-daemon`
5. Live 2-second desktop capture diagnostic test
6. Independent read-only diff review subagent
7. User manual check: start Replay Buffer, move windows/play game 10–15s, press `F8`, confirm smooth playback in WMP/VLC/browser.
