# Pris — Architecture & Implementation Plan

Clean-room design and build roadmap for **Pris**, a fully local, Rust-based, anti-cheat-safe Windows game recorder, instant-replay clipper, timeline editor, clip manager, and self-owned link sharer.

This plan is informed by static reverse engineering of Medal (`2651.4511.1`) documented in [medal-rea-evidence.md](docs/medal-rea-evidence.md). Every reference below distinguishes **observed Medal patterns** (from REA evidence) from **Pris design choices**.

---

## 1. Product Vision & Locked Design Principles

### What Pris Adopts from Observed Medal Patterns
- **Decoupled background daemon** communicating with the UI over localhost JSON-RPC WebSockets so recording stays alive when the UI is closed or minimized.
- **DAG media pipeline** separating capture sources, frame-rate stabilizers, processors/compositors, encoders, ring buffers, exporters, and muxers — with per-node FPS/drop telemetry.
- **Multi-backend circular ring buffers** (in-memory, mmap, and disk-backed) enabling instant replay export with configurable **pre-roll and post-roll windows** (`[t - pre_roll, t + post_roll]`) without stalling live encoding.
- **State-machine orchestration** with explicit target scoring, failure cooldowns, sleep/wake handling, session lock/unlock handling, low-disk-space protection, and dynamic GPU-overload preset downgrade.
- **Per-process audio capture** (Windows Application Loopback) so game audio, voice chat, and microphone can be captured as isolated tracks and mixed non-destructively in the editor.
- **Playable clip link sharing** where pasting a link into Discord renders an inline playable video embed and opening it in a browser launches a clean player page.

### Locked Architectural Choices for Pris
| Area | Observed Medal Implementation | Locked Pris Design |
| --- | --- | --- |
| **Language & Runtime** | Multi-runtime split: desktop shell + .NET Framework 4.6.2 recorder + C++ media DLL + Rust overlay binary | **Unified Rust Cargo workspace** for all engine, daemon, tracker, overlay, and sharing crates, paired with a **Tauri v2 + React + TypeScript** desktop UI shell (`apps/desktop`) for mature `<video>` scrubbing and timeline editing inside WebView2. |
| **Anti-Cheat Safety** | Ships DLL injector (`inject-helper64-v2.exe`), `medal-hook64-v2.dll`, Vulkan/OpenXR layers, and `medal-steam-hooks64.dll` | **Zero-injection capture only**: strictly **Windows Graphics Capture (WGC)** and **DXGI Desktop Duplication** (plus `WindowCapture` / `ScreenCapture` fallbacks). No DLL injection, no `SetWindowsHookEx` capture hooks, and no Vulkan/OpenXR layer hooks. |
| **Game Definitions** | Opaque high-entropy DB (`MedalGameInfo.db`, inferred encrypted SQLite) | **Plain, extensible JSON + SQLite** game definitions under `data/games/` — inspectable, editable, and easy to test. |
| **Privacy & Locality** | Tightly coupled cloud APIs, ad webviews, remote feature flags, and telemetry | **Fully local core**: zero central Pris backend, zero mandatory accounts, zero ads, and zero telemetry gates. All clips, metadata, and editing stay on the user's machine. |
| **Link Sharing** | Proprietary cloud CDN links that embed in Discord and play in browser | **Self-owned link sharing (`pris-share`)**: preserves Discord inline embeds (`og:video`) and browser playback via opt-in local-first providers — prioritizing **`S3StaticProvider`** (BYO Cloudflare R2 / S3-compatible static hosting for 24/7 always-on links), plus **`LocalTunnelProvider`** (embedded `axum` server + `cloudflared` / Tailscale Funnel) and **`DiscordClipboardExport`**. |
| **Hardware Control** | Keyboard hotkeys only (no native Stream Deck plugin observed) | **Native Stream Deck integration (`plugins/stream-deck`)**: Elgato Stream Deck SDK v2 plugin connecting directly to `pris-daemon`'s authenticated localhost JSON-RPC 2.0 WebSocket for one-tap clipping, bookmarks, FSR toggle, mic mute/gain dials, share-last-clip, and live status icons — plus thin `pris-daemon` CLI subcommands. |
| **Packaging** | Unpacked binaries signed after bundle hashing; extractable payload flagged by REA exposure audit | **Single native Rust + Tauri v2 distribution** (MSI/NSIS installer) with clean code signing applied to executables prior to installer bundling. |

---

## 2. Target Architecture & Repository Layout

```mermaid
flowchart LR
    subgraph UI["pris-ui (apps/desktop - Tauri v2)"]
        Gallery["Clip Library & Hover Previews"]
        Editor["Non-Destructive Timeline Editor"]
        Settings["Capture, Audio, Hotkey & Share Settings"]
    end

    subgraph Daemon["pris-daemon (crates/pris-daemon)"]
        IPC["JSON-RPC 2.0 WS Server (127.0.0.1 + token)"]
        SM["State Machine (Idle / SelectTarget / Attempt / Recording)"]
        DB["SQLite Store (rusqlite - WAL mode)"]
        PluginAPI["Optional Local HTTP Game Event API (axum)"]
    end

    subgraph Media["pris-media (crates/pris-media)"]
        VCap["VideoSource (WGC / DXGI DD / Window / Screen)"]
        ACap["AudioSource (WASAPI Device + Process Loopback)"]
        Proc["D3D11 Compositor / Scaler / CFR Stabilizer"]
        Enc["Encoder (NVENC / AMF / QSV / x264)"]
        Buf["RingBuffer (RAM / mmap / Disk)"]
        Mux["Muxer & ClipExporter (Multi-track MP4 / MKV)"]
        VCap --> Proc --> Enc --> Buf --> Mux
        ACap --> Enc
    end

    subgraph Tracker["pris-tracker (crates/pris-tracker)"]
        Scan["Process & Window Scanner"]
        Match["Game Matcher & Blocklist"]
        Guard["Elevation / Hybrid-GPU / FSO Detector"]
        Events["Log Watcher & GSI Listeners"]
    end

    subgraph Overlay["pris-overlay (crates/pris-overlay)"]
        HUD["Click-Through D3D11/DirectWrite Overlay"]
    end

    subgraph Share["pris-share (crates/pris-share)"]
        Transcode["Share Profile Transcoder (H.264 +faststart)"]
        Server["Embedded axum Server (206 Range + og:video)"]
        Providers["BYO R2-S3 (Primary) / Local Tunnel / Discord Export"]
        Transcode --> Server
        Transcode --> Providers
    end

    StreamDeck["Stream Deck Plugin (plugins/stream-deck)"]
    External["Discord Inline Embed (og:video) & Browser Player"]

    UI <--> IPC
    StreamDeck <--> IPC
    IPC <--> SM
    SM <--> DB
    SM --> Media
    Tracker --> SM
    SM --> Overlay
    SM --> Share
    PluginAPI --> SM
    Server --> External
    Providers --> External
```

### Planned Repository Layout (`c:\apps\Pris`)
```text
c:\apps\Pris\
├── Cargo.toml                  # Rust workspace manifest
├── apps\
│   └── desktop\                # Tauri v2 + React + TypeScript desktop UI (pris-ui)
├── crates\
│   ├── pris-ipc\               # Shared JSON-RPC 2.0 types, WS framing (tokio-tungstenite), auth token helpers
│   ├── pris-media\             # DAG media pipeline (windows crate WGC/DXGI/D3D11/WASAPI + FFmpeg bindings)
│   ├── pris-tracker\           # Process/window scanner, game matcher, blocklist, GPU/FSO/elevation checks
│   ├── pris-overlay\           # Lightweight native click-through D3D11 + DirectWrite overlay
│   ├── pris-share\             # Self-owned link sharing (axum, faststart transcode, BYO R2/S3, tunnel, clipboard export)
│   └── pris-daemon\            # Background service, state machine, rusqlite store, hotkeys, CLI
├── plugins\
│   └── stream-deck\            # Elgato Stream Deck SDK v2 plugin (com.pris.recorder.sdPlugin)
├── data\
│   └── games\                  # Plain JSON game definitions & blocklist rules
├── docs\
│   └── medal-rea-evidence.md   # REA static analysis ledger for Medal
└── PLAN.md                     # This document
```

### Core Rust Crate Stack
- **Windows APIs (`windows` crate)**: `Windows.Graphics.Capture`, `DXGI` Desktop Duplication, `Direct3D 11`, `DirectWrite`, `WASAPI` + Application Loopback (`PROCESS_LOOPBACK_MODE`), global hotkeys, session lock/unlock & power notifications.
- **Async Runtime & IPC**: `tokio`, `tokio-tungstenite` (WebSocket JSON-RPC 2.0), `axum` (local share HTTP server & opt-in game-event API), `serde` / `serde_json`.
- **Media Encoding & Muxing**: Hardware-first D3D11 encode (`NVENC`, `AMF`, `QSV`) + FFmpeg bindings (`ffmpeg-next` or bundled CLI/libav) for muxing, remuxing, `-movflags +faststart` share exports, thumbnails, storyboards, and software `x264` fallback.
- **Storage**: `rusqlite` (bundled SQLite, WAL mode, versioned SQL migrations) — zero encryption overhead, plain inspectable schema.
- **Sharing HTTP / Cloud**: `axum` + `tower-http` (byte-range streaming, strict slug routing), `reqwest` + AWS SigV4 signing for BYO Cloudflare R2 / S3-compatible buckets.

---

## 3. Core Subsystems & Contracts

### 3.1 Recording State Machine (`pris-daemon`)
Explicit async event-driven state machine modeled after the resilience patterns observed in Medal's `SelectTargetState` → `AttemptRecordingState` → `RecordingState`:

- **`Idle / SelectTarget`**: Evaluates active windows via `TargetScore` (focused fullscreen/borderless game > known game process > user-pinned target > desktop fallback if enabled). Ignores blocklisted executables and targets currently in failure cooldown.
- **`AttemptRecording`**: Runs pre-flight checks before allocating encoder/buffers:
  - Target process/window is still alive and visible.
  - **Elevation check**: if the target runs elevated and Pris does not, surface an actionable prompt rather than failing silently.
  - **WGC compatibility guards**: detect OpenGL surfaces or disabled Fullscreen Optimizations (FSO) and automatically fall back to DXGI Desktop Duplication or `WindowCapture`.
  - **Hybrid GPU adapter check**: verify capture adapter LUID matches the encoder device adapter (surface guidance on iGPU/dGPU laptops without silently mutating global registry keys unless the user opts in).
- **`Recording`**: Manages live DAG pipeline, handles hotkeys/auto-clip triggers, monitors node FPS & encoder pressure, and performs:
  - **Hot-reconfiguration**: reinitialize audio devices, noise gate, or capture target in-place where supported; perform clean pipeline restart only when codec, resolution, encoder preset, or ring-buffer duration changes.
  - **GPU-overload downgrade**: if encode latency spikes or dropped frames exceed threshold, step down one encoder preset tier and notify the UI/overlay.
  - **OS lifecycle guards**: pause/disable cleanly on Windows session lock, restart cleanly after sleep/wake, pause new writes on low disk space with alert.
  - **Cooldowns & Pending Windows**: enforce configurable clip-save and bookmark cooldown windows to prevent duplicate spam, while allowing overlapping **pending post-roll exports** to finish capturing `[t - pre_roll, t + post_roll]` concurrently. On game exit or manual stop, flush any pending post-roll clips immediately up to the current frame so triggers are never lost.
- **`Cooldown / Recovery`**: On fatal pipeline or GPU device-lost error, records failure reason per target + capture mode, falls back to the next viable anti-cheat-safe capture mode if available, and avoids tight retry loops.

### 3.2 Media Pipeline DAG (`pris-media`)
Each pipeline node implements a minimal Rust trait exposing `id()`, `name()`, `start()`, `stop()`, and `stats()` (input FPS, output FPS, dropped frames/samples, queue depth):

- `VideoSource`: `WgcCapture`, `DxgiDupCapture`, `WindowCapture`, `ScreenCapture` *(anti-cheat safe only; no injected or hooked texture sources)*.
- `AudioSource`: `WasapiDeviceSource` (mic, default output) and `WasapiProcessLoopbackSource` (per-PID isolated game/app audio with active-session enumeration).
- `VideoProcessor`: D3D11 zero-copy rescale, color-space conversion (`NV12`/`P010`), optional webcam/HUD composition.
- `FrameStabilizer`: CFR timestamp smoothing and duplicate-frame accounting.
- `AudioMixer`: per-track gain, noise gate, optional voice suppression, plus raw multi-track passthrough for editor mixing.
- `Encoder`: hardware-first (`NVENC`, `AMF`, `QSV` via D3D11 textures) with software fallback (`libx264` / FFmpeg).
- `RingBuffer`: circular GOP-aligned packet buffer with three selectable backends — `MemoryBuffer` (RAM), `MmapBuffer` (memory-mapped temp file), and `DiskBuffer` (segmented files) — exposing `export(range)` without pausing live ingestion. Supports **pre-roll + post-roll trigger windows** (`t - pre_roll_sec` to `t + post_roll_sec`): when `post_roll_sec > 0`, a read cursor/pin keeps the pre-roll GOP from being evicted while live capture continues until `t + post_roll_sec` (buffer sizing enforces `capacity >= max_pre_roll + max_post_roll + GOP margin`, or falls back to pinning/spilling segments), supporting multiple overlapping triggers.
- `ClipExporter` & `SessionWriter`: non-blocking FFmpeg remux/export into MP4/MKV with embedded multi-track audio and JSON sidecar metadata.

### 3.3 IPC Protocol (`pris-ipc`)
- Transport: **JSON-RPC 2.0 over WebSocket**, bound strictly to `127.0.0.1` on an ephemeral or configured port.
- Auth: per-session random bearer token written to a user-scoped runtime file (`%LOCALAPPDATA%\Pris\daemon.json`) and validated on WS handshake.
- Core RPC namespaces:
  - `daemon.*`: `status`, `version`, `shutdown`, `restart`, `health`
  - `recorder.*`: `start`, `stop`, `setTarget`, `saveClip` *(accepts optional `{ preRollSec, postRollSec, label }` overrides)*, `addBookmark`, `toggleSessionRecording`, `getStats`
  - `audio.*`: `listDevices`, `listProcessSessions`, `setTrackGain`, `setMicMute`, `testMic`
  - `overlay.*`: `getState`, `setVisible`
  - `settings.*`: `get`, `update`, `updateGameOverride` *(includes global/per-game/per-hotkey `preRollSec` and `postRollSec`)*
  - `library.*`: `listClips`, `getClip`, `updateClip`, `deleteClip`, `restoreClip`, `importFile`, `trimClip`, `generateThumbnail`, `generateStoryboard`
  - `share.*`: `publish`, `revoke`, `list`, `getStatus`, `configureProvider`, `exportForDiscord`
  - `events.*` (notifications): `stateChanged`, `clipPending` *(post-roll countdown)*, `clipSaved`, `bookmarkAdded`, `sharePublished`, `shareRevoked`, `micMuteChanged`, `diskLow`, `gpuOverload`, `targetDetected`, `pipelineStats`
- **External Controller Consumers**: Both `pris-ui` and the Stream Deck plugin (`plugins/stream-deck`) authenticate via `%LOCALAPPDATA%\Pris\daemon.json` and share the same RPC contract; `pris-daemon` also provides thin CLI subcommands (`clip`, `bookmark`, `toggle-session`, `toggle-mic`, `share-last`) for generic hotkey launchers.

### 3.4 Local Library Schema (SQLite)
Stored unencrypted at `%LOCALAPPDATA%\Pris\pris.db` (WAL mode, versioned migrations):
- `clips`: `id`, `title`, `file_path`, `game_id`, `session_id`, `duration_ms`, `trigger_at_ms`, `pre_roll_ms`, `post_roll_ms`, `created_at`, `width`, `height`, `fps`, `codec`, `size_bytes`, `thumbnail_path`, `storyboard_path`, `audio_tracks_json`, `deleted_at`
- `sessions`: `id`, `file_path`, `game_id`, `started_at`, `ended_at`, `duration_ms`, `size_bytes`
- `bookmarks`: `id`, `session_id`, `clip_id`, `timestamp_ms`, `label`, `source` (`manual` | `auto`), `metadata_json`
- `shares`: `id`, `clip_id`, `slug`, `provider`, `public_url`, `share_file_path`, `created_at`, `expires_at`, `revoked_at`
- `tags` / `clip_tags`: user and auto-generated tags
- `collections` / `collection_clips`: manual albums/playlists
- `games`: cached definitions synced from `data/games/*.json` (executable match rules, capture overrides, auto-clip flags)
- `settings`: global and per-game key-value JSON configs
- `kv`: runtime metadata (last folder, migration state, UI preferences)

### 3.5 Clip Link Sharing & Discord/Browser Playback (`pris-share`)
Keeps Medal's "copy link → plays inline in Discord or opens in browser" experience **without any central Pris server, accounts, or cloud lock-in**.

#### Discord Inline Embed & Browser Player Contract
- **Landing & Embed Page (`/c/<slug>`)**: Serves lightweight HTML with OpenGraph metadata so Discord crawlers render an inline playable video card and browsers display a clean player page:
  - `og:type="video.other"`
  - `og:title` (clip title + game name)
  - `og:url` (`https://<host>/c/<slug>`)
  - `og:image` (`https://<host>/c/<slug>/thumb.jpg`)
  - `og:video` and `og:video:secure_url` (`https://<host>/c/<slug>/video.mp4`)
  - `og:video:type="video/mp4"`, `og:video:width`, `og:video:height`
  - Plus a standalone HTML5 `<video controls playsinline preload="metadata">` player with clip title, game badge, duration, and download link.
- **Share-Ready MP4 Profile**:
  - H.264 (`yuv420p`, Main/High profile) + stereo AAC (downmixed from multi-track clip audio so Discord/browsers play all tracks).
  - Remuxed/transcoded with `-movflags +faststart` so the MOOV atom sits at the start of the file for instant playback.
  - Configurable target size cap (default `<=25–50 MB`) so Discord embeds load reliably and quickly.
  - Served with `Accept-Ranges: bytes` and HTTP `206 Partial Content` support for smooth seeking.

#### `ShareProvider` Trait (3 Local-First Backends)
All providers sit behind one async Rust trait (`publish`, `revoke`, `health_check`):

1. **`S3StaticProvider` *(Primary — Phase 5 priority; BYO Cloudflare R2 / S3-compatible bucket)***:
   - Uploads static `c/<slug>/index.html`, `c/<slug>/video.mp4`, and `c/<slug>/thumb.jpg` directly from Rust using SigV4-signed HTTPS requests to a user-owned R2/S3 bucket (with optional custom domain).
   - **Benefit**: 24/7 always-on Discord inline embeds and browser playback even when your PC is off, zero egress fees on R2, and still zero central Pris server.
2. **`LocalTunnelProvider`** *(Secondary — zero accounts, zero cloud storage)*:
   - Runs an embedded Rust `axum` HTTP server bound strictly to `127.0.0.1`, serving **only** explicitly published clip slugs (`/c/<slug>`, `/c/<slug>/video.mp4`, `/c/<slug>/thumb.jpg`).
   - Exposes it over HTTPS via a managed tunnel adapter (`cloudflared` Quick Tunnel / Named Tunnel, **Tailscale Funnel**, or a user-configured reverse proxy).
   - **Trade-off**: Instant publishing, zero cloud storage, instant revoke — link remains live while your PC and Pris are online.
3. **`DiscordClipboardExport`** *(Direct upload fallback)*:
   - One-click remux/transcode targeting Discord's direct upload limit (10 MB default, user-configurable) and copies the ready-to-paste MP4 file straight to the Windows clipboard.

#### Security & Privacy Guarantees
- **Strictly opt-in per clip**: nothing is ever served or uploaded unless the user explicitly clicks Share.
- **128-bit random URL slugs** (base62/hex CSPRNG) — unguessable, with zero directory listing and zero access to unpublished files or path traversal outside the share cache directory.
- **Lifecycle controls**: optional expiration TTL (`1h`, `24h`, `7d`, `never`) and one-click revoke (removes route immediately on `LocalTunnelProvider`, deletes bucket objects on `S3StaticProvider`).

### 3.6 Stream Deck Integration (`plugins/stream-deck`)
Provides native hardware control over Pris via an official **Elgato Stream Deck SDK v2** plugin (`com.pris.recorder.sdPlugin`) without duplicating any recording logic:

- **Bridge Architecture**: Connects to the Stream Deck desktop app's local WebSocket and to `pris-daemon`'s existing authenticated `127.0.0.1` JSON-RPC 2.0 WebSocket (discovering port + token from `%LOCALAPPDATA%\Pris\daemon.json` with automatic reconnect when the daemon restarts).
- **Supported Actions (Keys & Stream Deck+ Dials)**:
  - **Save Clip** (`recorder.saveClip`) — uses configured pre-roll/post-roll window (overridable per button), shows pending post-roll countdown via `events.clipPending`, and flashes confirmation feedback (`showOk`) or cooldown/disk-low alert (`showAlert`).
  - **Save & Share Last Clip** (`recorder.saveClip` → wait for any post-roll export → `share.publish` via active provider, default `S3StaticProvider`) — copies the ready Discord/browser URL to the clipboard.
  - **Toggle Full-Session Recording** (`recorder.toggleSessionRecording`) — live red/idle state icon updated from `events.stateChanged`.
  - **Add Bookmark** (`recorder.addBookmark`) — marks the current timestamp during active session recording.
  - **Mic Mute Toggle & Audio Gain Dial** (`audio.setMicMute`, `audio.setTrackGain`) — live muted state on keys and encoder dial control for mic/game/voice track volume on Stream Deck+.
  - **Toggle Overlay / Switch Target** (`overlay.setVisible`, `recorder.setTarget`) — show/hide the click-through overlay or cycle pinned capture target.
  - **Live Status Tile** — displays recording state, active game, capture mode, and live FPS/drop status from `events.pipelineStats`.
- **Property Inspector**: Lightweight configuration view for per-button options (e.g., bookmark label, audio track selector, `preRollSec` / `postRollSec` window overrides, share provider override).
- **CLI Fallback**: `pris-daemon` subcommands (`clip [--pre <s>] [--post <s>]`, `bookmark`, `toggle-session`, `toggle-mic`, `share-last`) allow immediate triggering from Stream Deck's built-in "System → Open" or other macro pads prior to plugin installation.

---

## 4. Phased Implementation Roadmap

> **Phase Sign-Off Protocol**: At the end of every phase, I will run all **Automated Checks (Agent)** and report pass/fail results with exact command output, then hand you that phase's **Manual Checks (You)** checklist for anything requiring live games, real hardware, OS permissions, or visual/audio judgment. Once both gates pass, I will complete that phase's **Git Checkpoint** — committing all verified changes and pushing to `origin` (`https://github.com/TrevorWade/Pris.git`, branch `main`) before advancing to the next phase.
>
> **Next-Phase Swarm Notice**: At the end of every phase's Git Checkpoint, I will explicitly tell you whether the *next* phase is **Swarm Recommended** (and list its suggested parallel tracks) so you can kick off that phase with a swarm (`/teamwork` or `/swarm`) if desired.

### Execution Order (Updated for Daily-Driver Clip Workflow)
To reach the core hands-off clipping and sharing loop fastest, phases execute in this order:
1. **Stabilize Phase 1** (fix live capture/encode/MP4 bugs, diagnostics, non-blocking RPC/hotkey, replay UX clarity)
2. **Phase 2** (Auto-buffering on game detection + toggleable Launch on Windows Startup + System Tray)
3. **Phase 3** (Clip Hub organized by game/videos/date, in-app playback, timeline & multi-track audio editor, editable settings)
4. **Phase 5** (Discord & browser link sharing — pulled ahead of Phases 4 & 6 since `F8` Stream Deck macro covers clipping for now)
5. **Phase 4** (Full-Session Recording, Bookmarks & Native Click-Through Overlay)
6. **Phase 6** (Native Elgato Stream Deck SDK v2 Plugin & Opt-In Game Events)
7. **Phase 7** (Hardening & Packaging)

### Phase 0 — Rust Workspace & Foundation
- **Execution Mode**: `Single Agent` — sequential workspace bootstrap, shared `Cargo.toml`, `pris-ipc` schema, and SQLite migrations must settle before parallel work begins.
- Initialize Cargo workspace (`crates/pris-ipc`, `crates/pris-media`, `crates/pris-tracker`, `crates/pris-overlay`, `crates/pris-share`, `crates/pris-daemon`) and **Tauri v2 + React + TypeScript** app (`apps/desktop`).
- Verify Windows Rust toolchain (`rustup`, MSVC build tools) and FFmpeg build/linkage strategy.
- Define `pris-ipc` JSON-RPC message schemas with generated TypeScript bindings for `apps/desktop` and `plugins/stream-deck`.
- Add structured logging (`tracing` + rolling file appender), config loader, and `rusqlite` migrations (including `shares` table).
- Seed initial `data/games/` JSON definitions and blocklist schema.
- **Automated Checks (Agent)**:
  - `cargo check --workspace`, `cargo clippy --workspace --all-targets`, and `cargo test --workspace` pass.
  - `apps/desktop`: `npm run build` and TypeScript type-check pass against generated `pris-ipc` bindings.
  - Integration smoke test boots `pris-daemon`, verifies `%LOCALAPPDATA%\Pris\daemon.json` creation, runs SQLite migrations against a fresh temp DB (verifying `shares` & `clips` columns), connects over WS with the bearer token to call `daemon.version`, rejects an unauthenticated WS client, and exits cleanly.
  - Validate all JSON files under `data/games/` against the game-definition schema.
- **Manual Checks (You)**:
  - Confirm `apps/desktop` opens as a blank/shell window cleanly on your monitor with normal DPI scaling and no antivirus/SmartScreen warnings.
  - Confirm your preferred FFmpeg/GPU hardware toolchain expectations (NVIDIA/AMD/Intel GPU model for Phase 1 encoder defaults).
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no build artifacts, local DBs, logs, secrets, or local-only `docs/medal-rea-evidence.md` staged), commit with `phase-0: scaffold Rust workspace, Tauri v2 shell, IPC schemas, and DB migrations`, and push to `origin main`.

### Phase 1 — MVP Rust Capture & Instant Replay
- **Execution Mode**: `Swarm Recommended (3 parallel tracks)` — (1) WGC/DXGI video capture + D3D11 NV12 scaler, (2) WASAPI device + per-process loopback audio, (3) GOP-aligned ring buffers + pre/post-roll `ClipExporter`; coordinator wires encoder, hotkeys, and `ffprobe` verification.
- Implement `WgcCapture` and `DxgiDupCapture` video sources + D3D11 NV12 scaler/CFR stabilizer using the `windows` crate.
- Implement `WasapiDeviceSource` (mic + default output) and `WasapiProcessLoopbackSource` (per-PID game audio).
- Implement hardware H.264/HEVC encoding (`NVENC`/`AMF`/`QSV`) with `libx264` CPU fallback.
- Implement GOP-aligned `MemoryBuffer` and `MmapBuffer` ring buffers with async `ClipExporter` to MP4 (multi-track audio), supporting configurable **pre-roll and post-roll windows** (`[t - pre_roll_sec, t + post_roll_sec]`), pinned read cursors for overlapping triggers, and early-flush on stop/exit.
- Wire global hotkey in `pris-daemon` to trigger clip capture with configurable `preRollSec` / `postRollSec` (default e.g. `30s` behind / `0s` after, adjustable to any `X` before and `Y` after), emitting `clipPending` during post-roll countdown, sound feedback, and SQLite record insertion.
- **Automated Checks (Agent)**:
  - Unit tests cover ring-buffer wrap-around, GOP alignment, `post_roll = 0` immediate export, `post_roll > 0` delayed export, overlapping pending triggers, and early-flush on stop/exit.
  - Synthetic pipeline test encodes generated D3D11/test frames + sine audio into a multi-track MP4, then validates with `ffprobe`: container validity, expected duration (`pre + post` ±1 GOP), codec/pixel format, separate audio streams, and A/V sync offset within ±40 ms.
  - Verify SQLite inserts `clips` rows with `trigger_at_ms`, `pre_roll_ms`, and `post_roll_ms`, and emits `events.clipPending` → `events.clipSaved`.
- **Manual Checks (You)**:
  - Record a live 60 fps fullscreen and borderless game for 10+ minutes using WGC (confirm no anti-cheat warning or game hitching).
  - Press your clip hotkey with `post_roll = 0` (instant) and e.g. `pre = 15s, post = 10s` (delayed), plus press it twice in a row to confirm overlapping clips both save cleanly.
  - Play back saved MP4s: verify visual smoothness, isolated game vs. mic vs. voice audio tracks, lip/hit-sound A/V sync, and low CPU/GPU overhead in Task Manager (<5% CPU target).
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no test MP4 recordings, temp buffers, local DBs, or secrets staged), commit with `phase-1: implement WGC/DXGI capture, WASAPI loopback, ring buffer, and pre/post-roll clip export`, and push to `origin main`.

### Phase 2 — State Machine, Game Detection, Startup/Tray & Resilience
- **Execution Mode**: `Swarm Recommended (3 parallel tracks)` — (1) `pris-tracker` matchers/blocklist/game loader, (2) `pris-daemon` state machine & hot-reconfig, (3) Windows OS guards (OpenGL/FSO, hybrid-GPU LUID, elevation, sleep/lock, low disk) + **Startup/Tray lifecycle**.
- Add **Launch on Windows Startup** (toggleable setting in UI/daemon) and **System Tray background running** (minimize/close to tray, single-instance guard, tray status indicator & quick actions).
- Implement `SelectTarget` → `AttemptRecording` → `Recording` → `Cooldown` state machine with `TargetScore` ranking.
- Auto-detect running games and buffer silently in memory/disk without saving full sessions — only exporting when the user triggers a clip (`F8` / Stream Deck macro).
- Implement `pris-tracker` multi-strategy matchers (process name, window class, fuzzy caption, UWP package ID) and blocklist.
- Add OpenGL/FSO compatibility fallback to DXGI DD, hybrid-GPU LUID check, elevated-target detection, sleep/wake & session lock hooks, low-disk-space guard, GPU-overload preset downgrade, clip/bookmark cooldowns, and hot-reconfiguration.
- **Automated Checks (Agent)**:
  - Unit tests cover every state transition, `TargetScore` tie-breaking, blocklist filtering, failure cooldown backoff, and clip/bookmark cooldown rejection.
  - Matcher fixture tests validate process/class/fuzzy-caption/UWP rules against mock window lists.
  - Simulated fault tests verify graceful handling of low-disk-space events, GPU-overload preset downgrade signal, fake sleep/wake + lock/unlock events, and in-place audio config hot-reload without restarting the mock video node.
- **Manual Checks (You)**:
  - Launch, Alt-Tab, and close two different real games and confirm Pris switches targets automatically and ignores blocklisted apps.
  - Unplug/switch your default headset or mic mid-recording and confirm recording continues cleanly without crashing or desyncing.
  - Test an elevated app (if applicable) to confirm you get a clear prompt instead of silent failure, and test Windows `Win+L` lock/unlock recovery.
  - Verify OpenGL or FSO-disabled game fallback (if you play any) captures properly via DXGI DD.
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no local logs, DBs, or secrets staged), commit with `phase-2: add recording state machine, game tracker, and Windows resilience guards`, and push to `origin main`.

### Phase 3 — Tauri v2 Desktop UI, Library & Timeline Editor
- **Execution Mode**: `Swarm Recommended (3 parallel tracks)` — (1) Clip gallery/filters/thumbnails/storyboards, (2) Non-destructive timeline editor & multi-track FFmpeg export, (3) Settings UI (capture, encoder, global/per-game/per-hotkey `preRollSec`/`postRollSec`, audio, hotkeys).
- Build `apps/desktop` connected to `pris-daemon` over authenticated WS JSON-RPC.
- Implement clip library gallery (grid/list, game/tag/date filters, search, hover previews, generated thumbnails & storyboard scrubbers).
- Build non-destructive timeline editor (trim, split, audio-track mute/gain mixing, preview playback, FFmpeg export to MP4).
- Build settings UI (capture mode, codec/bitrate/FPS/resolution, buffer length & storage backend, **pre-roll / post-roll clip duration** globally, per game, and per hotkey, per-game overrides, audio device & per-process routing, hotkeys).
- **Side note — Mic Noise Suppression**: Add optional built-in local voice suppression (e.g., RNNoise / noise gate) on the mic track — since Discord doesn't expose its Krisp-processed mic output as a separate Windows audio device — plus selecting any virtual/processed mic device in Settings.
- **Automated Checks (Agent)**:
  - `npm run build`, TypeScript check, ESLint, and UI component tests pass (`vitest` / React Testing Library).
  - Daemon integration test verifies `library.trimClip`, `generateThumbnail`, and `generateStoryboard` produce valid outputs with `ffprobe` while leaving the source MP4 hash unchanged (non-destructive).
  - Test `settings.update` / `settings.updateGameOverride` round-trip persistence for global, per-game, and per-hotkey `preRollSec` / `postRollSec`.
- **Manual Checks (You)**:
  - Walk through gallery browsing, search/filters, hover previews, and storyboard scrubbing for responsiveness and layout polish.
  - Open a real multi-track clip in the timeline editor, trim/split it, mute/adjust individual audio tracks (e.g. lower mic, boost game), export it, and confirm playback matches the editor preview.
  - Verify changing `preRollSec` / `postRollSec` and audio/hotkey settings in the UI persists across app restarts.
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no `node_modules/`, `dist/`, sample MP4s, or secrets staged), commit with `phase-3: build Tauri v2 desktop UI, clip library, timeline editor, and settings`, and push to `origin main`.

### Phase 4 — Full-Session Recording, Bookmarks & Native Overlay
- **Execution Mode**: `Swarm Recommended (2 parallel tracks)` — (1) `SessionWriter` + FSR bookmarks (`pris-media`/`pris-daemon`), (2) Native click-through D3D11/DirectWrite overlay (`crates/pris-overlay`) + audio/toast alerts.
- Add `SessionWriter` (`FullSessionOutput`) supporting continuous disk recording and `saveClip` → timestamp bookmark insertion while in FSR mode.
- Build `pris-overlay` as a lightweight click-through D3D11 + DirectWrite transparent overlay for recording indicator pill, clip-saved toast, low-disk warning, and optional status HUD.
- Add configurable audio alerts and Windows toast fallback.
- **Automated Checks (Agent)**:
  - Automated test runs `SessionWriter` on synthetic media, injects manual/auto bookmarks, verifies continuous playable MP4 output with `ffprobe`, and confirms bookmark rows in SQLite align with video timestamps.
  - Overlay process smoke test launches `pris-overlay`, verifies `WS_EX_TRANSPARENT | WS_EX_LAYERED` click-through window flags, sends mock `clipPending`/`clipSaved`/`diskLow` state messages, and verifies clean shutdown with zero leaked handles.
- **Manual Checks (You)**:
  - Record a 30+ minute live session with several bookmarks and jump between them in the timeline editor.
  - Verify `pris-overlay` stays completely click-through (never steals mouse focus or blocks shots/UI in-game), stays readable at your resolution/HDR settings, and introduces no noticeable frame drops or stutter.
  - Confirm clip-saved alert sounds and Windows toast fallback feel right and aren't too loud.
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no recorded sessions, local DBs, or build artifacts staged), commit with `phase-4: add full-session recording, bookmarks, and click-through native overlay`, and push to `origin main`.

### Phase 5 — Link Sharing & Discord/Browser Playback (`pris-share`)
- **Execution Mode**: `Swarm Recommended (3 parallel tracks)` — (1) Share transcoder (`+faststart`) + `DiscordClipboardExport`, (2) `S3StaticProvider` (BYO R2/S3 SigV4 + `og:video` player HTML), (3) Embedded `axum` range server + `LocalTunnelProvider` + UI share/revoke manager.
- Implement `ShareProvider` trait and share-ready MP4 transcoder (`H.264 yuv420p` + stereo AAC + `-movflags +faststart` + configurable size cap + thumbnail extraction).
- **Build `S3StaticProvider` first** (BYO Cloudflare R2 / S3 SigV4 uploader + deleter + static `c/<slug>/index.html` with OpenGraph `og:video` tags and clean HTML5 `<video controls playsinline>` player + optional custom domain) so links stay live 24/7 even when the PC is off.
- Implement embedded `axum` server bound to `127.0.0.1` with `Accept-Ranges: bytes` (`206 Partial Content`), strict slug validation, and `LocalTunnelProvider` (`cloudflared` Quick/Named Tunnel and Tailscale Funnel adapters).
- Implement `DiscordClipboardExport` (10 MB default target + Windows clipboard copy).
- Add UI "Copy Share Link", provider selector (defaulting to `S3StaticProvider`), active shares manager, TTL selector, and instant revoke button.
- **Automated Checks (Agent)**:
  - Verify share transcoder output with `ffprobe`: H.264 `yuv420p`, stereo AAC, MOOV atom before `mdat` (`+faststart`), file size within configured cap, and valid `thumb.jpg`.
  - Run `S3StaticProvider` tests against a local mock S3 HTTP server verifying SigV4 signing, `PUT` of `index.html`/`video.mp4`/`thumb.jpg`, and `DELETE` on revoke.
  - Run embedded `axum` HTTP tests verifying `og:video`, `og:video:secure_url`, `og:image` tags, `Accept-Ranges: bytes` + `206 Partial Content` responses, `404` on unknown/revoked slugs, and path-traversal rejection.
- **Manual Checks (You)**:
  - Configure your real Cloudflare R2 (or S3-compatible) credentials and publish a real clip.
  - Paste the generated URL into Discord and confirm it embeds cleanly and **plays inline** with audio; open it in a browser (and on a phone if handy) to confirm instant seeking and playback even after closing Pris.
  - Test one-click revoke and confirm the URL stops loading.
  - Test `DiscordClipboardExport` by pasting directly into a Discord chat composer, and optionally verify `LocalTunnelProvider` if you install `cloudflared` / Tailscale Funnel.
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no R2/S3 credentials, `.env` files, cached share MP4s, or secrets staged), commit with `phase-5: implement pris-share with S3StaticProvider, local tunnel, and Discord export`, and push to `origin main`.

### Phase 6 — Stream Deck, Opt-In Game Events & Extensibility
- **Execution Mode**: `Swarm Recommended (3 parallel tracks)` — (1) Stream Deck SDK v2 plugin (`plugins/stream-deck`) + mock WS harness, (2) `pris-daemon` CLI subcommands, (3) Opt-in local HTTP game-event API + Valve GSI / log listeners.
- Build the native Elgato Stream Deck SDK v2 plugin (`plugins/stream-deck` / `com.pris.recorder.sdPlugin`) wired to `pris-daemon`'s authenticated JSON-RPC 2.0 WebSocket with auto-reconnect, Property Inspector, keys & Stream Deck+ dial actions (save clip, save & share last clip, toggle FSR, bookmark, mic mute/gain, toggle overlay, live status tile).
- Add `pris-daemon` CLI subcommands (`clip [--pre <s>] [--post <s>]`, `bookmark`, `toggle-session`, `toggle-mic`, `share-last`) for generic macro pads and quick scripts.
- Add opt-in local HTTP game-event API (`127.0.0.1`, token-gated) for `context`, `event`, `game`, `match`, and `screenshot` endpoints.
- Implement pluggable auto-clipping listeners (log-file tail watcher, Valve GSI listener for CS2/Dota 2) backed by event grouper/cooldown logic.
- Optional: keyboard/controller input sidecar and local push-to-talk / voice-command trigger.
- **Automated Checks (Agent)**:
  - Mock Stream Deck WebSocket harness verifies SDK registration handshake, `keyDown`/`dialRotate` → `pris-daemon` RPC round-trips, Property Inspector `preRollSec`/`postRollSec` overrides, auto-reconnect after daemon restart, and live `setState`/`setTitle`/`showOk`/`showAlert` updates.
  - CLI smoke tests run `pris-daemon clip --pre 10 --post 5`, `bookmark`, `toggle-session`, `toggle-mic`, and `share-last` against a running test daemon.
  - Mock Valve GSI / HTTP event tests verify auth-token enforcement and correctly timed auto-clips/bookmarks without clobbering manual hotkeys.
- **Manual Checks (You)**:
  - Install `com.pris.recorder.sdPlugin` in the Elgato Stream Deck app on your physical Stream Deck (and dials if using Stream Deck+): test every key icon, live recording state, post-roll countdown, mic mute/gain dial, and Save & Share Last Clip pasting into Discord.
  - Test a real game's GSI/log auto-clip trigger (e.g., CS2/Dota 2 if you play them) to verify timing and cooldown feel.
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no packaged `.streamDeckPlugin` builds, `node_modules/`, or local tokens staged), commit with `phase-6: add Stream Deck SDK v2 plugin, CLI subcommands, and opt-in game events`, and push to `origin main`.

### Phase 7 — Hardening & Packaging
- **Execution Mode**: `Single Agent` — sequential release build, binary/listener audit, code signing, and MSI/NSIS packaging.
- Add opt-in local crash dump/minidump reporting and built-in frame-time/encode performance profiler.
- Code sign all Pris executables **before** bundling into the Tauri v2 MSI/NSIS installer.
- Verify clean install, upgrade, and uninstall on a fresh Windows 11 environment.
- *(Explicitly excluded: no DLL injection helpers, no `SetWindowsHookEx` capture hooks, and no Vulkan/OpenXR capture layers.)*
- **Automated Checks (Agent)**:
  - Release workspace build (`cargo build --release --workspace`) and Tauri bundle build succeed with zero warnings/missing DLLs.
  - Binary audit verifies no unintended network listeners (all local servers bound to `127.0.0.1`), no unexpected dependencies/injection symbols, and valid PE/version metadata; if signing cert is configured, verify signatures with `signtool verify /pa`.
  - Installer smoke check confirms expected bundle contents and clean CLI `--version` execution.
- **Manual Checks (You)**:
  - Install the packaged MSI/NSIS on a clean Windows 11 machine/VM, check SmartScreen/UAC behavior, run a full end-to-end flow (record game → clip with pre/post-roll → edit → share to Discord → Stream Deck trigger), test an in-place upgrade, and uninstall — confirming zero orphaned background processes in Task Manager.
- **Git Checkpoint**:
  - Verify `git status` and `.gitignore` hygiene (no signing certs, `.pfx`/`.key` files, installers, or crash dumps staged), commit with `phase-7: add crash reporting, profiler, signing flow, and installer packaging`, tag the release, and push to `origin main` (with `--tags`).

---

## 5. Locked Decisions — Ready for Phase 0

All architectural decisions are now locked in:

1. **Stack**: Unified **Rust Cargo workspace** (`pris-ipc`, `pris-media`, `pris-tracker`, `pris-overlay`, `pris-share`, `pris-daemon`) + **Tauri v2 + React + TypeScript** desktop UI shell (`apps/desktop`).
2. **Capture Scope**: **Anti-cheat-safe WGC + DXGI Desktop Duplication only** (zero DLL injection or graphics-API hooking).
3. **Locality & Sharing**: **Fully local core** (no central Pris server/accounts/ads), preserving Discord inline embeds and browser playback via **`pris-share`**, prioritizing **`S3StaticProvider`** (BYO Cloudflare R2 / S3-compatible) first in Phase 5 for 24/7 always-on links, with `LocalTunnelProvider` (`cloudflared` / Tailscale Funnel) and `DiscordClipboardExport` behind the same `ShareProvider` trait.
4. **Hardware Control**: Native **Elgato Stream Deck SDK v2 plugin** (`plugins/stream-deck`) over `pris-daemon`'s authenticated localhost JSON-RPC 2.0 WebSocket, plus thin CLI subcommands (`clip [--pre <s>] [--post <s>]`, `bookmark`, `toggle-session`, `toggle-mic`, `share-last`).
5. **Pre-Roll / Post-Roll Clip Windows**: Configurable `preRollSec` (before trigger) and `postRollSec` (after trigger) globally, per game, per hotkey, and per Stream Deck button, with GOP-pinned overlapping pending exports and safe early flush on stop/exit.
6. **Git Repository & Phase Checkpoints**: Remote at `https://github.com/TrevorWade/Pris.git` (`origin`, branch `main`). Each phase ends with an explicit **Git Checkpoint** after automated and manual gates pass — verifying `.gitignore` hygiene (keeping `docs/medal-rea-evidence.md` local-only and never pushed), committing the phase's verified changes, and pushing to `origin main`.
7. **Swarm Execution Cadence**: Each phase declares an **Execution Mode** (`Single Agent` for Phases 0 & 7; `Swarm Recommended` with explicit parallel tracks for Phases 1–6). At the end of every phase's Git Checkpoint, I will notify you whether the next phase recommends a swarm.

Next step: scaffold **Phase 0** (Cargo workspace, Tauri v2 + React/TS shell, `pris-ipc` schemas, `tracing`, and `rusqlite` migrations).
