use futures_util::{SinkExt, StreamExt};
use pris_daemon::config::DaemonConfig;
use pris_daemon::db::LATEST_SCHEMA_VERSION;
use pris_daemon::start_daemon;
use pris_ipc::{
    read_runtime_info, runtime_file_path, CaptureModeKind, DaemonHealthResponse,
    DaemonStatusResponse, DaemonVersionResponse, JsonRpcRequest, JsonRpcResponse, PrisSettings,
    RecorderStateKind, ShareProviderKind, IPC_PROTOCOL_VERSION,
};
use serde_json::json;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

async fn send_rpc(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    req: JsonRpcRequest,
) -> JsonRpcResponse {
    let raw = serde_json::to_string(&req).unwrap();
    ws.send(Message::Text(raw.into())).await.unwrap();
    let msg = ws.next().await.unwrap().unwrap();
    match msg {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("Expected text response, got {other:?}"),
    }
}

#[tokio::test]
async fn phase0_daemon_auth_migrations_and_rpc_smoke() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = DaemonConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };

    let handle = start_daemon(cfg).await.unwrap();
    let runtime_path = runtime_file_path(dir.path());
    assert!(runtime_path.exists(), "daemon.json should be written on boot");

    let info = read_runtime_info(dir.path()).unwrap();
    assert_eq!(info.port, handle.addr.port());
    assert_eq!(info.ws_url, format!("ws://127.0.0.1:{}", handle.addr.port()));

    // Verify SQLite WAL mode, migrations idempotency, tables, and key columns
    assert_eq!(handle.db.journal_mode().unwrap().to_lowercase(), "wal");
    assert_eq!(handle.db.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
    handle.db.run_migrations().unwrap();
    assert_eq!(handle.db.schema_version().unwrap(), LATEST_SCHEMA_VERSION);

    let tables = handle.db.list_tables().unwrap();
    for expected in [
        "bookmarks",
        "clip_tags",
        "clips",
        "collection_clips",
        "collections",
        "games",
        "kv",
        "schema_migrations",
        "sessions",
        "settings",
        "shares",
        "tags",
    ] {
        assert!(
            tables.iter().any(|t| t == expected),
            "Missing expected table: {expected}"
        );
    }

    let clip_cols = handle.db.table_columns("clips").unwrap();
    for col in ["trigger_at_ms", "pre_roll_ms", "post_roll_ms"] {
        assert!(clip_cols.iter().any(|c| c == col), "Missing clips.{col}");
    }

    // Unauthenticated WS client must be rejected with HTTP 401
    let unauth_err = connect_async(&info.ws_url).await.unwrap_err();
    match unauth_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status().as_u16(), 401);
        }
        other => panic!("Expected HTTP 401 rejection, got {other:?}"),
    }

    // Authenticated WS client succeeds via Authorization Bearer header
    let mut request = info.ws_url.clone().into_client_request().unwrap();
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", info.token)).unwrap(),
    );
    let (mut ws, _) = connect_async(request).await.unwrap();

    // daemon.version
    let res = send_rpc(&mut ws, JsonRpcRequest::new(1, "daemon.version", None)).await;
    assert!(res.error.is_none());
    let ver: DaemonVersionResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(ver.protocol_version, IPC_PROTOCOL_VERSION);

    // daemon.status
    let res = send_rpc(&mut ws, JsonRpcRequest::new(2, "daemon.status", None)).await;
    let status: DaemonStatusResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(status.state, RecorderStateKind::Idle);

    // daemon.health
    let res = send_rpc(&mut ws, JsonRpcRequest::new(3, "daemon.health", None)).await;
    let health: DaemonHealthResponse = serde_json::from_value(res.result.unwrap()).unwrap();
    assert!(health.ok && health.db_ready && health.schema_version == LATEST_SCHEMA_VERSION);

    // settings.get + settings.update
    let res = send_rpc(&mut ws, JsonRpcRequest::new(4, "settings.get", None)).await;
    let mut settings: PrisSettings = serde_json::from_value(res.result.unwrap()).unwrap();
    assert_eq!(settings.capture_mode, CaptureModeKind::Wgc);
    assert_eq!(settings.share_provider, ShareProviderKind::S3Static);
    settings.clip_window.pre_roll_sec = 45;
    settings.clip_window.post_roll_sec = 10;

    let res = send_rpc(
        &mut ws,
        JsonRpcRequest::new(
            5,
            "settings.update",
            Some(serde_json::to_value(&settings).unwrap()),
        ),
    )
    .await;
    assert!(res.error.is_none());
    let persisted = handle.db.load_or_init_settings().unwrap();
    assert_eq!(persisted.clip_window.pre_roll_sec, 45);
    assert_eq!(persisted.clip_window.post_roll_sec, 10);

    // unknown method -> -32601
    let res = send_rpc(&mut ws, JsonRpcRequest::new(6, "unknown.method", None)).await;
    assert_eq!(res.error.unwrap().code, -32601);

    // daemon.shutdown -> clean stop & daemon.json removal
    let res = send_rpc(&mut ws, JsonRpcRequest::new(7, "daemon.shutdown", None)).await;
    assert_eq!(res.result.unwrap(), json!({ "shuttingDown": true }));
    drop(ws);

    handle.join_handle.await.unwrap();
    assert!(!runtime_path.exists(), "daemon.json should be removed on shutdown");
}
