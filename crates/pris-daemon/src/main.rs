use anyhow::{anyhow, Context};
use clap::{Parser, Subcommand};
use futures_util::{SinkExt, StreamExt};
use pris_daemon::config::DaemonConfig;
use pris_daemon::hotkey::DEFAULT_CLIP_KEYBIND;
use pris_daemon::logging::init_logging;
use pris_daemon::start_daemon;
use pris_ipc::{default_data_dir, read_runtime_info, JsonRpcRequest, JsonRpcResponse, SaveClipParams};
use std::path::PathBuf;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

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
        #[arg(long, default_value = DEFAULT_CLIP_KEYBIND)]
        hotkey: String,
        #[arg(long, default_value_t = false)]
        no_hotkey: bool,
        #[arg(long, default_value_t = false)]
        synthetic: bool,
    },
    /// Start recording on a running pris-daemon instance
    Start {
        #[arg(long, default_value_t = false)]
        synthetic: bool,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Stop recording on a running pris-daemon instance
    Stop {
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Save a clip with optional pre-roll and post-roll overrides
    Clip {
        #[arg(long)]
        pre: Option<u32>,
        #[arg(long)]
        post: Option<u32>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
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

async fn send_daemon_rpc(
    data_dir: PathBuf,
    method: &str,
    params: Option<serde_json::Value>,
) -> anyhow::Result<()> {
    let info = read_runtime_info(&data_dir)
        .with_context(|| format!("failed to read daemon.json in {}", data_dir.display()))?;

    let mut request = info
        .ws_url
        .clone()
        .into_client_request()
        .context("invalid daemon ws_url")?;
    let bearer = HeaderValue::from_str(&format!("Bearer {}", info.token))
        .context("invalid daemon token header")?;
    request.headers_mut().insert("Authorization", bearer);

    let (mut ws, _) = connect_async(request)
        .await
        .context("failed to connect to pris-daemon WebSocket")?;

    let req = JsonRpcRequest::new(1, method, params);
    ws.send(Message::Text(serde_json::to_string(&req)?.into()))
        .await
        .with_context(|| format!("failed to send {method} request"))?;

    while let Some(msg_res) = ws.next().await {
        let msg = msg_res.context("WebSocket read error")?;
        match msg {
            Message::Text(text) => {
                // Skip interleaved server notifications (events.*)
                if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(&text) {
                    if resp.id == serde_json::json!(1) {
                        let _ = ws.close(None).await;
                        if let Some(err) = resp.error {
                            return Err(anyhow!("{method} failed ({}): {}", err.code, err.message));
                        }
                        let result = resp.result.unwrap_or(serde_json::Value::Null);
                        println!("{}", serde_json::to_string_pretty(&result)?);
                        return Ok(());
                    }
                }
            }
            Message::Ping(data) => {
                let _ = ws.send(Message::Pong(data)).await;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    Err(anyhow!("daemon closed connection before replying to {method}"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Run {
        port: 0,
        data_dir: None,
        hotkey: DEFAULT_CLIP_KEYBIND.to_string(),
        no_hotkey: false,
        synthetic: false,
    }) {
        Command::Run {
            port,
            data_dir,
            hotkey,
            no_hotkey,
            synthetic,
        } => {
            let config = DaemonConfig {
                host: "127.0.0.1".to_string(),
                port,
                data_dir: data_dir.unwrap_or_else(default_data_dir),
                hotkey: if no_hotkey { None } else { Some(hotkey) },
                synthetic,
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
        Command::Start {
            synthetic,
            data_dir,
        } => {
            let dir = data_dir.unwrap_or_else(default_data_dir);
            let params = if synthetic {
                Some(serde_json::json!({ "synthetic": true }))
            } else {
                None
            };
            send_daemon_rpc(dir, "recorder.start", params).await
        }
        Command::Stop { data_dir } => {
            let dir = data_dir.unwrap_or_else(default_data_dir);
            send_daemon_rpc(dir, "recorder.stop", None).await
        }
        Command::Clip {
            pre,
            post,
            label,
            data_dir,
        } => {
            let dir = data_dir.unwrap_or_else(default_data_dir);
            let params = SaveClipParams {
                pre_roll_sec: pre,
                post_roll_sec: post,
                label,
            };
            send_daemon_rpc(dir, "recorder.saveClip", Some(serde_json::to_value(&params)?)).await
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
