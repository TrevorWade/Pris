use crate::db::Database;
use pris_ipc::extract_bearer_token;
use pris_media::mux::editor::extract_audio_track_m4a;
use pris_media::mux::thumbnail::{generate_storyboard_jpeg, generate_thumbnail_jpeg};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, info, warn};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

pub async fn run_media_http_server(
    listener: TcpListener,
    token: String,
    db: Arc<Database>,
    data_dir: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        let tok = token.clone();
                        let db_ref = Arc::clone(&db);
                        let dir = data_dir.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, peer, tok, db_ref, dir).await;
                        });
                    }
                    Err(err) => {
                        warn!("Media HTTP accept error: {err}");
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("Media HTTP server shutting down");
                    break;
                }
            }
        }
    }
}

fn is_valid_clip_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

struct ParsedRequest {
    method: String,
    path: String,
    query: Option<String>,
    authorization: Option<String>,
    range: Option<String>,
}

async fn read_request_head(stream: &mut TcpStream) -> Result<Option<ParsedRequest>, &'static str> {
    let mut buf = Vec::with_capacity(1024);
    let mut temp = [0u8; 2048];
    let head_end = loop {
        let n = stream
            .read(&mut temp)
            .await
            .map_err(|_| "read error")?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&temp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("headers too large");
        }
    };

    let head_str = std::str::from_utf8(&buf[..head_end]).map_err(|_| "invalid utf8")?;
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().ok_or("missing request line")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_ascii_uppercase();
    let target = parts.next().ok_or("missing target")?;
    let _version = parts.next().ok_or("missing http version")?;

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (target.to_string(), None),
    };

    let mut authorization = None;
    let mut range = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let trimmed_val = val.trim();
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(trimmed_val.to_string());
            } else if name.eq_ignore_ascii_case("range") {
                range = Some(trimmed_val.to_string());
            }
        }
    }

    Ok(Some(ParsedRequest {
        method,
        path,
        query,
        authorization,
        range,
    }))
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Accept-Ranges: bytes\r\n\
         Cache-Control: private, max-age=60\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
    let _ = stream.flush().await;
}

async fn write_options_response(stream: &mut TcpStream) {
    let response = "HTTP/1.1 204 No Content\r\n\
        Access-Control-Allow-Origin: *\r\n\
        Access-Control-Allow-Headers: Authorization, Range\r\n\
        Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
        Accept-Ranges: bytes\r\n\
        Cache-Control: private, max-age=60\r\n\
        Content-Length: 0\r\n\
        Connection: close\r\n\r\n";
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

enum ByteRange {
    Full,
    Partial { start: u64, end: u64 },
    Invalid,
}

fn parse_range_header(range_header: Option<&str>, total: u64) -> ByteRange {
    let Some(raw) = range_header else {
        return ByteRange::Full;
    };
    let Some(spec) = raw
        .trim()
        .strip_prefix("bytes=")
        .or_else(|| raw.trim().strip_prefix("BYTES="))
    else {
        return ByteRange::Invalid;
    };
    // Support single byte range only
    let first = spec.split(',').next().unwrap_or("").trim();
    let Some((start_str, end_str)) = first.split_once('-') else {
        return ByteRange::Invalid;
    };
    if total == 0 {
        return ByteRange::Invalid;
    }

    let start_str = start_str.trim();
    let end_str = end_str.trim();
    if start_str.is_empty() && end_str.is_empty() {
        return ByteRange::Invalid;
    }

    if start_str.is_empty() {
        // Suffix range: bytes=-N
        let Ok(suffix) = end_str.parse::<u64>() else {
            return ByteRange::Invalid;
        };
        if suffix == 0 {
            return ByteRange::Invalid;
        }
        let len = suffix.min(total);
        return ByteRange::Partial {
            start: total - len,
            end: total - 1,
        };
    }

    let Ok(start) = start_str.parse::<u64>() else {
        return ByteRange::Invalid;
    };
    if start >= total {
        return ByteRange::Invalid;
    }

    let end = if end_str.is_empty() {
        total - 1
    } else {
        let Ok(parsed_end) = end_str.parse::<u64>() else {
            return ByteRange::Invalid;
        };
        if parsed_end < start {
            return ByteRange::Invalid;
        }
        parsed_end.min(total - 1)
    };

    ByteRange::Partial { start, end }
}

async fn stream_file(
    stream: &mut TcpStream,
    file_path: &Path,
    content_type: &str,
    range_header: Option<&str>,
    head_only: bool,
) {
    let mut file = match fs::File::open(file_path).await {
        Ok(f) => f,
        Err(_) => {
            write_simple_response(stream, "404 Not Found", "text/plain", b"File not found").await;
            return;
        }
    };
    let meta = match file.metadata().await {
        Ok(m) => m,
        Err(_) => {
            write_simple_response(
                stream,
                "500 Internal Server Error",
                "text/plain",
                b"Failed to stat file",
            )
            .await;
            return;
        }
    };
    let total = meta.len();

    let (status_line, start, end, content_range_line) =
        match parse_range_header(range_header, total) {
            ByteRange::Full => (
                "HTTP/1.1 200 OK",
                0u64,
                total.saturating_sub(1),
                String::new(),
            ),
            ByteRange::Partial { start, end } => (
                "HTTP/1.1 206 Partial Content",
                start,
                end,
                format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
            ),
            ByteRange::Invalid => {
                let header = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\n\
                     Content-Range: bytes */{total}\r\n\
                     Content-Length: 0\r\n\
                     Access-Control-Allow-Origin: *\r\n\
                     Accept-Ranges: bytes\r\n\
                     Cache-Control: private, max-age=60\r\n\
                     Connection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.flush().await;
                return;
            }
        };

    let content_length = if total == 0 { 0 } else { end - start + 1 };
    let header = format!(
        "{status_line}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {content_length}\r\n\
         {content_range_line}\
         Access-Control-Allow-Origin: *\r\n\
         Accept-Ranges: bytes\r\n\
         Cache-Control: private, max-age=60\r\n\
         Connection: close\r\n\r\n"
    );

    if stream.write_all(header.as_bytes()).await.is_err() {
        return;
    }

    if head_only || content_length == 0 {
        let _ = stream.flush().await;
        return;
    }

    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return;
    }

    let mut remaining = content_length;
    let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
    while remaining > 0 {
        let to_read = (remaining as usize).min(chunk.len());
        match file.read(&mut chunk[..to_read]).await {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&chunk[..n]).await.is_err() {
                    break;
                }
                remaining -= n as u64;
            }
            Err(_) => break,
        }
    }
    let _ = stream.flush().await;
}

async fn write_bytes_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).await?;
    }
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cache.bin");
    let tmp = target.with_file_name(format!("{file_name}.{}.tmp", std::process::id()));
    fs::write(&tmp, bytes).await?;
    if fs::metadata(target).await.is_ok() {
        let _ = fs::remove_file(target).await;
    }
    fs::rename(&tmp, target).await?;
    Ok(())
}

async fn handle_connection(
    mut stream: TcpStream,
    peer: std::net::SocketAddr,
    token: String,
    db: Arc<Database>,
    data_dir: PathBuf,
) {
    let req = match read_request_head(&mut stream).await {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(reason) => {
            debug!("Malformed media HTTP request from {peer}: {reason}");
            let status = if reason == "headers too large" {
                "431 Request Header Fields Too Large"
            } else {
                "400 Bad Request"
            };
            write_simple_response(&mut stream, status, "text/plain", reason.as_bytes()).await;
            return;
        }
    };

    if req.method == "OPTIONS" {
        write_options_response(&mut stream).await;
        return;
    }

    if req.method != "GET" && req.method != "HEAD" {
        write_simple_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            b"Method not allowed",
        )
        .await;
        return;
    }
    let head_only = req.method == "HEAD";

    match extract_bearer_token(req.authorization.as_deref(), req.query.as_deref()) {
        Some(tok) if tok == token => {}
        _ => {
            write_simple_response(&mut stream, "401 Unauthorized", "text/plain", b"Unauthorized")
                .await;
            return;
        }
    }

    if let Some(rest) = req.path.strip_prefix("/media/clip/") {
        if let Some((id, track_str)) = rest.split_once("/track/") {
            if !is_valid_clip_id(id) {
                write_simple_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    b"Invalid clip id",
                )
                .await;
                return;
            }
            let Ok(track_id) = track_str.parse::<u32>() else {
                write_simple_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    b"Invalid track id",
                )
                .await;
                return;
            };
            let db_ref = Arc::clone(&db);
            let id_owned = id.to_string();
            let clip_opt =
                tokio::task::spawn_blocking(move || db_ref.get_clip_any(&id_owned)).await;
            let clip = match clip_opt {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => {
                    write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Clip not found")
                        .await;
                    return;
                }
                _ => {
                    write_simple_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "text/plain",
                        b"Database error",
                    )
                    .await;
                    return;
                }
            };

            let cache_path = data_dir
                .join("cache")
                .join("tracks")
                .join(format!("{id}-t{track_id}.m4a"));
            if fs::metadata(&cache_path).await.is_err() {
                let src_path = PathBuf::from(&clip.file_path);
                let extracted =
                    tokio::task::spawn_blocking(move || extract_audio_track_m4a(&src_path, track_id))
                        .await;
                match extracted {
                    Ok(Ok(bytes)) => {
                        if let Err(err) = write_bytes_atomic(&cache_path, &bytes).await {
                            warn!("Failed to cache extracted track {}: {err}", cache_path.display());
                            write_simple_response(
                                &mut stream,
                                "500 Internal Server Error",
                                "text/plain",
                                b"Failed to write track cache",
                            )
                            .await;
                            return;
                        }
                    }
                    Ok(Err(err)) => {
                        debug!("Failed to extract track {track_id} for clip {id}: {err}");
                        write_simple_response(
                            &mut stream,
                            "404 Not Found",
                            "text/plain",
                            b"Audio track not available",
                        )
                        .await;
                        return;
                    }
                    Err(_) => {
                        write_simple_response(
                            &mut stream,
                            "500 Internal Server Error",
                            "text/plain",
                            b"Track extraction task failed",
                        )
                        .await;
                        return;
                    }
                }
            }

            stream_file(
                &mut stream,
                &cache_path,
                "audio/mp4",
                req.range.as_deref(),
                head_only,
            )
            .await;
            return;
        }

        let id = rest;
        if !is_valid_clip_id(id) {
            write_simple_response(
                &mut stream,
                "400 Bad Request",
                "text/plain",
                b"Invalid clip id",
            )
            .await;
            return;
        }
        let db_ref = Arc::clone(&db);
        let id_owned = id.to_string();
        let clip_opt = tokio::task::spawn_blocking(move || db_ref.get_clip_any(&id_owned)).await;
        match clip_opt {
            Ok(Ok(Some(clip))) => {
                stream_file(
                    &mut stream,
                    Path::new(&clip.file_path),
                    "video/mp4",
                    req.range.as_deref(),
                    head_only,
                )
                .await;
            }
            Ok(Ok(None)) => {
                write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Clip not found")
                    .await;
            }
            _ => {
                write_simple_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain",
                    b"Database error",
                )
                .await;
            }
        }
        return;
    }

    if let Some(id) = req.path.strip_prefix("/media/thumb/") {
        if !is_valid_clip_id(id) {
            write_simple_response(
                &mut stream,
                "400 Bad Request",
                "text/plain",
                b"Invalid clip id",
            )
            .await;
            return;
        }
        let db_ref = Arc::clone(&db);
        let id_owned = id.to_string();
        let clip_opt = tokio::task::spawn_blocking(move || db_ref.get_clip_any(&id_owned)).await;
        let clip = match clip_opt {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => {
                write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Clip not found")
                    .await;
                return;
            }
            _ => {
                write_simple_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain",
                    b"Database error",
                )
                .await;
                return;
            }
        };

        if !Path::new(&clip.file_path).is_file() {
            write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Clip file missing")
                .await;
            return;
        }

        let existing = clip
            .thumbnail_path
            .as_deref()
            .filter(|s| s.ends_with("-v2.jpg"))
            .map(PathBuf::from)
            .filter(|p| p.exists());

        let thumb_path = if let Some(p) = existing {
            p
        } else {
            let out_path = data_dir
                .join("cache")
                .join("thumbs")
                .join(format!("{id}-v2.jpg"));
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent).await;
            }
            let src_path = PathBuf::from(&clip.file_path);
            let out_clone = out_path.clone();
            let gen_res = tokio::task::spawn_blocking(move || {
                generate_thumbnail_jpeg(&src_path, &out_clone, None, 480)
            })
            .await;
            match gen_res {
                Ok(Ok(saved_path)) => {
                    let saved_str = saved_path.to_string_lossy().to_string();
                    let db_ref = Arc::clone(&db);
                    let id_owned = id.to_string();
                    let _ = tokio::task::spawn_blocking(move || {
                        db_ref.update_clip_media_paths(&id_owned, Some(&saved_str), None)
                    })
                    .await;
                    saved_path
                }
                Ok(Err(err)) => {
                    debug!("Thumbnail generation failed for clip {id}: {err}");
                    write_simple_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "text/plain",
                        b"Thumbnail generation failed",
                    )
                    .await;
                    return;
                }
                Err(_) => {
                    write_simple_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "text/plain",
                        b"Thumbnail task failed",
                    )
                    .await;
                    return;
                }
            }
        };

        stream_file(
            &mut stream,
            &thumb_path,
            "image/jpeg",
            req.range.as_deref(),
            head_only,
        )
        .await;
        return;
    }

    if let Some(id) = req.path.strip_prefix("/media/storyboard/") {
        if !is_valid_clip_id(id) {
            write_simple_response(
                &mut stream,
                "400 Bad Request",
                "text/plain",
                b"Invalid clip id",
            )
            .await;
            return;
        }
        let db_ref = Arc::clone(&db);
        let id_owned = id.to_string();
        let clip_opt = tokio::task::spawn_blocking(move || db_ref.get_clip_any(&id_owned)).await;
        let clip = match clip_opt {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => {
                write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Clip not found")
                    .await;
                return;
            }
            _ => {
                write_simple_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain",
                    b"Database error",
                )
                .await;
                return;
            }
        };

        if !Path::new(&clip.file_path).is_file() {
            write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Clip file missing")
                .await;
            return;
        }

        let existing = clip
            .storyboard_path
            .as_deref()
            .filter(|s| s.ends_with("-v2.jpg"))
            .map(PathBuf::from)
            .filter(|p| p.exists());

        let sb_path = if let Some(p) = existing {
            p
        } else {
            let out_path = data_dir
                .join("cache")
                .join("storyboards")
                .join(format!("{id}-v2.jpg"));
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent).await;
            }
            let src_path = PathBuf::from(&clip.file_path);
            let out_clone = out_path.clone();
            let gen_res = tokio::task::spawn_blocking(move || {
                generate_storyboard_jpeg(&src_path, &out_clone, 8, 160)
            })
            .await;
            match gen_res {
                Ok(Ok(saved_path)) => {
                    let saved_str = saved_path.to_string_lossy().to_string();
                    let db_ref = Arc::clone(&db);
                    let id_owned = id.to_string();
                    let _ = tokio::task::spawn_blocking(move || {
                        db_ref.update_clip_media_paths(&id_owned, None, Some(&saved_str))
                    })
                    .await;
                    saved_path
                }
                Ok(Err(err)) => {
                    debug!("Storyboard generation failed for clip {id}: {err}");
                    write_simple_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "text/plain",
                        b"Storyboard generation failed",
                    )
                    .await;
                    return;
                }
                Err(_) => {
                    write_simple_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "text/plain",
                        b"Storyboard task failed",
                    )
                    .await;
                    return;
                }
            }
        };

        stream_file(
            &mut stream,
            &sb_path,
            "image/jpeg",
            req.range.as_deref(),
            head_only,
        )
        .await;
        return;
    }

    write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Not found").await;
}
