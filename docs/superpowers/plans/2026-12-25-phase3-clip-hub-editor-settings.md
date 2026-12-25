# Phase 3 Implementation Plan — Clip Hub, In-App Editor & Full Settings

## Goal
Deliver the daily-driver Phase 3 experience in Pris:
1. **Clip Hub** (default landing view) organized by **Games → Videos → Date**, with search, sort, Grid/List views, real thumbnails, hover previews, Trash/Restore, and **Scan Folder** import.
2. **Non-Destructive Timeline & Multi-Track Audio Editor** streaming over localhost HTTP/1.1 with `206 Partial Content` byte ranges, storyboard filmstrip, draggable In/Out handles, Split-at-Playhead segment Keep/Cut, live synchronized multi-track audio mixer (Game + Mic gain/mute/solo via Web Audio `GainNode`), optional Mic Noise Gate, and non-destructive **Save Edited Copy**.
3. **Full Settings UI** covering Background & Auto-Capture, Clip Window & Video Quality, Audio Routing/Boost/Mic Noise Gate, and Per-Game Overrides (`preRollSec`, `postRollSec`, `captureMode`, `autoRecord`).

## Architecture & Parallel Tracks
- **Stage 0 (Sequential)**: Extend `pris-ipc` (`DaemonRuntimeInfo`, `PrisSettings` mic noise gate, Phase 3 DTOs) and regenerate TS bindings.
- **Track 3A (`pris-media`)**: Stateful `NoiseGate` in `audio/mixer.rs`, pure-Rust MP4 demuxer + non-destructive trimmer + `.m4a` track extractor + MF audio remix in `mux/editor.rs`, and WIC JPEG thumbnail/storyboard generator in `mux/thumbnail.rs`.
- **Track 3B (`pris-daemon`)**: SQLite CRUD/filtering/tags/overrides in `db.rs`, localhost range-streaming HTTP media server in `media_http.rs`, live mic noise gate + background thumbnailing in `recorder.rs`, per-game overrides in `state_machine.rs`, Phase 3 RPCs in `server.rs`, and `tests/phase3_library_editor.rs`.
- **Track 3C (`apps/desktop`)**: Typed IPC client + media URL helpers in `ipc/client.ts`, `ClipHub.tsx`, `ClipEditor.tsx`, `SettingsView.tsx`, updated sidebar app shell in `App.tsx`, and dark desktop styles in `styles.css`.

## Verification
- `cargo test --workspace -- --test-threads=1`
- `cargo clippy --workspace --all-targets`
- `cargo build -p pris-daemon`
- `npm.cmd --prefix apps/desktop run build`
- Relaunch `tauri dev` for live verification with Rocket League clips.
