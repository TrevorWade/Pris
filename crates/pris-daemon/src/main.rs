use clap::{Parser, Subcommand};
use pris_daemon::config::DaemonConfig;
use pris_daemon::logging::init_logging;
use pris_daemon::start_daemon;
use pris_ipc::default_data_dir;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "pris-daemon", version, about = "Pris local background recorder daemon")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the background JSON-RPC WebSocket daemon
    Run {
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Save a clip with optional pre-roll and post-roll overrides (wired in Phase 1)
    Clip {
        #[arg(long)]
        pre: Option<u32>,
        #[arg(long)]
        post: Option<u32>,
    },
    /// Add a bookmark to the active full-session recording (wired in Phase 4)
    Bookmark {
        #[arg(long)]
        label: Option<String>,
    },
    /// Toggle full-session recording (wired in Phase 4)
    ToggleSession,
    /// Toggle microphone mute (wired in Phase 6)
    ToggleMic,
    /// Publish the most recent clip via the configured share provider (wired in Phase 5)
    ShareLast,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Run {
        port: 0,
        data_dir: None,
    }) {
        Command::Run { port, data_dir } => {
            let config = DaemonConfig {
                host: "127.0.0.1".to_string(),
                port,
                data_dir: data_dir.unwrap_or_else(default_data_dir),
            };
            let _log_guard = init_logging(&config.logs_dir());
            let handle = start_daemon(config).await?;
            let shutdown_tx = handle.shutdown_tx.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    let _ = shutdown_tx.send(true);
                }
            });
            let _ = handle.join_handle.await;
            Ok(())
        }
        Command::Clip { pre, post } => {
            println!("clip command queued (Phase 1 stub): pre={pre:?}, post={post:?}");
            Ok(())
        }
        Command::Bookmark { label } => {
            println!("bookmark command queued (Phase 4 stub): label={label:?}");
            Ok(())
        }
        Command::ToggleSession => {
            println!("toggle-session command queued (Phase 4 stub)");
            Ok(())
        }
        Command::ToggleMic => {
            println!("toggle-mic command queued (Phase 6 stub)");
            Ok(())
        }
        Command::ShareLast => {
            println!("share-last command queued (Phase 5 stub)");
            Ok(())
        }
    }
}
