use crate::db::Database;
use futures_util::{SinkExt, StreamExt};
use pris_ipc::protocol::error_codes;
use pris_ipc::{
    extract_bearer_token, DaemonHealthResponse, DaemonStatusResponse, DaemonVersionResponse,
    JsonRpcError, JsonRpcRequest, JsonRpcResponse, PrisSettings, RecorderStateKind,
    IPC_PROTOCOL_VERSION,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Instant;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub struct AppState {
    pub token: String,
    pub version: String,
    pub started_at: Instant,
    pub db: Arc<Database>,
    pub shutdown_tx: watch::Sender<bool>,
}

pub async fn run_ws_server(
    listener: TcpListener,
    state: Arc<AppState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(stream, peer, st).await;
                        });
                    }
                    Err(err) => {
                        warn!("WebSocket accept error: {err}");
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("WebSocket server shutting down");
                    break;
                }
            }
        }
    }
}

async fn handle_connection(stream: TcpStream, peer: std::net::SocketAddr, state: Arc<AppState>) {
    let expected_token = state.token.clone();
    let ws_stream = match accept_hdr_async(stream, |req: &Request, res: Response| {
        let auth_header = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        let query = req.uri().query();
        match extract_bearer_token(auth_header, query) {
            Some(tok) if tok == expected_token => Ok(res),
            _ => {
                let mut err_res = ErrorResponse::new(Some("Unauthorized".to_string()));
                *err_res.status_mut() = StatusCode::UNAUTHORIZED;
                Err(err_res)
            }
        }
    })
    .await
    {
        Ok(ws) => ws,
        Err(err) => {
            debug!("Rejected WebSocket handshake from {peer}: {err}");
            return;
        }
    };

    debug!("Authenticated WebSocket client connected: {peer}");
    let (mut sink, mut source) = ws_stream.split();

    while let Some(msg_res) = source.next().await {
        let msg = match msg_res {
            Ok(m) => m,
            Err(err) => {
                debug!("WebSocket read error from {peer}: {err}");
                break;
            }
        };

        match msg {
            Message::Text(text) => {
                let response = dispatch_text(&text, &state);
                if let Ok(payload) = serde_json::to_string(&response) {
                    if sink.send(Message::Text(payload.into())).await.is_err() {
                        break;
                    }
                }
            }
            Message::Ping(data) => {
                if sink.send(Message::Pong(data)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    debug!("WebSocket client disconnected: {peer}");
}

fn dispatch_text(raw: &str, state: &AppState) -> JsonRpcResponse {
    let req: JsonRpcRequest = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(err) => {
            return JsonRpcResponse::err(
                Value::Null,
                JsonRpcError::new(error_codes::PARSE_ERROR, format!("Parse error: {err}")),
            );
        }
    };

    let id = req.id.clone();
    match req.method.as_str() {
        "daemon.version" => {
            let payload = DaemonVersionResponse {
                version: state.version.clone(),
                protocol_version: IPC_PROTOCOL_VERSION,
                platform: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                pid: std::process::id(),
            };
            to_ok_response(id, &payload)
        }
        "daemon.status" => {
            let payload = DaemonStatusResponse {
                state: RecorderStateKind::Idle,
                active_game: None,
                uptime_sec: state.started_at.elapsed().as_secs(),
                fps: 0.0,
                dropped_frames: 0,
            };
            to_ok_response(id, &payload)
        }
        "daemon.health" => match state.db.schema_version() {
            Ok(schema_version) => to_ok_response(
                id,
                &DaemonHealthResponse {
                    ok: true,
                    db_ready: true,
                    schema_version,
                },
            ),
            Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
        },
        "daemon.shutdown" => {
            let _ = state.shutdown_tx.send(true);
            JsonRpcResponse::ok(id, serde_json::json!({ "shuttingDown": true }))
        }
        "settings.get" => match state.db.load_or_init_settings() {
            Ok(settings) => to_ok_response(id, &settings),
            Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
        },
        "settings.update" => {
            let params = match req.params {
                Some(p) => p,
                None => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params("settings.update requires params object"),
                    );
                }
            };
            let settings: PrisSettings = match serde_json::from_value(params) {
                Ok(s) => s,
                Err(err) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(format!("Invalid settings: {err}")),
                    );
                }
            };
            match state.db.save_settings(&settings) {
                Ok(()) => to_ok_response(id, &settings),
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        other => JsonRpcResponse::err(id, JsonRpcError::method_not_found(other)),
    }
}

fn to_ok_response<T: serde::Serialize>(id: Value, value: &T) -> JsonRpcResponse {
    match serde_json::to_value(value) {
        Ok(v) => JsonRpcResponse::ok(id, v),
        Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
    }
}
