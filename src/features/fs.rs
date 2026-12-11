//! `GET /api/fs/read/*` — the file bytes Rune's file panel and previews read.
//!
//! This is an opencode protocol feature, not a Rune-only route: the response is
//! the file itself, never a JSON envelope. The path is resolved against the
//! request's `location[directory]`; both sides are canonicalized, so a symlink
//! cannot walk a remote client outside the directory it named.

use std::collections::HashMap;
use std::path::{Component, Path as FsPath, PathBuf};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use serde_json::json;

use crate::Store;

/// Rune reads files inline up to this size; larger files are refused instead
/// of turning a preview into a multi-megabyte response.
const MAX_READ_BYTES: u64 = 16 << 20;

pub fn routes(router: Router<Store>) -> Router<Store> {
    router.route("/api/fs/read/{*path}", get(read))
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "message": message.into() }))).into_response()
}

/// The requested path under `directory`, before canonicalization.
///
/// Absolute paths and `..` are refused: Rune resolves an absolute file to its
/// parent directory plus a basename before it asks, so a well-behaved client
/// never needs either here. The canonical check below is the symlink guard.
fn requested_path(directory: &str, path: &str) -> Option<PathBuf> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let relative = FsPath::new(path);
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(FsPath::new(directory).join(relative))
}

fn content_type(path: &str) -> &'static str {
    match FsPath::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs" | "ts" | "tsx" | "jsx") => "text/javascript; charset=utf-8",
        Some("md" | "markdown" | "txt" | "toml" | "yaml" | "yml" | "rs" | "sh") => {
            "text/plain; charset=utf-8"
        }
        _ => "application/octet-stream",
    }
}

enum ReadFailure {
    NotFound,
    Forbidden,
    TooLarge,
    Io,
}

async fn read(Path(path): Path<String>, Query(params): Query<HashMap<String, String>>) -> Response {
    let directory = params
        .get("location[directory]")
        .or_else(|| params.get("directory"))
        .filter(|directory| !directory.is_empty())
        .cloned()
        .unwrap_or_else(crate::default_directory);
    let Some(candidate) = requested_path(&directory, &path) else {
        return error(StatusCode::FORBIDDEN, "path escapes the requested directory");
    };
    let content_type = content_type(&path);
    // Canonicalize and read on the blocking pool, like fs/list and fs/find: a
    // stuck disk must not park an async worker.
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ReadFailure> {
            let base = std::fs::canonicalize(&directory).map_err(|_| ReadFailure::NotFound)?;
            let target = std::fs::canonicalize(&candidate).map_err(|_| ReadFailure::NotFound)?;
            if !target.starts_with(&base) {
                return Err(ReadFailure::Forbidden);
            }
            let metadata = std::fs::metadata(&target).map_err(|_| ReadFailure::NotFound)?;
            if !metadata.is_file() {
                return Err(ReadFailure::NotFound);
            }
            if metadata.len() > MAX_READ_BYTES {
                return Err(ReadFailure::TooLarge);
            }
            std::fs::read(&target).map_err(|_| ReadFailure::Io)
        }),
    )
    .await;
    let bytes = match read {
        Ok(Ok(Ok(bytes))) => bytes,
        Ok(Ok(Err(ReadFailure::NotFound))) => {
            return error(StatusCode::NOT_FOUND, "file not found");
        }
        Ok(Ok(Err(ReadFailure::Forbidden))) => {
            return error(StatusCode::FORBIDDEN, "path escapes the requested directory");
        }
        Ok(Ok(Err(ReadFailure::TooLarge))) => {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "file exceeds the 16 MiB read limit");
        }
        Ok(Ok(Err(ReadFailure::Io))) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read file");
        }
        Ok(Err(_)) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "file read task failed");
        }
        Err(_) => {
            return error(StatusCode::GATEWAY_TIMEOUT, "file read timed out");
        }
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        Body::from(bytes),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "antex-fs-read-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn params(dir: &FsPath) -> Query<HashMap<String, String>> {
        Query(HashMap::from([(
            "location[directory]".to_string(),
            dir.to_string_lossy().into_owned(),
        )]))
    }

    #[tokio::test]
    async fn a_file_inside_the_directory_is_served_as_bytes() {
        let dir = temp_dir("inside");
        std::fs::write(dir.join("hello.txt"), b"hello").expect("write");
        let response = read(Path("hello.txt".to_string()), params(&dir)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.expect("body");
        assert_eq!(&body[..], b"hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn parent_components_are_refused_before_touching_the_filesystem() {
        let dir = temp_dir("escape");
        let response = read(Path("../outside.txt".to_string()), params(&dir)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_out_of_the_directory_is_refused() {
        let dir = temp_dir("symlink");
        std::os::unix::fs::symlink("/etc/passwd", dir.join("passwd")).expect("symlink");
        let response = read(Path("passwd".to_string()), params(&dir)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_file_is_a_404() {
        let dir = temp_dir("missing");
        let response = read(Path("nope.txt".to_string()), params(&dir)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
