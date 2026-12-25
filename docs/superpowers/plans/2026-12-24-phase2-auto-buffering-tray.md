# Phase 2 Implementation Plan — Auto-Buffering, Game Detection, OS Guards, Startup/Tray & Audio Gain

**Goal:** Turn Pris into a hands-off background game clipper with auto-game detection, Windows preflight/OS resilience guards, per-process game audio + live gain boost, toggleable Windows startup, system tray background running, and single-instance guard.

**Tracks (strictly disjoint file ownership):**
- **Track 2A (`crates/pris-tracker/src/{lib,scanner,matcher,guards}.rs`)**: Win32 window scanner, multi-strategy game matcher (`Process`, `WindowClass`, `FuzzyCaption`, `UwpPackage`) with blocklist/score/cooldown/pin support, and preflight guards (elevation mismatch, OpenGL/FSO → DXGI fallback, hybrid GPU warning).
- **Track 2B (`crates/pris-daemon/src/{os_guards,state_machine,recorder,lib,server}.rs`, `tests/phase2_state_machine.rs`)**: Disk-space & session lock/suspend/resume monitor, explicit recording state machine with backoff & manual override, per-process game audio + live gain boost + device selection, window capture target + `game_id` tagging, clip cooldown (bypassed for synthetic tests), GPU overload event, dynamic hotkey rebinding, and `recorder.setTarget` / `audio.setTrackGain` RPCs.
- **Track 2C (`apps/desktop/src-tauri/src/{startup,tray,lib}.rs`, `apps/desktop/src/{ipc/client.ts,App.tsx,styles.css}`)**: `HKCU\...\Run` startup toggle, system tray (`Open Pris`, `Save Clip (F8)`, `Quit Pris`), `--minimized` launch, hide-to-tray on close, single-instance Win32 mutex, Background & Auto-Capture settings card, Audio Routing & Gain Boost card, and event banners.

**Verification:** `cargo test --workspace -- --test-threads=1`, `cargo clippy --workspace --all-targets`, `cargo build -p pris-daemon`, `npm.cmd run build`, independent diff review subagent, and user manual check with Rocket League / tray / startup toggle.
