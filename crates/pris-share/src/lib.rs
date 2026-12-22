use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ShareError {
    #[error("Invalid share slug: {0}")]
    InvalidSlug(String),
    #[error("Share provider error: {0}")]
    Provider(String),
    #[error("Not implemented yet in Phase 0: {0}")]
    NotImplemented(&'static str),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShareRequest {
    pub clip_id: String,
    pub title: String,
    pub game_name: Option<String>,
    pub video_path: String,
    pub thumbnail_path: Option<String>,
    pub width: u32,
    pub height: u32,
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShareResult {
    pub slug: String,
    pub public_url: String,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShareHealth {
    pub ok: bool,
    pub provider: String,
    pub detail: Option<String>,
}

pub trait ShareProvider: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn publish(&self, request: &ShareRequest) -> Result<ShareResult, ShareError>;
    fn revoke(&self, slug: &str) -> Result<(), ShareError>;
    fn health_check(&self) -> ShareHealth;
}

/// Generates a 128-bit CSPRNG URL-safe hex slug (32 lowercase hex chars).
pub fn generate_slug() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Strict slug validator preventing empty values, separators, and path traversal.
pub fn validate_slug(slug: &str) -> Result<&str, ShareError> {
    if slug.is_empty() || slug.len() > 64 {
        return Err(ShareError::InvalidSlug("slug length out of range".to_string()));
    }
    if slug.contains("..") || slug.contains('/') || slug.contains('\\') {
        return Err(ShareError::InvalidSlug("path traversal rejected".to_string()));
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ShareError::InvalidSlug(
            "slug must be ASCII alphanumeric, '-', or '_'".to_string(),
        ));
    }
    Ok(slug)
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Renders an OpenGraph-enabled HTML page for Discord inline video embeds and browser playback.
pub fn render_embed_html(
    base_url: &str,
    slug: &str,
    title: &str,
    game_name: Option<&str>,
    width: u32,
    height: u32,
) -> Result<String, ShareError> {
    validate_slug(slug)?;
    let base = base_url.trim_end_matches('/');
    let page_url = format!("{base}/c/{slug}");
    let video_url = format!("{base}/c/{slug}/video.mp4");
    let thumb_url = format!("{base}/c/{slug}/thumb.jpg");
    let display_title = match game_name {
        Some(g) if !g.trim().is_empty() => format!("{title} — {g}"),
        _ => title.to_string(),
    };

    let e_title = escape_html(&display_title);
    let e_page = escape_html(&page_url);
    let e_video = escape_html(&video_url);
    let e_thumb = escape_html(&thumb_url);

    Ok(format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{e_title}</title>
  <meta property="og:type" content="video.other" />
  <meta property="og:title" content="{e_title}" />
  <meta property="og:url" content="{e_page}" />
  <meta property="og:image" content="{e_thumb}" />
  <meta property="og:video" content="{e_video}" />
  <meta property="og:video:secure_url" content="{e_video}" />
  <meta property="og:video:type" content="video/mp4" />
  <meta property="og:video:width" content="{width}" />
  <meta property="og:video:height" content="{height}" />
  <style>
    body {{ margin: 0; background: #0f1115; color: #f3f4f6; font-family: system-ui, sans-serif; display: grid; place-items: center; min-height: 100vh; }}
    main {{ width: min(96vw, 1120px); padding: 20px; }}
    video {{ width: 100%; max-height: 78vh; border-radius: 10px; background: #000; }}
    header {{ display: flex; justify-content: space-between; align-items: center; margin-bottom: 12px; gap: 12px; }}
    a.dl {{ color: #93c5fd; text-decoration: none; font-size: 14px; }}
  </style>
</head>
<body>
  <main>
    <header>
      <strong>{e_title}</strong>
      <a class="dl" href="{e_video}" download>Download MP4</a>
    </header>
    <video controls playsinline preload="metadata" poster="{e_thumb}" src="{e_video}"></video>
  </main>
</body>
</html>
"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_generation_is_valid_and_unique() {
        let a = generate_slug();
        let b = generate_slug();
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(validate_slug(&a).is_ok());
    }

    #[test]
    fn slug_validation_rejects_traversal() {
        assert!(validate_slug("").is_err());
        assert!(validate_slug("../etc").is_err());
        assert!(validate_slug("a/b").is_err());
        assert!(validate_slug("a\\b").is_err());
        assert!(validate_slug("bad slug!").is_err());
    }

    #[test]
    fn embed_html_contains_og_tags_and_escapes() {
        let html = render_embed_html(
            "https://clips.example.com",
            "0123456789abcdef",
            "Clutch <1v5>",
            Some("CS2"),
            1920,
            1080,
        )
        .unwrap();
        assert!(html.contains(r#"property="og:type" content="video.other""#));
        assert!(html.contains(r#"property="og:video" content="https://clips.example.com/c/0123456789abcdef/video.mp4""#));
        assert!(html.contains(r#"property="og:video:secure_url""#));
        assert!(html.contains(r#"property="og:image" content="https://clips.example.com/c/0123456789abcdef/thumb.jpg""#));
        assert!(html.contains("Clutch &lt;1v5&gt;"));
        assert!(!html.contains("Clutch <1v5>"));
        assert!(html.contains("<video controls playsinline"));
    }
}
