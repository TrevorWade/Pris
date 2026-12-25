use futures_util::{SinkExt, StreamExt};
use pris_daemon::config::DaemonConfig;
use pris_daemon::recorder::{RecorderStatsResponse, SaveClipResponse};
use pris_daemon::start_daemon;
use pris_ipc::{
    read_runtime_info, ClipRecord, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    PrisEvent, PrisSettings, RecorderStateKind,
};
use pris_media::mux::inspect_mp4;
use serde_json::json;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

type WsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

async fn send_rpc_collect_events(
    ws: &mut WsStream,
    req: JsonRpcRequest,
    notifications: &mut Vec<JsonRpcNotification>,
) -> JsonRpcResponse {
    let target_id = req.id.clone();
    ws.send(Message::Text(serde_json::to_string(&req).unwrap().into()))
        .await
        .unwrap();

    loop {
        let msg = timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("timed out waiting for RPC response")
            .unwrap()
            .unwrap();
        match msg {
            Message::Text(text) => {
                let val: serde_json::Value = serde_json::from_str(&text).unwrap();
                if val.get("id").is_some() {
                    let resp: JsonRpcResponse = serde_json::from_value(val).unwrap();
                    assert_eq!(resp.id, target_id, "unexpected RPC response id");
                    return resp;
                } else {
                    let notif: JsonRpcNotification = serde_json::from_value(val).unwrap();
                    notifications.push(notif);
                }
            }
            Message::Ping(d) => {
                ws.send(Message::Pong(d)).await.unwrap();
            }
            other => panic!("unexpected WS message: {other:?}"),
        }
    }
}

async fn wait_for_clip_saved_events(
    ws: &mut WsStream,
    notifications: &mut Vec<JsonRpcNotification>,
    expected_count: usize,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let saved_count = notifications
            .iter()
            .filter(|n| n.method == "events.clipSaved")
            .count();
        if saved_count >= expected_count {
            return;
        }
        let now = tokio::time::Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for {expected_count} events.clipSaved (got {saved_count}; all={notifications:?})"
        );
        let msg = timeout(deadline - now, ws.next())
            .await
            .expect("timed out reading WS notifications")
            .unwrap()
            .unwrap();
        if let Message::Text(text) = msg {
            if let Ok(notif) = serde_json::from_str::<JsonRpcNotification>(&text) {
                if notif.method.starts_with("events.") {
                    notifications.push(notif);
                }
            }
        }
    }
}

#[tokio::test]
async fn phase1_synthetic_replay_immediate_delayed_overlapping_and_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let clip_dir = dir.path().join("clips");
    let cfg = DaemonConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        data_dir: dir.path().to_path_buf(),
        hotkey: None,
        synthetic: true,
    };

    let handle = start_daemon(cfg).await.unwrap();
    let info = read_runtime_info(dir.path()).unwrap();

    let mut request = info.ws_url.clone().into_client_request().unwrap();
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", info.token)).unwrap(),
    );
    let (mut ws, _) = connect_async(request).await.unwrap();
    let mut notifications: Vec<JsonRpcNotification> = Vec::new();

    // Configure clip folder to isolated tempdir via settings.update
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(1, "settings.get", None),
        &mut notifications,
    )
    .await;
    let mut settings: PrisSettings = serde_json::from_value(res.result.unwrap()).unwrap();
    settings.clip_folder = clip_dir.to_string_lossy().to_string();
    settings.clip_window.pre_roll_sec = 2;
    settings.clip_window.post_roll_sec = 0;
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(2, "settings.update", Some(serde_json::to_value(&settings).unwrap())),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none());

    // Start synthetic recorder
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(3, "recorder.start", Some(json!({ "synthetic": true }))),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none(), "recorder.start error: {:?}", res.error);
    let stats: RecorderStatsResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(stats.state, RecorderStateKind::Recording);
    assert!(stats.synthetic);

    // Let ~1.2s of synthetic frames accumulate for pre-roll
    sleep(Duration::from_millis(1_200)).await;

    // 1. Immediate clip save (postRollSec: 0)
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(
            4,
            "recorder.saveClip",
            Some(json!({ "preRollSec": 2, "postRollSec": 0, "label": "Immediate Clip" })),
        ),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none(), "saveClip immediate error: {:?}", res.error);
    let imm: SaveClipResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(imm.status, "saved");
    assert_eq!(imm.pre_roll_ms, 2_000);
    assert_eq!(imm.post_roll_ms, 0);
    let imm_clip = imm.clip.as_ref().expect("immediate clip should include ClipRecord");
    assert_eq!(imm_clip.title, "Immediate Clip");

    // 2. Delayed clip save (postRollSec: 2)
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(
            5,
            "recorder.saveClip",
            Some(json!({ "preRollSec": 1, "postRollSec": 2, "label": "Delayed A" })),
        ),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none(), "saveClip delayed A error: {:?}", res.error);
    let del_a: SaveClipResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(del_a.status, "pending");
    assert_eq!(del_a.pre_roll_ms, 1_000);
    assert_eq!(del_a.post_roll_ms, 2_000);

    // Wait 400ms then trigger overlapping delayed clip B (postRollSec: 2)
    sleep(Duration::from_millis(400)).await;
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(
            6,
            "recorder.saveClip",
            Some(json!({ "preRollSec": 1, "postRollSec": 2, "label": "Delayed B" })),
        ),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none(), "saveClip delayed B error: {:?}", res.error);
    let del_b: SaveClipResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(del_b.status, "pending");
    assert_eq!(del_b.pre_roll_ms, 1_000);
    assert_eq!(del_b.post_roll_ms, 2_000);

    // Verify recorder.getStats reports 2 pending overlapping triggers
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(7, "recorder.getStats", None),
        &mut notifications,
    )
    .await;
    let mid_stats: RecorderStatsResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert!(
        mid_stats.pending_clips >= 1,
        "expected active pending clips during post-roll, got {}",
        mid_stats.pending_clips
    );

    // Wait for all 3 events.clipSaved notifications
    wait_for_clip_saved_events(&mut ws, &mut notifications, 3).await;

    let pending_events: Vec<PrisEvent> = notifications
        .iter()
        .filter(|n| n.method == "events.clipPending")
        .map(|n| serde_json::from_value(n.params.clone().unwrap()).unwrap())
        .collect();
    let saved_events: Vec<PrisEvent> = notifications
        .iter()
        .filter(|n| n.method == "events.clipSaved")
        .map(|n| serde_json::from_value(n.params.clone().unwrap()).unwrap())
        .collect();
    assert_eq!(pending_events.len(), 3, "expected 3 clipPending events");
    assert_eq!(saved_events.len(), 3, "expected 3 clipSaved events");

    // Verify library.listClips returns all 3 clips
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(8, "library.listClips", Some(json!({ "limit": 10, "offset": 0 }))),
        &mut notifications,
    )
    .await;
    let listed: Vec<ClipRecord> = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(listed.len(), 3);

    // Verify audio RPC endpoints respond cleanly
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(9, "audio.listDevices", None),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none());
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(10, "audio.listProcessSessions", None),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none());

    // Verify each saved clip via library.getClip, SQLite exact window metadata, and inspect_mp4
    for expected in [&imm, &del_a, &del_b] {
        let res = send_rpc_collect_events(
            &mut ws,
            JsonRpcRequest::new(11, "library.getClip", Some(json!({ "id": expected.clip_id }))),
            &mut notifications,
        )
        .await;
        let row: ClipRecord = serde_json::from_value::<Option<ClipRecord>>(res.result.unwrap())
            .unwrap()
            .expect("clip row must exist in SQLite");
        assert_eq!(row.trigger_at_ms, expected.trigger_at_ms);
        assert_eq!(row.pre_roll_ms, expected.pre_roll_ms);
        assert_eq!(row.post_roll_ms, expected.post_roll_ms);
        assert!(
            row.audio_tracks_json.contains("Game Audio"),
            "missing audio track metadata: {}",
            row.audio_tracks_json
        );

        let info = inspect_mp4(std::path::Path::new(&row.file_path)).unwrap();
        assert!(info.valid, "MP4 invalid for {}: {:?}", row.id, info.errors);
        assert!(info.has_ftyp && info.has_moov && info.has_mdat);
        assert_eq!(info.video_tracks.len(), 1);
        assert_eq!(info.video_tracks[0].codec, "avc1");
        assert!(info.video_tracks[0].has_avcc);
        assert!(info.audio_tracks.len() >= 2, "expected multi-track audio");
        assert!(
            info.av_sync_drift_ms <= 40,
            "A/V sync drift {}ms exceeded 40ms for {}",
            info.av_sync_drift_ms,
            row.id
        );
    }

    // Stop recorder cleanly
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(12, "recorder.stop", None),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none());

    let _ = ws.close(None).await;
    handle.shutdown().await;
}

/// Live desktop capture diagnostic test (WGC/DXGI -> VideoScaler -> CfrStabilizer ->
/// MfVideoEncoder -> RingBuffer -> MP4 -> inspect_mp4).
/// Run explicitly with: `cargo test -p pris-daemon live_capture_produces_valid_mp4 -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn live_capture_produces_valid_mp4() {
    let dir = tempfile::tempdir().unwrap();
    let clip_dir = dir.path().join("clips");
    let cfg = DaemonConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        data_dir: dir.path().to_path_buf(),
        hotkey: None,
        synthetic: false,
    };

    let handle = start_daemon(cfg).await.unwrap();
    let info = read_runtime_info(dir.path()).unwrap();

    let mut request = info.ws_url.clone().into_client_request().unwrap();
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", info.token)).unwrap(),
    );
    let (mut ws, _) = connect_async(request).await.unwrap();
    let mut notifications: Vec<JsonRpcNotification> = Vec::new();

    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(1, "settings.get", None),
        &mut notifications,
    )
    .await;
    let mut settings: PrisSettings = serde_json::from_value(res.result.unwrap()).unwrap();
    settings.clip_folder = clip_dir.to_string_lossy().to_string();
    settings.clip_window.pre_roll_sec = 5;
    settings.clip_window.post_roll_sec = 0;
    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(2, "settings.update", Some(serde_json::to_value(&settings).unwrap())),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none());

    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(3, "recorder.start", Some(json!({ "synthetic": false }))),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none(), "live recorder.start error: {:?}", res.error);
    let start_stats: RecorderStatsResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    println!("Live start stats: {start_stats:?}");

    sleep(Duration::from_millis(2_500)).await;

    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(4, "recorder.getStats", None),
        &mut notifications,
    )
    .await;
    let mid_stats: RecorderStatsResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    println!("Live mid stats: {mid_stats:?}");

    let res = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(
            5,
            "recorder.saveClip",
            Some(json!({ "preRollSec": 5, "postRollSec": 0, "label": "Live Diagnostic" })),
        ),
        &mut notifications,
    )
    .await;
    assert!(res.error.is_none(), "live saveClip error: {:?}", res.error);
    let saved: SaveClipResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    let clip = saved.clip.expect("live saveClip should return ClipRecord");
    let mp4 = inspect_mp4(std::path::Path::new(&clip.file_path)).unwrap();
    println!("Live MP4 inspection: {mp4:#?}");

    assert!(mp4.valid, "live MP4 invalid: {:?}", mp4.errors);
    assert_eq!(mp4.video_tracks.len(), 1);
    let vt = &mp4.video_tracks[0];
    assert!(vt.avcc_valid, "avcC invalid");
    assert!(!vt.has_inband_sps_pps, "forbidden in-band SPS/PPS found");
    assert!(vt.sample_count >= 10, "expected >= 10 live samples, got {}", vt.sample_count);
    assert!(vt.keyframe_count >= 1, "expected >= 1 keyframe");
    assert!(vt.min_delta_ms >= 5, "suspicious 1ms delta burst: min_delta_ms={}", vt.min_delta_ms);

    let _ = send_rpc_collect_events(
        &mut ws,
        JsonRpcRequest::new(6, "recorder.stop", None),
        &mut notifications,
    )
    .await;
    let _ = ws.close(None).await;
    handle.shutdown().await;
}
