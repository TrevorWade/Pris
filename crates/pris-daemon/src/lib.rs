pub mod config;
pub mod db;
pub mod hotkey;
pub mod logging;
pub mod media_http;
pub mod os_guards;
pub mod recorder;
pub mod server;
pub mod sound;
pub mod state_machine;

use crate::config::DaemonConfig;
use crate::db::Database;
use crate::hotkey::HotkeyManager;
use crate::media_http::run_media_http_server;
use crate::os_guards::{OsLifecycleEvent, OsLifecycleMonitor, Win32DiskSpaceProvider};
use crate::recorder::{MediaRecorderController, RecorderController};
use crate::server::{run_ws_server, AppState, DEFAULT_EVENT_CHANNEL_CAPACITY};
use crate::state_machine::RecordingStateMachine;
use anyhow::Context;
use chrono::Utc;
use pris_ipc::{
    read_runtime_info, remove_runtime_info, write_runtime_info, DaemonRuntimeInfo, PrisEvent,
    SaveClipParams,
};
use pris_tracker::{
    load_default_catalog_and_blocklist, GameMatcher, Win32PreflightInspector, Win32WindowScanner,
};
use rand::RngCore;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

const STATE_MACHINE_TICK_INTERVAL: Duration = Duration::from_millis(1500);

pub struct DaemonHandle {
    pub addr: SocketAddr,
    pub runtime_info: DaemonRuntimeInfo,
    pub db: Arc<Database>,
    pub recorder: Arc<dyn RecorderController>,
    pub state_machine: Arc<Mutex<RecordingStateMachine>>,
    pub events_tx: broadcast::Sender<PrisEvent>,
    pub shutdown_tx: watch::Sender<bool>,
    pub join_handle: JoinHandle<()>,
}

impl DaemonHandle {
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.join_handle.await;
    }
}

fn generate_session_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub async fn start_daemon(config: DaemonConfig) -> anyhow::Result<DaemonHandle> {
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("failed to create data dir {}", config.data_dir.display()))?;
    let db = Arc::new(Database::open(&config.db_path()).context("failed to open SQLite DB")?);
    let _ = db.load_or_init_settings()?;
    let (events_tx, _) = broadcast::channel::<PrisEvent>(DEFAULT_EVENT_CHANNEL_CAPACITY);
    let recorder: Arc<dyn RecorderController> = Arc::new(MediaRecorderController::new(
        Arc::clone(&db),
        events_tx.clone(),
        config.synthetic,
        config.data_dir.clone(),
    ));
    start_daemon_inner(config, db, recorder, events_tx).await
}

pub async fn start_daemon_with_recorder(
    config: DaemonConfig,
    recorder: Arc<dyn RecorderController>,
    events_tx: broadcast::Sender<PrisEvent>,
) -> anyhow::Result<DaemonHandle> {
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("failed to create data dir {}", config.data_dir.display()))?;

    let db = Arc::new(Database::open(&config.db_path()).context("failed to open SQLite DB")?);
    let _ = db.load_or_init_settings()?;
    start_daemon_inner(config, db, recorder, events_tx).await
}

pub fn spawn_clip_hotkey(
    keybind: String,
    recorder: Arc<dyn RecorderController>,
) -> Option<HotkeyManager> {
    let last_trigger: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let debounce = Duration::from_millis(500);
    match HotkeyManager::spawn(keybind.clone(), move || {
        let should_fire = match last_trigger.lock() {
            Ok(mut guard) => {
                let now = Instant::now();
                match *guard {
                    Some(prev) if now.duration_since(prev) < debounce => false,
                    _ => {
                        *guard = Some(now);
                        true
                    }
                }
            }
            Err(err) => {
                warn!("Hotkey debounce mutex poisoned: {err}");
                false
            }
        };
        if !should_fire {
            return;
        }
        let rec_task = Arc::clone(&recorder);
        if let Err(err) = std::thread::Builder::new()
            .name("pris-hotkey-clip".to_string())
            .spawn(move || {
                if let Err(err) = rec_task.save_clip(SaveClipParams::default()) {
                    warn!("Hotkey save_clip failed: {err}");
                }
            })
        {
            warn!("Failed to spawn hotkey save_clip thread: {err}");
        }
    }) {
        Ok(mgr) => Some(mgr),
        Err(err) => {
            warn!("Global hotkey '{keybind}' unavailable: {err}");
            None
        }
    }
}

async fn start_daemon_inner(
    config: DaemonConfig,
    db: Arc<Database>,
    recorder: Arc<dyn RecorderController>,
    events_tx: broadcast::Sender<PrisEvent>,
) -> anyhow::Result<DaemonHandle> {
    let settings = db.load_or_init_settings()?;
    let bind_addr = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("failed to bind {bind_addr}"))?;
    let addr = listener.local_addr()?;

    let media_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("failed to bind localhost media HTTP server")?;
    let media_port = media_listener.local_addr()?.port();
    let media_base_url = format!("http://127.0.0.1:{media_port}");

    let token = generate_session_token();
    let version = env!("CARGO_PKG_VERSION").to_string();
    let runtime_info = DaemonRuntimeInfo {
        pid: std::process::id(),
        port: addr.port(),
        ws_url: format!("ws://127.0.0.1:{}", addr.port()),
        token: token.clone(),
        version: version.clone(),
        started_at: Utc::now().to_rfc3339(),
        media_port: Some(media_port),
        media_base_url: Some(media_base_url.clone()),
    };

    write_runtime_info(&config.data_dir, &runtime_info)
        .context("failed to write daemon.json runtime info")?;

    let hotkey_enabled = config.hotkey.is_some();
    let hotkey = if let Some(ref fallback_keybind) = config.hotkey {
        let keybind = if !settings.clip_hotkey.trim().is_empty() {
            settings.clip_hotkey.clone()
        } else {
            fallback_keybind.clone()
        };
        spawn_clip_hotkey(keybind, Arc::clone(&recorder))
    } else {
        None
    };
    let hotkey_mgr = Arc::new(Mutex::new(hotkey));

    let (catalog, blocklist) = load_default_catalog_and_blocklist();
    if let Err(err) = db.sync_games(&catalog) {
        warn!("Failed to sync games catalog to SQLite: {err}");
    }
    match db.prune_missing_files() {
        Ok(pruned) if pruned > 0 => {
            info!(pruned, "Pruned clip records whose files no longer exist on disk");
        }
        Ok(_) => {}
        Err(err) => {
            warn!("Failed to prune missing clip records on startup: {err}");
        }
    }
    let matcher = GameMatcher::new(catalog, blocklist);
    let state_machine = Arc::new(Mutex::new(RecordingStateMachine::new(
        matcher,
        Arc::new(Win32WindowScanner),
        Arc::new(Win32PreflightInspector),
        Arc::new(Win32DiskSpaceProvider),
        Arc::clone(&recorder),
        Arc::clone(&db),
        events_tx.clone(),
    )));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let media_token = token.clone();
    let state = Arc::new(AppState {
        token,
        version,
        started_at: Instant::now(),
        db: Arc::clone(&db),
        data_dir: config.data_dir.clone(),
        recorder: Arc::clone(&recorder),
        events_tx: events_tx.clone(),
        shutdown_tx: shutdown_tx.clone(),
        hotkey_mgr: Arc::clone(&hotkey_mgr),
        hotkey_enabled,
        state_machine: Arc::clone(&state_machine),
    });

    let media_db = Arc::clone(&db);
    let media_data_dir = config.data_dir.clone();
    let media_shutdown_rx = shutdown_rx.clone();
    let media_task = tokio::spawn(async move {
        run_media_http_server(
            media_listener,
            media_token,
            media_db,
            media_data_dir,
            media_shutdown_rx,
        )
        .await;
    });

    // Spawn auto-detection state machine loop + OS lifecycle monitor only in non-synthetic mode.
    let sm_task = if !config.synthetic {
        let sm_ref = Arc::clone(&state_machine);
        let mut sm_shutdown_rx = shutdown_rx.clone();
        let (os_tx, mut os_rx) = mpsc::unbounded_channel::<OsLifecycleEvent>();
        let os_monitor = match OsLifecycleMonitor::spawn(os_tx) {
            Ok(m) => Some(m),
            Err(err) => {
                warn!("OS lifecycle monitor unavailable: {err}");
                None
            }
        };
        Some(tokio::spawn(async move {
            let start = tokio::time::Instant::now() + STATE_MACHINE_TICK_INTERVAL;
            let mut ticker = tokio::time::interval_at(start, STATE_MACHINE_TICK_INTERVAL);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let sm = Arc::clone(&sm_ref);
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(mut guard) = sm.lock() {
                                guard.tick();
                            }
                        }).await;
                    }
                    Some(ev) = os_rx.recv() => {
                        let sm = Arc::clone(&sm_ref);
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(mut guard) = sm.lock() {
                                guard.handle_os_event(ev);
                            }
                        }).await;
                    }
                    _ = sm_shutdown_rx.changed() => {
                        if *sm_shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            if let Some(monitor) = os_monitor {
                monitor.shutdown();
            }
        }))
    } else {
        None
    };

    let data_dir = config.data_dir.clone();
    let rec_for_shutdown = Arc::clone(&recorder);
    let hk_for_shutdown = Arc::clone(&hotkey_mgr);
    let join_handle = tokio::spawn(async move {
        run_ws_server(listener, state, shutdown_rx).await;
        let _ = media_task.await;
        if let Some(task) = sm_task {
            let _ = task.await;
        }
        let hk_opt = hk_for_shutdown.lock().ok().and_then(|mut g| g.take());
        if let Some(hk) = hk_opt {
            hk.shutdown();
        }
        match tokio::task::spawn_blocking(move || rec_for_shutdown.stop()).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => warn!("Recorder stop failed on shutdown: {err}"),
            Err(err) => warn!("Recorder stop task failed on shutdown: {err}"),
        }
        let my_pid = std::process::id();
        match read_runtime_info(&data_dir) {
            Ok(info) if info.pid == my_pid => {
                if let Err(err) = remove_runtime_info(&data_dir) {
                    warn!("Failed to remove daemon.json on shutdown: {err}");
                }
            }
            Ok(info) => {
                info!(
                    owner_pid = info.pid,
                    my_pid,
                    "Skipping daemon.json removal on shutdown; file belongs to another PID"
                );
            }
            Err(_) => {}
        }
    });

    info!(addr = %addr, media_url = %media_base_url, data_dir = %config.data_dir.display(), "pris-daemon started");

    Ok(DaemonHandle {
        addr,
        runtime_info,
        db,
        recorder,
        state_machine,
        events_tx,
        shutdown_tx,
        join_handle,
    })
}
