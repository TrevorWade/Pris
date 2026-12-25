pub mod config;
pub mod db;
pub mod hotkey;
pub mod logging;
pub mod recorder;
pub mod server;
pub mod sound;

use crate::config::DaemonConfig;
use crate::db::Database;
use crate::hotkey::HotkeyManager;
use crate::recorder::{MediaRecorderController, RecorderController};
use crate::server::{run_ws_server, AppState, DEFAULT_EVENT_CHANNEL_CAPACITY};
use anyhow::Context;
use chrono::Utc;
use pris_ipc::{
    read_runtime_info, remove_runtime_info, write_runtime_info, DaemonRuntimeInfo, PrisEvent,
    SaveClipParams,
};
use rand::RngCore;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub struct DaemonHandle {
    pub addr: SocketAddr,
    pub runtime_info: DaemonRuntimeInfo,
    pub db: Arc<Database>,
    pub recorder: Arc<dyn RecorderController>,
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

async fn start_daemon_inner(
    config: DaemonConfig,
    db: Arc<Database>,
    recorder: Arc<dyn RecorderController>,
    events_tx: broadcast::Sender<PrisEvent>,
) -> anyhow::Result<DaemonHandle> {

    let bind_addr = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("failed to bind {bind_addr}"))?;
    let addr = listener.local_addr()?;

    let token = generate_session_token();
    let version = env!("CARGO_PKG_VERSION").to_string();
    let runtime_info = DaemonRuntimeInfo {
        pid: std::process::id(),
        port: addr.port(),
        ws_url: format!("ws://127.0.0.1:{}", addr.port()),
        token: token.clone(),
        version: version.clone(),
        started_at: Utc::now().to_rfc3339(),
    };

    write_runtime_info(&config.data_dir, &runtime_info)
        .context("failed to write daemon.json runtime info")?;

    let hotkey = if let Some(ref keybind) = config.hotkey {
        let rec = Arc::clone(&recorder);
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
            let rec_task = Arc::clone(&rec);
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
    } else {
        None
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = Arc::new(AppState {
        token,
        version,
        started_at: Instant::now(),
        db: Arc::clone(&db),
        recorder: Arc::clone(&recorder),
        events_tx: events_tx.clone(),
        shutdown_tx: shutdown_tx.clone(),
    });

    let data_dir = config.data_dir.clone();
    let rec_for_shutdown = Arc::clone(&recorder);
    let join_handle = tokio::spawn(async move {
        run_ws_server(listener, state, shutdown_rx).await;
        if let Some(hk) = hotkey {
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

    info!(addr = %addr, data_dir = %config.data_dir.display(), "pris-daemon started");

    Ok(DaemonHandle {
        addr,
        runtime_info,
        db,
        recorder,
        events_tx,
        shutdown_tx,
        join_handle,
    })
}
