use futures_util::{SinkExt, StreamExt};
use pris_daemon::config::DaemonConfig;
use pris_daemon::recorder::SaveClipResponse;
use pris_daemon::start_daemon;
use pris_ipc::{
    read_runtime_info, CaptureModeKind, ClipRecord, GameOverrideConfig, GameSummary,
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, PrisSettings,
};
use pris_media::mux::inspect_mp4;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

type WsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

async fn send_rpc(
    ws: &mut WsStream,
    req: JsonRpcRequest,
    notifications: &mut Vec<JsonRpcNotification>,
) -> JsonRpcResponse {
    let target_id = req.id.clone();
    ws.send(Message::Text(serde_json::to_string(&req).unwrap().into()))
        .await
        .unwrap();

    loop {
        let msg = timeout(Duration::from_secs(15), ws.next())
            .await
            .expect("timed out waiting for RPC response")
            .unwrap()
            .unwrap();
        match msg {
            Message::Text(text) => {
                let val: Value = serde_json::from_str(&text).unwrap();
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

struct HttpResp {
    status_line: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn raw_http_request(port: u16, request: &str) -> HttpResp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    let _ = timeout(Duration::from_secs(15), stream.read_to_end(&mut raw))
        .await
        .expect("timed out reading HTTP response")
        .unwrap();

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("missing HTTP header terminator");
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body = raw[split + 4..].to_vec();
    HttpResp {
        status_line,
        headers,
        body,
    }
}

#[tokio::test]
async fn phase3_library_editor_and_media_http() {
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
    let media_port = info.media_port.expect("media_port should be set in daemon.json");
    let media_base_url = info
        .media_base_url
        .as_deref()
        .expect("media_base_url should be set in daemon.json");
    assert_eq!(media_base_url, format!("http://127.0.0.1:{media_port}"));

    let mut request = info.ws_url.clone().into_client_request().unwrap();
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", info.token)).unwrap(),
    );
    let (mut ws, _) = connect_async(request).await.unwrap();
    let mut notifs = Vec::new();

    // Configure clip folder in tempdir
    let res = send_rpc(&mut ws, JsonRpcRequest::new(1, "settings.get", None), &mut notifs).await;
    let mut settings: PrisSettings = serde_json::from_value(res.result.unwrap()).unwrap();
    settings.clip_folder = clip_dir.to_string_lossy().to_string();
    settings.clip_window.pre_roll_sec = 5;
    settings.clip_window.post_roll_sec = 0;
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(2, "settings.update", Some(serde_json::to_value(&settings).unwrap())),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "settings.update error: {:?}", res.error);

    // Start synthetic recorder and accumulate ~2.6s so [500, 2000] trim window is valid
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(3, "recorder.start", Some(json!({ "synthetic": true }))),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "recorder.start error: {:?}", res.error);

    sleep(Duration::from_millis(2_600)).await;

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            4,
            "recorder.saveClip",
            Some(json!({ "preRollSec": 5, "postRollSec": 0, "label": "Source Clip" })),
        ),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "saveClip error: {:?}", res.error);
    let saved: SaveClipResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(saved.status, "saved");
    let src_clip = saved.clip.expect("saved ClipRecord expected");
    let src_bytes = std::fs::read(&src_clip.file_path).unwrap();
    assert!(!src_bytes.is_empty());

    // Trim [500, 2000] into a new clip (source must remain untouched)
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            5,
            "library.trimClip",
            Some(json!({
                "id": src_clip.id,
                "startMs": 500,
                "endMs": 2000,
                "title": "Trimmed Highlight"
            })),
        ),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "library.trimClip error: {:?}", res.error);
    let trimmed: ClipRecord = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_ne!(trimmed.id, src_clip.id);
    assert_ne!(trimmed.file_path, src_clip.file_path);
    assert_eq!(trimmed.title, "Trimmed Highlight");

    // Verify source MP4 is byte-for-byte unchanged
    let src_bytes_after = std::fs::read(&src_clip.file_path).unwrap();
    assert_eq!(src_bytes_after, src_bytes, "source MP4 must never be modified");

    // Verify trimmed MP4 is valid ISO-BMFF
    let trim_inspection = inspect_mp4(std::path::Path::new(&trimmed.file_path)).unwrap();
    assert!(
        trim_inspection.valid,
        "trimmed MP4 invalid: {:?}",
        trim_inspection.errors
    );

    // Verify trimmed clip appears in library.listClips
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(6, "library.listClips", Some(json!({ "limit": 20 }))),
        &mut notifs,
    )
    .await;
    let listed: Vec<ClipRecord> = serde_json::from_value(res.result.unwrap()).unwrap();
    assert!(listed.iter().any(|c| c.id == trimmed.id));
    assert!(listed.iter().any(|c| c.id == src_clip.id));

    // Generate thumbnail & storyboard and check JPEG magic bytes (FF D8 FF)
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            7,
            "library.generateThumbnail",
            Some(json!({ "id": src_clip.id })),
        ),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "generateThumbnail error: {:?}", res.error);
    let thumb_path = res.result.unwrap()["thumbnailPath"]
        .as_str()
        .unwrap()
        .to_string();
    let thumb_bytes = std::fs::read(&thumb_path).unwrap();
    assert!(
        thumb_bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "thumbnail should start with JPEG SOI+marker"
    );

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            8,
            "library.generateStoryboard",
            Some(json!({ "id": src_clip.id, "columns": 4, "thumbWidth": 160 })),
        ),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "generateStoryboard error: {:?}", res.error);
    let sb_path = res.result.unwrap()["storyboardPath"]
        .as_str()
        .unwrap()
        .to_string();
    let sb_bytes = std::fs::read(&sb_path).unwrap();
    assert!(
        sb_bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "storyboard should start with JPEG SOI+marker"
    );

    // Update title + game + tags, then read tags
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            9,
            "library.updateClip",
            Some(json!({
                "id": src_clip.id,
                "title": "Edited Title",
                "gameId": "rocket-league",
                "tags": ["Goal", "OVERtime", "goal"]
            })),
        ),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "updateClip error: {:?}", res.error);
    let upd = res.result.unwrap();
    assert_eq!(upd["clip"]["title"], "Edited Title");
    assert_eq!(upd["clip"]["gameId"], "rocket-league");

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(10, "library.getClipTags", Some(json!({ "id": src_clip.id }))),
        &mut notifs,
    )
    .await;
    let tags: Vec<String> = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(tags, vec!["goal", "overtime"]);

    // Soft delete hides from default listClips, restore brings it back
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            11,
            "library.deleteClip",
            Some(json!({ "id": trimmed.id, "permanent": false })),
        ),
        &mut notifs,
    )
    .await;
    assert_eq!(res.result.unwrap()["deleted"], true);

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(12, "library.listClips", Some(json!({ "limit": 20 }))),
        &mut notifs,
    )
    .await;
    let active_after_del: Vec<ClipRecord> = serde_json::from_value(res.result.unwrap()).unwrap();
    assert!(!active_after_del.iter().any(|c| c.id == trimmed.id));

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(13, "library.restoreClip", Some(json!({ "id": trimmed.id }))),
        &mut notifs,
    )
    .await;
    assert_eq!(res.result.unwrap()["restored"], true);

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(14, "library.listClips", Some(json!({ "limit": 20 }))),
        &mut notifs,
    )
    .await;
    let active_after_restore: Vec<ClipRecord> = serde_json::from_value(res.result.unwrap()).unwrap();
    assert!(active_after_restore.iter().any(|c| c.id == trimmed.id));

    // Game overrides + listGames
    let ov = GameOverrideConfig {
        pre_roll_sec: Some(45),
        post_roll_sec: Some(5),
        capture_mode: Some(CaptureModeKind::DxgiDuplication),
        auto_record: Some(false),
    };
    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            15,
            "settings.updateGameOverride",
            Some(json!({ "gameId": "rocket-league", "overrides": ov })),
        ),
        &mut notifs,
    )
    .await;
    assert!(res.error.is_none(), "updateGameOverride error: {:?}", res.error);

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(16, "settings.getGameOverrides", None),
        &mut notifs,
    )
    .await;
    let overrides: HashMap<String, GameOverrideConfig> =
        serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(overrides.get("rocket-league"), Some(&ov));

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(17, "library.listGames", None),
        &mut notifs,
    )
    .await;
    let games: Vec<GameSummary> = serde_json::from_value(res.result.unwrap()).unwrap();
    let rl = games
        .iter()
        .find(|g| g.id == "rocket-league")
        .expect("rocket-league should be in listGames");
    assert_eq!(rl.clip_count, 1);
    assert_eq!(rl.overrides, ov);

    // Media HTTP checks
    // 1. 401 without token
    let resp = raw_http_request(
        media_port,
        &format!(
            "GET /media/clip/{} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            src_clip.id
        ),
    )
    .await;
    assert!(
        resp.status_line.contains("401"),
        "expected 401 without token, got {}",
        resp.status_line
    );

    // 2. 200 OK + Accept-Ranges: bytes on full clip GET
    let resp = raw_http_request(
        media_port,
        &format!(
            "GET /media/clip/{}?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            src_clip.id, info.token
        ),
    )
    .await;
    assert!(
        resp.status_line.contains("200 OK"),
        "expected 200 OK on clip GET, got {}",
        resp.status_line
    );
    assert_eq!(
        resp.headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(resp.body.len(), src_bytes.len());

    // 3. 206 Partial Content on Range: bytes=0-1023
    let resp = raw_http_request(
        media_port,
        &format!(
            "GET /media/clip/{}?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-1023\r\nConnection: close\r\n\r\n",
            src_clip.id, info.token
        ),
    )
    .await;
    assert!(
        resp.status_line.contains("206 Partial Content"),
        "expected 206 Partial Content, got {}",
        resp.status_line
    );
    assert_eq!(resp.body.len(), 1024);
    assert_eq!(resp.body, src_bytes[..1024]);

    // 4. 200 OK (image/jpeg) on /media/thumb/<id>?token=...
    let resp = raw_http_request(
        media_port,
        &format!(
            "GET /media/thumb/{}?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            src_clip.id, info.token
        ),
    )
    .await;
    assert!(
        resp.status_line.contains("200 OK"),
        "expected 200 OK on thumb GET, got {}",
        resp.status_line
    );
    assert_eq!(
        resp.headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert!(resp.body.starts_with(&[0xFF, 0xD8, 0xFF]));

    // 5. 200 OK (audio/mp4) on /media/clip/<id>/track/2?token=...
    let resp = raw_http_request(
        media_port,
        &format!(
            "GET /media/clip/{}/track/2?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            src_clip.id, info.token
        ),
    )
    .await;
    assert!(
        resp.status_line.contains("200 OK"),
        "expected 200 OK on audio track GET, got {}",
        resp.status_line
    );
    assert_eq!(
        resp.headers.get("content-type").map(String::as_str),
        Some("audio/mp4")
    );
    assert!(!resp.body.is_empty());

    // Stop recorder & shut down daemon
    let _ = send_rpc(&mut ws, JsonRpcRequest::new(18, "recorder.stop", None), &mut notifs).await;
    drop(ws);
    handle.shutdown().await;
}
