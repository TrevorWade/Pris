use crate::db::Database;
use crate::os_guards::{
    DiskSpaceProvider, OsLifecycleEvent, LOW_DISK_BLOCK_BYTES, LOW_DISK_WARN_BYTES,
};
use crate::recorder::{RecorderController, StartRecorderParams};
use pris_ipc::{CaptureModeKind, PrisEvent, RecorderStateKind};
use pris_tracker::{CaptureModeHint, GameMatcher, PreflightInspector, WindowScanner};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::{info, warn};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PinnedTarget {
    pub pid: Option<u32>,
    pub hwnd: Option<isize>,
    pub game_id: Option<String>,
    pub game_name: Option<String>,
    #[serde(default)]
    pub clear: bool,
}

#[derive(Debug, Clone)]
struct CooldownEntry {
    until: Instant,
    failures: u32,
    prefer_dxgi: bool,
}

fn backoff_duration(failures: u32) -> Duration {
    let secs = match failures {
        0 | 1 => 15,
        2 => 30,
        _ => 60,
    };
    Duration::from_secs(secs)
}

pub struct RecordingStateMachine {
    matcher: GameMatcher,
    scanner: Arc<dyn WindowScanner>,
    preflight: Arc<dyn PreflightInspector>,
    disk: Arc<dyn DiskSpaceProvider>,
    recorder: Arc<dyn RecorderController>,
    db: Arc<Database>,
    events_tx: broadcast::Sender<PrisEvent>,

    state: RecorderStateKind,
    active_game_id: Option<String>,
    active_game_name: Option<String>,
    active_pid: Option<u32>,
    active_is_desktop_fallback: bool,
    manual_override: bool,
    os_paused: bool,
    pinned_target: Option<PinnedTarget>,
    cooldowns: HashMap<String, CooldownEntry>,
}

impl RecordingStateMachine {
    pub fn new(
        matcher: GameMatcher,
        scanner: Arc<dyn WindowScanner>,
        preflight: Arc<dyn PreflightInspector>,
        disk: Arc<dyn DiskSpaceProvider>,
        recorder: Arc<dyn RecorderController>,
        db: Arc<Database>,
        events_tx: broadcast::Sender<PrisEvent>,
    ) -> Self {
        Self {
            matcher,
            scanner,
            preflight,
            disk,
            recorder,
            db,
            events_tx,
            state: RecorderStateKind::Idle,
            active_game_id: None,
            active_game_name: None,
            active_pid: None,
            active_is_desktop_fallback: false,
            manual_override: false,
            os_paused: false,
            pinned_target: None,
            cooldowns: HashMap::new(),
        }
    }

    pub fn state(&self) -> RecorderStateKind {
        self.state
    }

    pub fn active_game_id(&self) -> Option<&str> {
        self.active_game_id.as_deref()
    }

    pub fn active_pid(&self) -> Option<u32> {
        self.active_pid
    }

    pub fn is_os_paused(&self) -> bool {
        self.os_paused
    }

    pub fn is_manual_override(&self) -> bool {
        self.manual_override
    }

    pub fn pinned_target(&self) -> Option<&PinnedTarget> {
        self.pinned_target.as_ref()
    }

    pub fn set_manual_override(&mut self, active: bool) {
        self.manual_override = active;
        if !active && !self.recorder.is_recording() {
            self.clear_active();
            self.state = RecorderStateKind::Idle;
        }
    }

    pub fn set_pinned_target(&mut self, target: PinnedTarget) {
        if target.clear
            || (target.pid.is_none()
                && target.hwnd.is_none()
                && target.game_id.is_none()
                && target.game_name.is_none())
        {
            self.pinned_target = None;
        } else {
            self.pinned_target = Some(target);
        }
    }

    /// Returns the remaining cooldown duration for a game id if currently cooling down.
    pub fn cooldown_remaining(&self, game_id: &str) -> Option<Duration> {
        let entry = self.cooldowns.get(game_id)?;
        let now = Instant::now();
        if entry.until > now {
            Some(entry.until.duration_since(now))
        } else {
            None
        }
    }

    /// Returns whether DXGI fallback has been latched for a game id after a WGC failure.
    pub fn prefers_dxgi(&self, game_id: &str) -> bool {
        self.cooldowns
            .get(game_id)
            .map(|e| e.prefer_dxgi)
            .unwrap_or(false)
    }

    /// Test helper to immediately expire active cooldown timers while keeping failure/DXGI state.
    pub fn expire_cooldowns(&mut self) {
        let past = Instant::now();
        for entry in self.cooldowns.values_mut() {
            entry.until = past;
        }
    }

    fn clear_active(&mut self) {
        self.active_game_id = None;
        self.active_game_name = None;
        self.active_pid = None;
        self.active_is_desktop_fallback = false;
    }

    fn stop_active_and_idle(&mut self) {
        if let Err(err) = self.recorder.stop() {
            warn!("State machine failed to stop recorder cleanly: {err}");
        }
        self.clear_active();
        self.state = RecorderStateKind::Idle;
        let _ = self.events_tx.send(PrisEvent::StateChanged {
            state: RecorderStateKind::Idle,
            active_game: None,
        });
    }

    fn check_disk_space(&self, clip_folder: &std::path::Path) -> bool {
        let Some(avail) = self.disk.available_bytes(clip_folder) else {
            return true;
        };
        let path_str = clip_folder.to_string_lossy().to_string();
        if avail < LOW_DISK_BLOCK_BYTES {
            warn!(
                available_bytes = avail,
                path = %path_str,
                "Disk space below block threshold; refusing to start auto-recording"
            );
            let _ = self.events_tx.send(PrisEvent::DiskLow {
                available_bytes: avail,
                path: path_str,
            });
            return false;
        }
        if avail < LOW_DISK_WARN_BYTES {
            warn!(
                available_bytes = avail,
                path = %path_str,
                "Disk space below warning threshold"
            );
            let _ = self.events_tx.send(PrisEvent::DiskLow {
                available_bytes: avail,
                path: path_str,
            });
        }
        true
    }

    pub fn handle_os_event(&mut self, event: OsLifecycleEvent) {
        match event {
            OsLifecycleEvent::SessionLocked | OsLifecycleEvent::SystemSuspend => {
                info!(?event, "OS lifecycle pause triggered");
                self.os_paused = true;
                if self.state == RecorderStateKind::Recording || self.recorder.is_recording() {
                    self.stop_active_and_idle();
                }
            }
            OsLifecycleEvent::SessionUnlocked | OsLifecycleEvent::SystemResume => {
                info!(?event, "OS lifecycle resume triggered");
                self.os_paused = false;
            }
        }
    }

    pub fn tick(&mut self) {
        if self.os_paused || self.manual_override {
            return;
        }

        let settings = match self.db.load_or_init_settings() {
            Ok(s) => s,
            Err(err) => {
                warn!("State machine failed to load settings: {err}");
                return;
            }
        };

        if !settings.auto_record_games && self.pinned_target.is_none() {
            if self.state == RecorderStateKind::Recording || self.recorder.is_recording() {
                self.stop_active_and_idle();
            }
            return;
        }

        let clip_folder = if settings.clip_folder.trim().is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(&settings.clip_folder)
        };

        let windows = self.scanner.scan_windows();
        let now = Instant::now();
        let cooldown_game_ids: HashSet<String> = self
            .cooldowns
            .iter()
            .filter(|(_, entry)| entry.until > now)
            .map(|(id, _)| id.clone())
            .collect();

        let pinned_pid = self.pinned_target.as_ref().and_then(|p| p.pid);
        let matched = self
            .matcher
            .select_best(&windows, &cooldown_game_ids, pinned_pid);

        let Some(matched) = matched else {
            if self.state == RecorderStateKind::Recording {
                if !self.active_is_desktop_fallback || !settings.desktop_fallback {
                    info!(
                        game = ?self.active_game_name,
                        "Target exited or desktop fallback disabled; stopping auto-recorder"
                    );
                    self.stop_active_and_idle();
                }
            } else if settings.desktop_fallback {
                if !self.check_disk_space(&clip_folder) {
                    return;
                }
                self.state = RecorderStateKind::AttemptRecording;
                let params = StartRecorderParams {
                    game_name: Some("Desktop".to_string()),
                    ..Default::default()
                };
                match self.recorder.start(params) {
                    Ok(_) => {
                        self.state = RecorderStateKind::Recording;
                        self.active_game_id = None;
                        self.active_game_name = Some("Desktop".to_string());
                        self.active_pid = None;
                        self.active_is_desktop_fallback = true;
                        let _ = self.events_tx.send(PrisEvent::StateChanged {
                            state: RecorderStateKind::Recording,
                            active_game: Some("Desktop".to_string()),
                        });
                    }
                    Err(err) => {
                        warn!("Desktop fallback auto-start failed: {err}");
                        self.state = RecorderStateKind::Idle;
                    }
                }
            }
            return;
        };

        // Already recording this exact target.
        if self.state == RecorderStateKind::Recording
            && !self.active_is_desktop_fallback
            && self.active_game_id.as_deref() == Some(matched.game_id.as_str())
            && self.active_pid == Some(matched.window.pid)
        {
            return;
        }

        // Honor per-game auto_record override before disk/preflight or stopping active recording.
        let game_override = self
            .db
            .get_game_override(&matched.game_id)
            .ok()
            .flatten()
            .unwrap_or_default();
        if game_override.auto_record == Some(false) {
            return;
        }

        // Run disk and preflight checks BEFORE stopping any currently active recording.
        if !self.check_disk_space(&clip_folder) {
            return;
        }

        let report = self.preflight.inspect(&matched);
        if !report.target_alive {
            return;
        }

        if report.is_elevated_mismatch {
            warn!(
                pid = matched.window.pid,
                name = %matched.game_name,
                "Target is elevated while daemon is non-elevated; blocking auto-capture"
            );
            let _ = self.events_tx.send(PrisEvent::TargetBlocked {
                pid: matched.window.pid,
                name: matched.game_name.clone(),
                reason: "Target process is elevated (run Pris as administrator to capture)"
                    .to_string(),
            });
            let entry = self
                .cooldowns
                .entry(matched.game_id.clone())
                .or_insert(CooldownEntry {
                    until: now,
                    failures: 0,
                    prefer_dxgi: false,
                });
            entry.failures = entry.failures.saturating_add(1);
            entry.until = now + backoff_duration(entry.failures);
            if self.state != RecorderStateKind::Recording {
                self.state = RecorderStateKind::Cooldown;
                let _ = self.events_tx.send(PrisEvent::StateChanged {
                    state: RecorderStateKind::Cooldown,
                    active_game: None,
                });
                self.state = RecorderStateKind::Idle;
                let _ = self.events_tx.send(PrisEvent::StateChanged {
                    state: RecorderStateKind::Idle,
                    active_game: None,
                });
            }
            return;
        }

        // Switching away from desktop fallback or a previous game target only after preflight succeeds.
        if self.state == RecorderStateKind::Recording || self.recorder.is_recording() {
            self.stop_active_and_idle();
        }

        let prior_prefer_dxgi = self.prefers_dxgi(&matched.game_id);
        let use_dxgi =
            report.recommended_mode == CaptureModeHint::DxgiDuplication || prior_prefer_dxgi;
        let recommended_mode = if use_dxgi {
            Some(CaptureModeKind::DxgiDuplication)
        } else {
            None
        };
        let capture_mode_override = game_override.capture_mode.or(recommended_mode);

        let _ = self.events_tx.send(PrisEvent::TargetDetected {
            game_id: matched.game_id.clone(),
            name: matched.game_name.clone(),
            pid: matched.window.pid,
        });

        self.state = RecorderStateKind::AttemptRecording;

        let start_params = StartRecorderParams {
            synthetic: None,
            clip_folder: None,
            pre_roll_sec: game_override.pre_roll_sec,
            post_roll_sec: game_override.post_roll_sec,
            target_hwnd: Some(matched.window.hwnd),
            target_pid: Some(matched.window.pid),
            game_id: Some(matched.game_id.clone()),
            game_name: Some(matched.game_name.clone()),
            capture_mode_override,
        };

        match self.recorder.start(start_params) {
            Ok(_) => {
                self.state = RecorderStateKind::Recording;
                self.active_game_id = Some(matched.game_id.clone());
                self.active_game_name = Some(matched.game_name.clone());
                self.active_pid = Some(matched.window.pid);
                self.active_is_desktop_fallback = false;
                if let Some(entry) = self.cooldowns.get_mut(&matched.game_id) {
                    entry.failures = 0;
                    entry.until = now;
                }
                let _ = self.events_tx.send(PrisEvent::StateChanged {
                    state: RecorderStateKind::Recording,
                    active_game: Some(matched.game_name),
                });
            }
            Err(err) => {
                warn!(
                    game_id = %matched.game_id,
                    pid = matched.window.pid,
                    mode_override = ?capture_mode_override,
                    "Auto-recorder start failed: {err}"
                );
                let entry = self
                    .cooldowns
                    .entry(matched.game_id.clone())
                    .or_insert(CooldownEntry {
                        until: now,
                        failures: 0,
                        prefer_dxgi: false,
                    });
                entry.failures = entry.failures.saturating_add(1);
                entry.until = now + backoff_duration(entry.failures);
                if capture_mode_override != Some(CaptureModeKind::DxgiDuplication) {
                    entry.prefer_dxgi = true;
                }
                self.state = RecorderStateKind::Cooldown;
                let _ = self.events_tx.send(PrisEvent::StateChanged {
                    state: RecorderStateKind::Cooldown,
                    active_game: None,
                });
                self.state = RecorderStateKind::Idle;
                let _ = self.events_tx.send(PrisEvent::StateChanged {
                    state: RecorderStateKind::Idle,
                    active_game: None,
                });
            }
        }
    }
}
