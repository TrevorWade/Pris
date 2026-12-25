use crate::db::Database;
use crate::hotkey::HotkeyManager;
use crate::recorder::{RecorderController, RecorderError, StartRecorderParams};
use crate::spawn_clip_hotkey;
use crate::state_machine::{PinnedTarget, RecordingStateMachine};
use futures_util::{SinkExt, StreamExt};
use pris_ipc::protocol::error_codes;
use pris_ipc::{
    extract_bearer_token, DaemonHealthResponse, DaemonStatusResponse, DaemonVersionResponse,
    JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, PrisEvent, PrisSettings,
    SaveClipParams, IPC_PROTOCOL_VERSION,
};
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;

pub struct AppState {
    pub token: String,
    pub version: String,
    pub started_at: Instant,
    pub db: Arc<Database>,
    pub recorder: Arc<dyn RecorderController>,
    pub events_tx: broadcast::Sender<PrisEvent>,
    pub shutdown_tx: watch::Sender<bool>,
    pub hotkey_mgr: Arc<Mutex<Option<HotkeyManager>>>,
    pub hotkey_enabled: bool,
    pub state_machine: Arc<Mutex<RecordingStateMachine>>,
}

pub fn event_notification_method(event: &PrisEvent) -> &'static str {
    match event {
        PrisEvent::StateChanged { .. } => "events.stateChanged",
        PrisEvent::ClipPending { .. } => "events.clipPending",
        PrisEvent::ClipSaved { .. } => "events.clipSaved",
        PrisEvent::BookmarkAdded { .. } => "events.bookmarkAdded",
        PrisEvent::SharePublished { .. } => "events.sharePublished",
        PrisEvent::ShareRevoked { .. } => "events.shareRevoked",
        PrisEvent::MicMuteChanged { .. } => "events.micMuteChanged",
        PrisEvent::DiskLow { .. } => "events.diskLow",
        PrisEvent::GpuOverload { .. } => "events.gpuOverload",
        PrisEvent::TargetDetected { .. } => "events.targetDetected",
        PrisEvent::TargetBlocked { .. } => "events.targetBlocked",
        PrisEvent::PipelineStats { .. } => "events.pipelineStats",
    }
}

pub fn event_to_notification(event: &PrisEvent) -> Option<String> {
    let params = match serde_json::to_value(event) {
        Ok(v) => v,
        Err(err) => {
            warn!("Failed to serialize event payload: {err}");
            return None;
        }
    };
    let notification = JsonRpcNotification::new(event_notification_method(event), Some(params));
    match serde_json::to_string(&notification) {
        Ok(s) => Some(s),
        Err(err) => {
            warn!("Failed to serialize event notification: {err}");
            None
        }
    }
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
    let mut events_rx = state.events_tx.subscribe();
    let (rpc_tx, mut rpc_rx) = mpsc::unbounded_channel::<String>();
    let (mut sink, mut source) = ws_stream.split();

    loop {
        tokio::select! {
            msg_opt = source.next() => {
                let msg = match msg_opt {
                    Some(Ok(m)) => m,
                    Some(Err(err)) => {
                        debug!("WebSocket read error from {peer}: {err}");
                        break;
                    }
                    None => break,
                };

                match msg {
                    Message::Text(text) => {
                        let st = Arc::clone(&state);
                        let tx = rpc_tx.clone();
                        dispatch_async(text.to_string(), st, tx);
                    }
                    Message::Ping(data) => {
                        if let Err(err) = sink.send(Message::Pong(data)).await {
                            warn!("WebSocket Pong send error to {peer}: {err}");
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            Some(payload) = rpc_rx.recv() => {
                if let Err(err) = sink.send(Message::Text(payload.into())).await {
                    warn!("WebSocket RPC response send error to {peer}: {err}");
                    break;
                }
            }
            ev_res = events_rx.recv() => {
                match ev_res {
                    Ok(ev) => {
                        if let Some(payload) = event_to_notification(&ev) {
                            if let Err(err) = sink.send(Message::Text(payload.into())).await {
                                warn!("WebSocket event send error to {peer}: {err}");
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!("WS client {peer} lagged behind event broadcast by {skipped} events");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    debug!("WebSocket client disconnected: {peer}");
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListClipsParams {
    limit: Option<u32>,
    offset: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetClipParams {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetTrackGainParams {
    track: String,
    gain_pct: u32,
}

fn send_rpc_response(tx: &mpsc::UnboundedSender<String>, response: &JsonRpcResponse) {
    match serde_json::to_string(response) {
        Ok(payload) => {
            if tx.send(payload).is_err() {
                debug!("WS client disconnected before RPC response could be delivered");
            }
        }
        Err(err) => {
            warn!("Failed to serialize JSON-RPC response: {err}");
        }
    }
}

fn dispatch_async(raw: String, state: Arc<AppState>, tx: mpsc::UnboundedSender<String>) {
    let req: JsonRpcRequest = match serde_json::from_str(&raw) {
        Ok(r) => r,
        Err(err) => {
            warn!("JSON-RPC parse error: {err}");
            let resp = JsonRpcResponse::err(
                Value::Null,
                JsonRpcError::new(error_codes::PARSE_ERROR, format!("Parse error: {err}")),
            );
            send_rpc_response(&tx, &resp);
            return;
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
            send_rpc_response(&tx, &to_ok_response(id, &payload));
        }
        "daemon.status" => {
            let stats = state.recorder.stats();
            let payload = DaemonStatusResponse {
                state: stats.state,
                active_game: stats.active_game,
                uptime_sec: state.started_at.elapsed().as_secs(),
                fps: stats.encode_fps,
                dropped_frames: stats.dropped_frames,
            };
            send_rpc_response(&tx, &to_ok_response(id, &payload));
        }
        "daemon.shutdown" => {
            let _ = state.shutdown_tx.send(true);
            send_rpc_response(
                &tx,
                &JsonRpcResponse::ok(id, serde_json::json!({ "shuttingDown": true })),
            );
        }
        "recorder.getStats" => {
            send_rpc_response(&tx, &to_ok_response(id, &state.recorder.stats()));
        }
        "daemon.health"
        | "settings.get"
        | "settings.update"
        | "recorder.start"
        | "recorder.stop"
        | "recorder.saveClip"
        | "recorder.setTarget"
        | "audio.listDevices"
        | "audio.listProcessSessions"
        | "audio.setTrackGain"
        | "library.listClips"
        | "library.getClip" => {
            let method = req.method.clone();
            tokio::spawn(async move {
                let res = tokio::task::spawn_blocking(move || dispatch_blocking(req, &state)).await;
                let response = match res {
                    Ok(resp) => resp,
                    Err(err) => {
                        warn!(method = %method, "Blocking RPC task panicked or failed to join: {err}");
                        JsonRpcResponse::err(
                            id,
                            JsonRpcError::internal(format!("RPC task failed: {err}")),
                        )
                    }
                };
                send_rpc_response(&tx, &response);
            });
        }
        other => {
            warn!(method = %other, "Unknown JSON-RPC method");
            send_rpc_response(
                &tx,
                &JsonRpcResponse::err(id, JsonRpcError::method_not_found(other)),
            );
        }
    }
}

fn dispatch_blocking(req: JsonRpcRequest, state: &AppState) -> JsonRpcResponse {
    let id = req.id.clone();
    let method = req.method.clone();
    let response = match method.as_str() {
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
            let prev_hotkey = state.db.load_or_init_settings().ok().map(|s| s.clip_hotkey);
            match state.db.save_settings(&settings) {
                Ok(()) => {
                    if let Err(err) = state.recorder.apply_settings(&settings) {
                        warn!("Failed to apply updated settings to recorder: {err}");
                    }
                    if state.hotkey_enabled
                        && prev_hotkey.as_deref() != Some(settings.clip_hotkey.as_str())
                    {
                        if let Ok(mut guard) = state.hotkey_mgr.lock() {
                            if let Some(old) = guard.take() {
                                old.shutdown();
                            }
                            if !settings.clip_hotkey.trim().is_empty() {
                                *guard = spawn_clip_hotkey(
                                    settings.clip_hotkey.clone(),
                                    Arc::clone(&state.recorder),
                                );
                            }
                        }
                    }
                    to_ok_response(id, &settings)
                }
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        "recorder.start" => {
            let params: StartRecorderParams = match parse_optional_params(req.params) {
                Ok(p) => p,
                Err(err) => return JsonRpcResponse::err(id, err),
            };
            if let Ok(mut sm) = state.state_machine.lock() {
                sm.set_manual_override(true);
            }
            match state.recorder.start(params) {
                Ok(stats) => to_ok_response(id, &stats),
                Err(err) => {
                    if !state.recorder.is_recording() {
                        if let Ok(mut sm) = state.state_machine.lock() {
                            sm.set_manual_override(false);
                        }
                    }
                    JsonRpcResponse::err(id, recorder_error_to_rpc(err))
                }
            }
        }
        "recorder.stop" => {
            // Keep state_machine lock across stop so background tick() cannot restart mid-stop.
            let _sm_guard = state.state_machine.lock();
            if let Ok(mut sm) = _sm_guard {
                sm.set_manual_override(false);
                match state.recorder.stop() {
                    Ok(res) => to_ok_response(id, &res),
                    Err(err) => JsonRpcResponse::err(id, recorder_error_to_rpc(err)),
                }
            } else {
                match state.recorder.stop() {
                    Ok(res) => to_ok_response(id, &res),
                    Err(err) => JsonRpcResponse::err(id, recorder_error_to_rpc(err)),
                }
            }
        }
        "recorder.saveClip" => {
            let params: SaveClipParams = match parse_optional_params(req.params) {
                Ok(p) => p,
                Err(err) => return JsonRpcResponse::err(id, err),
            };
            match state.recorder.save_clip(params) {
                Ok(res) => to_ok_response(id, &res),
                Err(err) => JsonRpcResponse::err(id, recorder_error_to_rpc(err)),
            }
        }
        "recorder.setTarget" => {
            let params: PinnedTarget = match parse_optional_params(req.params) {
                Ok(p) => p,
                Err(err) => return JsonRpcResponse::err(id, err),
            };
            let pinned = match state.state_machine.lock() {
                Ok(mut sm) => {
                    sm.set_pinned_target(params);
                    sm.pinned_target().cloned()
                }
                Err(_) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::internal("state machine mutex poisoned"),
                    );
                }
            };
            to_ok_response(id, &serde_json::json!({ "pinned": pinned }))
        }
        "audio.listDevices" => match state.recorder.list_audio_devices() {
            Ok(devices) => to_ok_response(id, &devices),
            Err(err) => JsonRpcResponse::err(id, recorder_error_to_rpc(err)),
        },
        "audio.listProcessSessions" => match state.recorder.list_process_sessions() {
            Ok(sessions) => to_ok_response(id, &sessions),
            Err(err) => JsonRpcResponse::err(id, recorder_error_to_rpc(err)),
        },
        "audio.setTrackGain" => {
            let raw_params = match req.params {
                Some(p) => p,
                None => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(
                            "audio.setTrackGain requires { track, gainPct }",
                        ),
                    );
                }
            };
            let params: SetTrackGainParams = match serde_json::from_value(raw_params) {
                Ok(p) => p,
                Err(err) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(format!("Invalid params: {err}")),
                    );
                }
            };
            match state.recorder.set_track_gain(&params.track, params.gain_pct) {
                Ok(()) => to_ok_response(
                    id,
                    &serde_json::json!({
                        "track": params.track,
                        "gainPct": params.gain_pct,
                    }),
                ),
                Err(err) => JsonRpcResponse::err(id, recorder_error_to_rpc(err)),
            }
        }
        "library.listClips" => {
            let params: ListClipsParams = match parse_optional_params(req.params) {
                Ok(p) => p,
                Err(err) => return JsonRpcResponse::err(id, err),
            };
            let limit = params.limit.unwrap_or(50).min(500);
            let offset = params.offset.unwrap_or(0);
            match state.db.list_clips(limit, offset) {
                Ok(clips) => to_ok_response(id, &clips),
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        "library.getClip" => {
            let raw_params = match req.params {
                Some(p) => p,
                None => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params("library.getClip requires { id }"),
                    );
                }
            };
            let params: GetClipParams = match serde_json::from_value(raw_params) {
                Ok(p) => p,
                Err(err) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(format!("Invalid params: {err}")),
                    );
                }
            };
            match state.db.get_clip(&params.id) {
                Ok(clip) => to_ok_response(id, &clip),
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        other => JsonRpcResponse::err(id, JsonRpcError::method_not_found(other)),
    };

    if let Some(ref err) = response.error {
        warn!(method = %method, code = err.code, message = %err.message, "RPC call returned error");
    }
    response
}

fn parse_optional_params<T>(params: Option<Value>) -> Result<T, JsonRpcError>
where
    T: Default + for<'de> Deserialize<'de>,
{
    match params {
        None | Some(Value::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v)
            .map_err(|err| JsonRpcError::invalid_params(format!("Invalid params: {err}"))),
    }
}

fn recorder_error_to_rpc(err: RecorderError) -> JsonRpcError {
    match err {
        RecorderError::NotReady(msg) => JsonRpcError::new(error_codes::NOT_READY, msg),
        RecorderError::InvalidParams(msg) => JsonRpcError::invalid_params(msg),
        RecorderError::Failed(msg) => JsonRpcError::internal(msg),
    }
}

fn to_ok_response<T: serde::Serialize>(id: Value, value: &T) -> JsonRpcResponse {
    match serde_json::to_value(value) {
        Ok(v) => JsonRpcResponse::ok(id, v),
        Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
    }
}
