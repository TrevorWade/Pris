pub mod config;
pub mod db;
pub mod logging;
pub mod server;

use crate::config::DaemonConfig;
use crate::db::Database;
use crate::server::{run_ws_server, AppState};
use anyhow::Context;
use chrono::Utc;
use pris_ipc::{remove_runtime_info, write_runtime_info, DaemonRuntimeInfo};
use rand::RngCore;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::info;

pub struct DaemonHandle {
    pub addr: SocketAddr,
    pub runtime_info: DaemonRuntimeInfo,
    pub db: Arc<Database>,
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

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = Arc::new(AppState {
        token,
        version,
        started_at: Instant::now(),
        db: Arc::clone(&db),
        shutdown_tx: shutdown_tx.clone(),
    });

    let data_dir = config.data_dir.clone();
    let join_handle = tokio::spawn(async move {
        run_ws_server(listener, state, shutdown_rx).await;
        if let Err(err) = remove_runtime_info(&data_dir) {
            tracing::warn!("Failed to remove daemon.json on shutdown: {err}");
        }
    });

    info!(addr = %addr, data_dir = %config.data_dir.display(), "pris-daemon started");

    Ok(DaemonHandle {
        addr,
        runtime_info,
        db,
        shutdown_tx,
        join_handle,
    })
}
