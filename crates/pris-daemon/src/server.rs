use crate::db::Database;
use crate::hotkey::HotkeyManager;
use crate::recorder::{new_clip_id, RecorderController, RecorderError, StartRecorderParams};
use crate::spawn_clip_hotkey;
use crate::state_machine::{PinnedTarget, RecordingStateMachine};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use pris_ipc::protocol::error_codes;
use pris_ipc::{
    extract_bearer_token, ClipRecord, DaemonHealthResponse, DaemonStatusResponse,
    DaemonVersionResponse, GameOverrideConfig, GenerateStoryboardParams, GenerateThumbnailParams,
    JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, PrisEvent, PrisSettings,
    SaveClipParams, TrimClipParams, UpdateClipParams, IPC_PROTOCOL_VERSION,
};
use pris_media::mux::editor::{trim_and_mix_mp4, TrackGainEdit, TrimEditOptions};
use pris_media::mux::inspect_mp4;
use pris_media::mux::thumbnail::{generate_storyboard_jpeg, generate_thumbnail_jpeg};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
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
    pub data_dir: PathBuf,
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
    game_id: Option<String>,
    search: Option<String>,
    include_deleted: Option<bool>,
    sort: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetClipParams {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteClipParams {
    id: String,
    #[serde(default)]
    permanent: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreClipParams {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateGameOverrideParams {
    game_id: String,
    overrides: GameOverrideConfig,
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
        | "settings.updateGameOverride"
        | "settings.getGameOverrides"
        | "recorder.start"
        | "recorder.stop"
        | "recorder.saveClip"
        | "recorder.setTarget"
        | "audio.listDevices"
        | "audio.listProcessSessions"
        | "audio.setTrackGain"
        | "library.listClips"
        | "library.listGames"
        | "library.getClip"
        | "library.getClipTags"
        | "library.updateClip"
        | "library.deleteClip"
        | "library.restoreClip"
        | "library.trimClip"
        | "library.generateThumbnail"
        | "library.generateStoryboard"
        | "library.importFolder" => {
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
            let _ = state.db.prune_missing_files();
            let limit = params.limit.unwrap_or(50).min(500);
            let offset = params.offset.unwrap_or(0);
            match state.db.list_clips_filtered(
                limit,
                offset,
                params.game_id.as_deref(),
                params.search.as_deref(),
                params.include_deleted.unwrap_or(false),
                params.sort.as_deref(),
            ) {
                Ok(clips) => to_ok_response(id, &clips),
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        "library.listGames" => {
            let _ = state.db.prune_missing_files();
            match state.db.list_games_with_counts() {
                Ok(games) => to_ok_response(id, &games),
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
        "library.getClipTags" => {
            let params: GetClipParams = match parse_required_params(req.params, "library.getClipTags") {
                Ok(p) => p,
                Err(err) => return JsonRpcResponse::err(id, err),
            };
            match state.db.get_clip_tags(&params.id) {
                Ok(tags) => to_ok_response(id, &tags),
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        "library.updateClip" => {
            let params: UpdateClipParams =
                match parse_required_params(req.params, "library.updateClip") {
                    Ok(p) => p,
                    Err(err) => return JsonRpcResponse::err(id, err),
                };
            let clip = match state.db.update_clip(
                &params.id,
                params.title.as_deref(),
                params.game_id.as_deref(),
            ) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(format!("Clip '{}' not found", params.id)),
                    );
                }
                Err(err) => {
                    return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                }
            };
            let tags = match params.tags {
                Some(new_tags) => match state.db.set_clip_tags(&params.id, &new_tags) {
                    Ok(t) => t,
                    Err(err) => {
                        return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                    }
                },
                None => match state.db.get_clip_tags(&params.id) {
                    Ok(t) => t,
                    Err(err) => {
                        return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                    }
                },
            };
            to_ok_response(id, &serde_json::json!({ "clip": clip, "tags": tags }))
        }
        "library.deleteClip" => {
            let params: DeleteClipParams =
                match parse_required_params(req.params, "library.deleteClip") {
                    Ok(p) => p,
                    Err(err) => return JsonRpcResponse::err(id, err),
                };
            if params.permanent {
                match state.db.hard_delete_clip(&params.id) {
                    Ok(Some(file_path)) => {
                        if let Err(err) = std::fs::remove_file(&file_path) {
                            if err.kind() != std::io::ErrorKind::NotFound {
                                warn!(path = %file_path, "Failed to remove deleted clip file: {err}");
                            }
                        }
                        to_ok_response(
                            id,
                            &serde_json::json!({ "deleted": true, "permanent": true }),
                        )
                    }
                    Ok(None) => to_ok_response(
                        id,
                        &serde_json::json!({ "deleted": false, "permanent": true }),
                    ),
                    Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
                }
            } else {
                match state.db.soft_delete_clip(&params.id) {
                    Ok(deleted) => to_ok_response(
                        id,
                        &serde_json::json!({ "deleted": deleted, "permanent": false }),
                    ),
                    Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
                }
            }
        }
        "library.restoreClip" => {
            let params: RestoreClipParams =
                match parse_required_params(req.params, "library.restoreClip") {
                    Ok(p) => p,
                    Err(err) => return JsonRpcResponse::err(id, err),
                };
            match state.db.restore_clip(&params.id) {
                Ok(restored) => to_ok_response(id, &serde_json::json!({ "restored": restored })),
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        "library.trimClip" => {
            let params: TrimClipParams =
                match parse_required_params(req.params, "library.trimClip") {
                    Ok(p) => p,
                    Err(err) => return JsonRpcResponse::err(id, err),
                };
            let src = match state.db.get_clip_any(&params.id) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(format!("Clip '{}' not found", params.id)),
                    );
                }
                Err(err) => {
                    return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                }
            };
            let settings = match state.db.load_or_init_settings() {
                Ok(s) => s,
                Err(err) => {
                    return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                }
            };
            let out_dir = Path::new(&src.file_path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    if !settings.clip_folder.trim().is_empty() {
                        PathBuf::from(&settings.clip_folder)
                    } else {
                        state.data_dir.join("clips")
                    }
                });
            if let Err(err) = std::fs::create_dir_all(&out_dir) {
                return JsonRpcResponse::err(
                    id,
                    JsonRpcError::internal(format!("Failed to create output dir: {err}")),
                );
            }
            let new_id = new_clip_id();
            let dst_path = out_dir.join(format!("{new_id}.mp4"));

            let edit_opts = TrimEditOptions {
                start_ms: params.start_ms,
                end_ms: params.end_ms,
                segments: params
                    .segments
                    .unwrap_or_default()
                    .into_iter()
                    .map(|s| (s.start_ms, s.end_ms))
                    .collect(),
                audio_edits: params
                    .audio_edits
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| TrackGainEdit {
                        track_id: e.track_id,
                        gain_pct: e.gain_pct,
                        muted: e.muted,
                    })
                    .collect(),
                apply_mic_noise_gate: params.apply_mic_noise_gate.unwrap_or(false),
                mic_noise_gate_threshold_db: params
                    .mic_noise_gate_threshold_db
                    .unwrap_or(settings.mic_noise_gate_threshold_db),
            };

            let summary = match trim_and_mix_mp4(Path::new(&src.file_path), &dst_path, &edit_opts) {
                Ok(s) => s,
                Err(err) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::internal(format!("Trim/export failed: {err}")),
                    );
                }
            };

            let inspection = match inspect_mp4(&dst_path) {
                Ok(i) => i,
                Err(err) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::internal(format!("Trimmed MP4 inspection failed: {err}")),
                    );
                }
            };

            let thumb_out = state
                .data_dir
                .join("cache")
                .join("thumbs")
                .join(format!("{new_id}-v2.jpg"));
            if let Some(parent) = thumb_out.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let thumbnail_path = generate_thumbnail_jpeg(&dst_path, &thumb_out, None, 480)
                .ok()
                .map(|p| p.to_string_lossy().to_string());

            let duration_ms = if summary.duration_ms > 0 {
                summary.duration_ms
            } else {
                inspection.duration_ms
            };
            let vtrack = inspection.video_tracks.first();
            let width = vtrack.map(|v| v.width).filter(|&w| w > 0).unwrap_or(src.width);
            let height = vtrack.map(|v| v.height).filter(|&h| h > 0).unwrap_or(src.height);
            let fps = vtrack
                .map(|v| (v.avg_fps_x100 + 50) / 100)
                .filter(|&f| f > 0)
                .unwrap_or(src.fps);
            let codec = vtrack
                .map(|v| v.codec.clone())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| src.codec.clone());
            let audio_tracks_meta: Vec<Value> = inspection
                .audio_tracks
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "trackId": t.track_id,
                        "name": t.handler_name,
                        "sampleRate": t.sample_rate,
                        "channels": t.channels,
                        "codec": t.codec,
                        "sampleCount": t.sample_count,
                    })
                })
                .collect();
            let audio_tracks_json =
                serde_json::to_string(&audio_tracks_meta).unwrap_or_else(|_| "[]".to_string());
            let size_bytes = std::fs::metadata(&dst_path)
                .map(|m| m.len() as i64)
                .unwrap_or(summary.bytes_written as i64);
            let title = params
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{} (Trim)", src.title));

            let new_clip = ClipRecord {
                id: new_id,
                title,
                file_path: dst_path.to_string_lossy().to_string(),
                game_id: src.game_id,
                session_id: src.session_id,
                duration_ms: duration_ms as i64,
                trigger_at_ms: 0,
                pre_roll_ms: duration_ms as i64,
                post_roll_ms: 0,
                created_at: Utc::now().to_rfc3339(),
                width,
                height,
                fps,
                codec,
                size_bytes,
                thumbnail_path,
                storyboard_path: None,
                audio_tracks_json,
                deleted_at: None,
            };

            if let Err(err) = state.db.insert_clip(&new_clip) {
                return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
            }
            let _ = state.events_tx.send(PrisEvent::ClipSaved {
                clip_id: new_clip.id.clone(),
                title: new_clip.title.clone(),
                file_path: new_clip.file_path.clone(),
                duration_ms,
            });
            to_ok_response(id, &new_clip)
        }
        "library.generateThumbnail" => {
            let params: GenerateThumbnailParams =
                match parse_required_params(req.params, "library.generateThumbnail") {
                    Ok(p) => p,
                    Err(err) => return JsonRpcResponse::err(id, err),
                };
            let clip = match state.db.get_clip_any(&params.id) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(format!("Clip '{}' not found", params.id)),
                    );
                }
                Err(err) => {
                    return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                }
            };
            let out_path = state
                .data_dir
                .join("cache")
                .join("thumbs")
                .join(format!("{}-v2.jpg", clip.id));
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match generate_thumbnail_jpeg(Path::new(&clip.file_path), &out_path, params.timestamp_ms, 480) {
                Ok(saved) => {
                    let saved_str = saved.to_string_lossy().to_string();
                    if let Err(err) =
                        state
                            .db
                            .update_clip_media_paths(&clip.id, Some(&saved_str), None)
                    {
                        return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                    }
                    to_ok_response(
                        id,
                        &serde_json::json!({ "clipId": clip.id, "thumbnailPath": saved_str }),
                    )
                }
                Err(err) => JsonRpcResponse::err(
                    id,
                    JsonRpcError::internal(format!("Thumbnail generation failed: {err}")),
                ),
            }
        }
        "library.generateStoryboard" => {
            let params: GenerateStoryboardParams =
                match parse_required_params(req.params, "library.generateStoryboard") {
                    Ok(p) => p,
                    Err(err) => return JsonRpcResponse::err(id, err),
                };
            let clip = match state.db.get_clip_any(&params.id) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::invalid_params(format!("Clip '{}' not found", params.id)),
                    );
                }
                Err(err) => {
                    return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                }
            };
            let out_path = state
                .data_dir
                .join("cache")
                .join("storyboards")
                .join(format!("{}-v2.jpg", clip.id));
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let columns = params.columns.unwrap_or(8);
            let thumb_width = params.thumb_width.unwrap_or(160);
            match generate_storyboard_jpeg(
                Path::new(&clip.file_path),
                &out_path,
                columns,
                thumb_width,
            ) {
                Ok(saved) => {
                    let saved_str = saved.to_string_lossy().to_string();
                    if let Err(err) =
                        state
                            .db
                            .update_clip_media_paths(&clip.id, None, Some(&saved_str))
                    {
                        return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                    }
                    to_ok_response(
                        id,
                        &serde_json::json!({ "clipId": clip.id, "storyboardPath": saved_str }),
                    )
                }
                Err(err) => JsonRpcResponse::err(
                    id,
                    JsonRpcError::internal(format!("Storyboard generation failed: {err}")),
                ),
            }
        }
        "library.importFolder" => {
            let pruned = state.db.prune_missing_files().unwrap_or(0);
            let settings = match state.db.load_or_init_settings() {
                Ok(s) => s,
                Err(err) => {
                    return JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string()));
                }
            };
            let folder = if settings.clip_folder.trim().is_empty() {
                state.data_dir.join("clips")
            } else {
                PathBuf::from(&settings.clip_folder)
            };
            if !folder.exists() {
                return to_ok_response(
                    id,
                    &serde_json::json!({ "imported": 0, "pruned": pruned, "clips": [] }),
                );
            }
            let entries = match std::fs::read_dir(&folder) {
                Ok(e) => e,
                Err(err) => {
                    return JsonRpcResponse::err(
                        id,
                        JsonRpcError::internal(format!("Failed to read clip folder: {err}")),
                    );
                }
            };
            let mut imported_clips: Vec<ClipRecord> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let is_mp4 = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
                if !is_mp4 {
                    continue;
                }
                let path_str = path.to_string_lossy().to_string();
                if state.db.has_clip_with_path(&path_str).unwrap_or(true) {
                    continue;
                }
                let inspection = match inspect_mp4(&path) {
                    Ok(i) if i.valid => i,
                    _ => continue,
                };
                let clip_id = new_clip_id();
                let title = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Imported Clip")
                    .to_string();
                let vtrack = inspection.video_tracks.first();
                let width = vtrack.map(|v| v.width).unwrap_or(0);
                let height = vtrack.map(|v| v.height).unwrap_or(0);
                let fps = vtrack.map(|v| (v.avg_fps_x100 + 50) / 100).unwrap_or(0);
                let codec = vtrack
                    .map(|v| v.codec.clone())
                    .unwrap_or_else(|| "h264".to_string());
                let size_bytes = std::fs::metadata(&path)
                    .map(|m| m.len() as i64)
                    .unwrap_or(inspection.file_size as i64);
                let audio_tracks_meta: Vec<Value> = inspection
                    .audio_tracks
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "trackId": t.track_id,
                            "name": t.handler_name,
                            "sampleRate": t.sample_rate,
                            "channels": t.channels,
                            "codec": t.codec,
                            "sampleCount": t.sample_count,
                        })
                    })
                    .collect();
                let audio_tracks_json =
                    serde_json::to_string(&audio_tracks_meta).unwrap_or_else(|_| "[]".to_string());
                let record = ClipRecord {
                    id: clip_id,
                    title,
                    file_path: path_str,
                    game_id: None,
                    session_id: None,
                    duration_ms: inspection.duration_ms as i64,
                    trigger_at_ms: 0,
                    pre_roll_ms: inspection.duration_ms as i64,
                    post_roll_ms: 0,
                    created_at: Utc::now().to_rfc3339(),
                    width,
                    height,
                    fps,
                    codec,
                    size_bytes,
                    thumbnail_path: None,
                    storyboard_path: None,
                    audio_tracks_json,
                    deleted_at: None,
                };
                if let Err(err) = state.db.insert_clip(&record) {
                    warn!("Failed to import clip {}: {err}", record.file_path);
                    continue;
                }
                imported_clips.push(record);
            }
            to_ok_response(
                id,
                &serde_json::json!({
                    "imported": imported_clips.len(),
                    "pruned": pruned,
                    "clips": imported_clips,
                }),
            )
        }
        "settings.updateGameOverride" => {
            let params: UpdateGameOverrideParams =
                match parse_required_params(req.params, "settings.updateGameOverride") {
                    Ok(p) => p,
                    Err(err) => return JsonRpcResponse::err(id, err),
                };
            match state
                .db
                .update_game_override(&params.game_id, &params.overrides)
            {
                Ok(ov) => to_ok_response(id, &ov),
                Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
            }
        }
        "settings.getGameOverrides" => match state.db.list_game_overrides() {
            Ok(map) => to_ok_response(id, &map),
            Err(err) => JsonRpcResponse::err(id, JsonRpcError::internal(err.to_string())),
        },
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

fn parse_required_params<T>(params: Option<Value>, method: &str) -> Result<T, JsonRpcError>
where
    T: for<'de> Deserialize<'de>,
{
    match params {
        None | Some(Value::Null) => Err(JsonRpcError::invalid_params(format!(
            "{method} requires params object"
        ))),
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
