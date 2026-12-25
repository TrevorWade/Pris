use pris_daemon::db::Database;
use pris_daemon::os_guards::{
    MockDiskSpaceProvider, OsLifecycleEvent, LOW_DISK_BLOCK_BYTES, LOW_DISK_WARN_BYTES,
};
use pris_daemon::recorder::{
    apply_gain_i16, AudioDeviceDto, AudioProcessSessionDto, MediaRecorderController,
    RecorderController, RecorderError, RecorderStatsResponse, StartRecorderParams,
    StopRecorderResponse, SaveClipResponse,
};
use pris_daemon::state_machine::{PinnedTarget, RecordingStateMachine};
use pris_ipc::{
    CaptureModeKind, PrisEvent, PrisSettings, RecorderStateKind, SaveClipParams,
};
use pris_tracker::{
    Blocklist, BlocklistEntry, CaptureModeHint, GameCaptureOverrides, GameCatalog, GameDefinition,
    GameMatcher, MatchRule, MockPreflightInspector, MockWindowScanner, PreflightReport,
    WindowCandidate,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Default)]
struct MockRecorderState {
    recording: bool,
    start_calls: Vec<StartRecorderParams>,
    stop_calls: usize,
    fail_starts_remaining: usize,
}

#[derive(Clone, Default)]
struct MockRecorder {
    inner: Arc<Mutex<MockRecorderState>>,
}

impl MockRecorder {
    fn set_fail_starts(&self, count: usize) {
        self.inner.lock().unwrap().fail_starts_remaining = count;
    }

    fn start_calls(&self) -> Vec<StartRecorderParams> {
        self.inner.lock().unwrap().start_calls.clone()
    }

    fn stop_calls(&self) -> usize {
        self.inner.lock().unwrap().stop_calls
    }
}

impl RecorderController for MockRecorder {
    fn start(&self, params: StartRecorderParams) -> Result<RecorderStatsResponse, RecorderError> {
        let mut st = self.inner.lock().unwrap();
        let active_game = params.game_name.clone();
        st.start_calls.push(params);
        if st.fail_starts_remaining > 0 {
            st.fail_starts_remaining -= 1;
            return Err(RecorderError::Failed("simulated WGC failure".to_string()));
        }
        st.recording = true;
        Ok(RecorderStatsResponse {
            state: RecorderStateKind::Recording,
            active_game,
            ..Default::default()
        })
    }

    fn stop(&self) -> Result<StopRecorderResponse, RecorderError> {
        let mut st = self.inner.lock().unwrap();
        st.stop_calls += 1;
        st.recording = false;
        Ok(StopRecorderResponse {
            stopped: true,
            flushed_clips: 0,
        })
    }

    fn save_clip(&self, _params: SaveClipParams) -> Result<SaveClipResponse, RecorderError> {
        Err(RecorderError::NotReady("not used in mock".to_string()))
    }

    fn stats(&self) -> RecorderStatsResponse {
        let st = self.inner.lock().unwrap();
        RecorderStatsResponse {
            state: if st.recording {
                RecorderStateKind::Recording
            } else {
                RecorderStateKind::Idle
            },
            ..Default::default()
        }
    }

    fn list_audio_devices(&self) -> Result<Vec<AudioDeviceDto>, RecorderError> {
        Ok(Vec::new())
    }

    fn list_process_sessions(&self) -> Result<Vec<AudioProcessSessionDto>, RecorderError> {
        Ok(Vec::new())
    }
}

fn test_matcher() -> GameMatcher {
    let catalog = GameCatalog {
        version: 1,
        games: vec![GameDefinition {
            id: "test-game".to_string(),
            name: "Test Game".to_string(),
            rules: vec![MatchRule::Process("testgame.exe".to_string())],
            overrides: GameCaptureOverrides::default(),
        }],
    };
    let blocklist = Blocklist {
        version: 1,
        entries: vec![BlocklistEntry {
            executable: "blocked.exe".to_string(),
            reason: "launcher".to_string(),
        }],
    };
    GameMatcher::new(catalog, blocklist)
}

fn test_game_window(hwnd: isize, pid: u32) -> WindowCandidate {
    WindowCandidate {
        hwnd,
        pid,
        exe_name: "testgame.exe".to_string(),
        exe_path: Some("C:\\Games\\testgame.exe".to_string()),
        window_class: "TestGameClass".to_string(),
        title: "Test Game".to_string(),
        width: 1920,
        height: 1080,
        is_foreground: true,
        is_fullscreen_or_borderless: true,
        is_minimized: false,
        is_visible: true,
        uwp_package: None,
    }
}

fn healthy_report() -> PreflightReport {
    PreflightReport {
        target_alive: true,
        is_elevated_mismatch: false,
        open_gl_detected: false,
        fso_disabled: false,
        hybrid_gpu_mismatch: false,
        recommended_mode: CaptureModeHint::Wgc,
        warnings: Vec::new(),
    }
}

#[allow(clippy::type_complexity)]
fn setup_harness() -> (
    tempfile::TempDir,
    Arc<Database>,
    Arc<MockWindowScanner>,
    Arc<MockPreflightInspector>,
    Arc<MockDiskSpaceProvider>,
    MockRecorder,
    broadcast::Receiver<PrisEvent>,
    RecordingStateMachine,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("pris.db")).unwrap());
    let mut settings = db.load_or_init_settings().unwrap();
    settings.auto_record_games = true;
    settings.clip_folder = dir.path().join("clips").to_string_lossy().to_string();
    db.save_settings(&settings).unwrap();

    let scanner = Arc::new(MockWindowScanner::new(Vec::new()));
    let preflight = Arc::new(MockPreflightInspector::new(healthy_report()));
    let disk = Arc::new(MockDiskSpaceProvider::new(Some(100 * 1024 * 1024 * 1024)));
    let recorder = MockRecorder::default();
    let (tx, rx) = broadcast::channel(64);

    let sm = RecordingStateMachine::new(
        test_matcher(),
        scanner.clone(),
        preflight.clone(),
        disk.clone(),
        Arc::new(recorder.clone()),
        Arc::clone(&db),
        tx,
    );

    (dir, db, scanner, preflight, disk, recorder, rx, sm)
}

fn drain_events(rx: &mut broadcast::Receiver<PrisEvent>) -> Vec<PrisEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

#[test]
fn game_launch_and_exit_transitions_idle_to_recording_to_idle() {
    let (_dir, _db, scanner, _preflight, _disk, recorder, mut rx, mut sm) = setup_harness();

    assert_eq!(sm.state(), RecorderStateKind::Idle);
    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Idle);
    assert!(recorder.start_calls().is_empty());

    // Launch game
    scanner.set_windows(vec![test_game_window(0x1234, 4242)]);
    sm.tick();

    assert_eq!(sm.state(), RecorderStateKind::Recording);
    assert_eq!(sm.active_game_id(), Some("test-game"));
    assert_eq!(sm.active_pid(), Some(4242));
    assert_eq!(recorder.start_calls().len(), 1);
    assert_eq!(recorder.start_calls()[0].target_hwnd, Some(0x1234));
    assert_eq!(recorder.start_calls()[0].target_pid, Some(4242));
    assert_eq!(recorder.start_calls()[0].capture_mode_override, None);

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        PrisEvent::TargetDetected { game_id, name, pid }
            if game_id == "test-game" && name == "Test Game" && *pid == 4242
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        PrisEvent::StateChanged { state: RecorderStateKind::Recording, active_game: Some(name) }
            if name == "Test Game"
    )));

    // Steady tick does not restart recorder
    sm.tick();
    assert_eq!(recorder.start_calls().len(), 1);

    // Game exits
    scanner.set_windows(Vec::new());
    sm.tick();

    assert_eq!(sm.state(), RecorderStateKind::Idle);
    assert_eq!(recorder.stop_calls(), 1);
    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        PrisEvent::StateChanged { state: RecorderStateKind::Idle, active_game: None }
    )));
}

#[test]
fn failure_cooldown_backoff_and_wgc_to_dxgi_fallback() {
    let (_dir, _db, scanner, _preflight, _disk, recorder, mut rx, mut sm) = setup_harness();
    scanner.set_windows(vec![test_game_window(0x100, 1001)]);
    recorder.set_fail_starts(2);

    // Attempt 1 fails (WGC) -> 15s cooldown & prefer_dxgi latched
    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Idle);
    assert!(sm.prefers_dxgi("test-game"));
    let cd1 = sm.cooldown_remaining("test-game").unwrap();
    assert!(cd1 > Duration::from_secs(10) && cd1 <= Duration::from_secs(15));
    assert_eq!(recorder.start_calls().len(), 1);
    assert_eq!(recorder.start_calls()[0].capture_mode_override, None);

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        PrisEvent::StateChanged { state: RecorderStateKind::Cooldown, .. }
    )));

    // Ticking during cooldown must not retry
    sm.tick();
    assert_eq!(recorder.start_calls().len(), 1);

    // Expire cooldown; attempt 2 uses DXGI override and fails -> 30s cooldown
    sm.expire_cooldowns();
    sm.tick();
    assert_eq!(recorder.start_calls().len(), 2);
    assert_eq!(
        recorder.start_calls()[1].capture_mode_override,
        Some(CaptureModeKind::DxgiDuplication)
    );
    let cd2 = sm.cooldown_remaining("test-game").unwrap();
    assert!(cd2 > Duration::from_secs(20) && cd2 <= Duration::from_secs(30));

    // Attempt 3 succeeds with DXGI override
    sm.expire_cooldowns();
    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Recording);
    assert_eq!(recorder.start_calls().len(), 3);
    assert_eq!(
        recorder.start_calls()[2].capture_mode_override,
        Some(CaptureModeKind::DxgiDuplication)
    );
}

#[test]
fn elevated_target_emits_target_blocked_and_cools_down() {
    let (_dir, _db, scanner, preflight, _disk, recorder, mut rx, mut sm) = setup_harness();
    scanner.set_windows(vec![test_game_window(0x200, 2002)]);
    preflight.set_report(PreflightReport {
        is_elevated_mismatch: true,
        ..healthy_report()
    });

    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Idle);
    assert!(recorder.start_calls().is_empty());
    assert!(sm.cooldown_remaining("test-game").is_some());

    let events = drain_events(&mut rx);
    let blocked_count = events
        .iter()
        .filter(|e| matches!(e, PrisEvent::TargetBlocked { pid: 2002, .. }))
        .count();
    assert_eq!(blocked_count, 1);

    // Subsequent tick during cooldown must not spam TargetBlocked
    sm.tick();
    let events2 = drain_events(&mut rx);
    assert!(events2.is_empty());
}

#[test]
fn os_session_lock_and_suspend_pause_and_resume_recording() {
    let (_dir, _db, scanner, _preflight, _disk, recorder, _rx, mut sm) = setup_harness();
    scanner.set_windows(vec![test_game_window(0x300, 3003)]);

    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Recording);
    assert_eq!(recorder.start_calls().len(), 1);

    // Session lock stops recording and pauses auto-detection
    sm.handle_os_event(OsLifecycleEvent::SessionLocked);
    assert_eq!(sm.state(), RecorderStateKind::Idle);
    assert!(sm.is_os_paused());
    assert_eq!(recorder.stop_calls(), 1);

    sm.tick();
    assert_eq!(recorder.start_calls().len(), 1, "must stay paused while locked");

    // Unlock resumes on next tick
    sm.handle_os_event(OsLifecycleEvent::SessionUnlocked);
    assert!(!sm.is_os_paused());
    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Recording);
    assert_eq!(recorder.start_calls().len(), 2);

    // System suspend stops recording and pauses auto-detection
    sm.handle_os_event(OsLifecycleEvent::SystemSuspend);
    assert_eq!(sm.state(), RecorderStateKind::Idle);
    assert!(sm.is_os_paused());
    assert_eq!(recorder.stop_calls(), 2);

    sm.tick();
    assert_eq!(recorder.start_calls().len(), 2, "must stay paused while suspended");

    // System resume restarts on next tick
    sm.handle_os_event(OsLifecycleEvent::SystemResume);
    assert!(!sm.is_os_paused());
    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Recording);
    assert_eq!(recorder.start_calls().len(), 3);
}

#[test]
fn disk_low_warns_and_blocks_auto_start() {
    let (_dir, _db, scanner, _preflight, disk, recorder, mut rx, mut sm) = setup_harness();
    scanner.set_windows(vec![test_game_window(0x400, 4004)]);

    // Below block threshold -> emits DiskLow and refuses to start
    disk.set_bytes(Some(LOW_DISK_BLOCK_BYTES - 1));
    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Idle);
    assert!(recorder.start_calls().is_empty());
    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        PrisEvent::DiskLow { available_bytes, .. } if *available_bytes == LOW_DISK_BLOCK_BYTES - 1
    )));

    // Between block and warn thresholds -> emits DiskLow AND proceeds to record
    disk.set_bytes(Some(LOW_DISK_WARN_BYTES - 1));
    sm.tick();
    assert_eq!(sm.state(), RecorderStateKind::Recording);
    assert_eq!(recorder.start_calls().len(), 1);
    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        PrisEvent::DiskLow { available_bytes, .. } if *available_bytes == LOW_DISK_WARN_BYTES - 1
    )));
}

#[test]
fn live_gain_and_hot_reconfig_without_restarting_video() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("pris.db")).unwrap());
    let mut settings = db.load_or_init_settings().unwrap();
    settings.clip_folder = dir.path().join("clips").to_string_lossy().to_string();
    db.save_settings(&settings).unwrap();

    let (tx, mut rx) = broadcast::channel(64);
    let recorder = MediaRecorderController::new(
        Arc::clone(&db),
        tx,
        true,
        dir.path().to_path_buf(),
    );

    recorder
        .start(StartRecorderParams {
            synthetic: Some(true),
            game_id: Some("test-game".to_string()),
            game_name: Some("Test Game".to_string()),
            ..Default::default()
        })
        .unwrap();
    let _ = drain_events(&mut rx);

    // Live track gain clamping (game 0..=800, mic 0..=400)
    recorder.set_track_gain("game", 999).unwrap();
    recorder.set_track_gain("mic", 999).unwrap();
    assert_eq!(recorder.game_gain_pct(), 800);
    assert_eq!(recorder.mic_gain_pct(), 400);
    assert!(recorder.set_track_gain("unknown", 100).is_err());

    // Hot-update gain, fitting clip window, and cooldown WITHOUT restart
    let mut hot: PrisSettings = settings.clone();
    hot.game_audio_gain_pct = 250;
    hot.mic_audio_gain_pct = 175;
    hot.clip_window.pre_roll_sec = 20;
    hot.clip_window.post_roll_sec = 5;
    hot.clip_cooldown_ms = 2500;
    let restarted = recorder.apply_settings(&hot).unwrap();
    assert!(!restarted, "hot settings within buffer capacity must not restart active pipeline");
    assert_eq!(recorder.game_gain_pct(), 250);
    assert_eq!(recorder.mic_gain_pct(), 175);
    assert_eq!(recorder.clip_cooldown_ms(), 2500);
    assert!(recorder.is_recording());
    assert!(drain_events(&mut rx)
        .iter()
        .all(|e| !matches!(e, PrisEvent::StateChanged { state: RecorderStateKind::Idle, .. })));

    // Growing clip window beyond current buffer capacity triggers a clean resize restart
    let mut grown = hot.clone();
    grown.clip_window.pre_roll_sec = 120;
    grown.clip_window.post_roll_sec = 10;
    db.save_settings(&grown).unwrap();
    let restarted_resize = recorder.apply_settings(&grown).unwrap();
    assert!(restarted_resize, "growing clip window past buffer capacity must restart to resize");
    assert!(recorder.is_recording());

    // Disk low guard blocks save_clip cleanly
    let disk = Arc::new(MockDiskSpaceProvider::new(Some(LOW_DISK_BLOCK_BYTES - 10)));
    recorder.set_disk_provider(disk.clone());
    let err = recorder.save_clip(SaveClipParams::default()).unwrap_err();
    assert!(matches!(err, RecorderError::NotReady(_)));
    assert!(drain_events(&mut rx)
        .iter()
        .any(|e| matches!(e, PrisEvent::DiskLow { .. })));

    // Restart-requiring setting change cleanly restarts active recording
    disk.set_bytes(Some(50 * 1024 * 1024 * 1024));
    let mut cold = hot.clone();
    cold.video_fps = 30;
    db.save_settings(&cold).unwrap();
    let restarted2 = recorder.apply_settings(&cold).unwrap();
    assert!(restarted2, "changing video_fps must restart active pipeline");
    assert!(recorder.is_recording());

    // Verify pinned target clear semantics
    let sm_dummy = {
        let scanner = Arc::new(MockWindowScanner::new(Vec::new()));
        let preflight = Arc::new(MockPreflightInspector::new(healthy_report()));
        let (stx, _srx) = broadcast::channel(8);
        let mut sm = RecordingStateMachine::new(
            test_matcher(),
            scanner,
            preflight,
            disk,
            Arc::new(MockRecorder::default()),
            Arc::clone(&db),
            stx,
        );
        sm.set_pinned_target(PinnedTarget {
            pid: Some(777),
            ..Default::default()
        });
        assert_eq!(sm.pinned_target().and_then(|p| p.pid), Some(777));
        sm.set_pinned_target(PinnedTarget {
            clear: true,
            ..Default::default()
        });
        assert!(sm.pinned_target().is_none());
        sm
    };
    assert_eq!(sm_dummy.state(), RecorderStateKind::Idle);

    recorder.stop().unwrap();
}

#[test]
fn apply_gain_i16_passthrough_silence_and_clamped_boost() {
    let input = vec![0i16, 1000, -1000, 10_000, -10_000, i16::MAX, i16::MIN];

    // 100% passthrough
    assert_eq!(apply_gain_i16(&input, 100), input);

    // 0% silence
    assert_eq!(apply_gain_i16(&input, 0), vec![0i16; input.len()]);

    // 400% boost with saturation clamping
    let boosted = apply_gain_i16(&input, 400);
    assert_eq!(
        boosted,
        vec![0, 4000, -4000, i16::MAX, i16::MIN, i16::MAX, i16::MIN]
    );
}
