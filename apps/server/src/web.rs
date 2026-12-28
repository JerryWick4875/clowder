use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};

#[derive(Clone)]
pub struct WebState {
    pub web_dir: Arc<PathBuf>,
}

/// Serve built Web assets from the configured directory with a safe SPA fallback.
pub async fn serve_static(State(state): State<WebState>, request: Request<Body>) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed").into_response();
    }
    let Some(decoded) = decode_path(request.uri().path()) else {
        return not_found();
    };
    let root = state.web_dir.as_path();
    let relative = decoded.trim_start_matches('/');
    let is_spa_route = relative.is_empty() || Path::new(relative).extension().is_none();

    let candidate = if relative.is_empty() {
        root.join("index.html")
    } else {
        let joined = root.join(relative);
        if !is_safe_relative(relative) {
            return not_found();
        }
        if joined.is_file() {
            joined
        } else if is_spa_route {
            root.join("index.html")
        } else {
            return not_found();
        }
    };

    let Ok(root_canon) = tokio::fs::canonicalize(root).await else {
        return not_found();
    };
    let Ok(candidate_canon) = tokio::fs::canonicalize(&candidate).await else {
        return not_found();
    };
    if !candidate_canon.starts_with(&root_canon) {
        return not_found();
    }
    let bytes = match tokio::fs::read(&candidate_canon).await {
        Ok(bytes) => bytes,
        Err(_) => return not_found(),
    };
    let content_type = content_type_for(&candidate_canon);
    let cache = if candidate_canon
        .strip_prefix(&root_canon)
        .ok()
        .map(|rel| rel.starts_with("assets"))
        .unwrap_or(false)
    {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    let length = bytes.len();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache)
        .header(header::CONTENT_LENGTH, length.to_string())
        .header("x-content-type-options", "nosniff")
        .body(Body::from(if request.method() == Method::HEAD {
            Vec::new()
        } else {
            bytes
        }))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn not_found() -> Response {
    let mut response = (StatusCode::NOT_FOUND, "Not Found").into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn is_safe_relative(relative: &str) -> bool {
    let path = Path::new(relative);
    if path.is_absolute() {
        return false;
    }
    path.components().all(|component| match component {
        Component::Normal(part) => !part.to_string_lossy().starts_with('.'),
        _ => false,
    })
}

/// Percent-decode a URI path and reject traversal, separators or control bytes.
fn decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_value(bytes[index + 1])?;
                let low = hex_value(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    let text = String::from_utf8(out).ok()?;
    if text.contains('\0') || text.contains('\\') {
        return None;
    }
    let components: Vec<&str> = text.split('/').collect();
    if components
        .iter()
        .any(|part| *part == ".." || *part == "." || part.starts_with('.'))
    {
        return None;
    }
    Some(text)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn content_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("webmanifest") => "application/manifest+json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
