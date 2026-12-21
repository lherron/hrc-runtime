//! `POST /v1/sessions/images` and `POST /v1/federation/seat-image` (T-16986).
//! Writes one validated image on a seat's home node and returns its path.
//! Routing uses `session_home::home` (max 5s registry cache, never the
//! non-expiring foreign-read memo) so the file lands on the machine that hosts
//! the seat's terminal. Decode and file I/O run off tokio's async workers.
use super::{claim_start, request_headers, session_home, transport_text};
use crate::server::{ApiError, Shared, io, runtime_views, stderr_json, turns::parse};
use axum::{
    Json,
    body::Bytes,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

pub const ROUTE: &str = "/v1/sessions/images";
pub const PATH: &str = "/v1/federation/seat-image";
pub const FIELDS: [&str; 2] = ["sessionRef", "data"];
pub const CAPABILITY: &str = "seatImage";
pub const MAX_BYTES: usize = 20 * 1024 * 1024;
const MAX_BASE64_LEN: usize = MAX_BYTES.div_ceil(3) * 4;
const LABEL: &str = "seat image";
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageKind {
    pub(crate) media_type: &'static str,
    pub(crate) ext: &'static str,
}

pub(crate) fn detect_image(bytes: &[u8]) -> Option<ImageKind> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageKind {
            media_type: "image/png",
            ext: "png",
        })
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageKind {
            media_type: "image/jpeg",
            ext: "jpg",
        })
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageKind {
            media_type: "image/gif",
            ext: "gif",
        })
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageKind {
            media_type: "image/webp",
            ext: "webp",
        })
    } else {
        None
    }
}

fn too_large() -> ApiError {
    ApiError::domain(
        StatusCode::PAYLOAD_TOO_LARGE,
        "image_too_large",
        format!("image exceeds maximum size of {MAX_BYTES} bytes"),
        Some(json!({"limitBytes": MAX_BYTES})),
    )
}

fn unsupported_type() -> ApiError {
    ApiError::domain(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "image_type_unsupported",
        "image must be PNG, JPEG, GIF or WebP",
        None,
    )
}

fn session_home_unknown(scope: &str) -> ApiError {
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "session_home_unknown",
        "the registry could not say where this scope is homed",
        Some(json!({"scopeRef": scope, "retryable": true})),
    )
}

fn unavailable(home: &str, message: impl Into<String>, cause: Option<String>) -> ApiError {
    let mut detail = json!({"homeNodeId": home, "retryable": true});
    if let Some(cause) = cause {
        detail["cause"] = cause.into();
    }
    ApiError::domain(
        StatusCode::SERVICE_UNAVAILABLE,
        "runtime_unavailable",
        message,
        Some(detail),
    )
}

/// Name the home on an error this node raises about it.
fn at(home: &str, mut error: ApiError) -> ApiError {
    let detail = error.detail.get_or_insert_with(|| json!({}));
    if detail["reason"] == "peer_upgrade_required" {
        error.code = "peer_upgrade_required";
    }
    detail["homeNodeId"] = home.into();
    error
}

pub(crate) fn decode_image(data: &str) -> Result<(Vec<u8>, ImageKind), ApiError> {
    if data.len() > MAX_BASE64_LEN {
        return Err(too_large());
    }
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| parse::bad("data must be padded standard base64", "data"))?;
    if bytes.len() > MAX_BYTES {
        return Err(too_large());
    }
    let kind = detect_image(&bytes).ok_or_else(unsupported_type)?;
    Ok((bytes, kind))
}

struct ParsedRequest {
    session_ref: String,
    scope: String,
    data: String,
}

fn parse_request_bytes(body: &[u8]) -> Result<ParsedRequest, ApiError> {
    let raw = crate::server::parse_body(body)?;
    if !raw.is_object() {
        return Err(parse::not_object());
    }
    parse::reject_unknown(&raw, &FIELDS, None)?;
    let session_ref = parse::required(&raw, "sessionRef")?;
    let data = match raw.get("data") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(parse::bad("data must be a string", "data")),
        None => return Err(parse::bad("data is required", "data")),
    };
    let (scope, _) = runtime_views::parse_target_ref(&session_ref)?;
    let scope = scope.to_owned();
    Ok(ParsedRequest {
        session_ref,
        scope,
        data,
    })
}

async fn parse_off_worker(body: Bytes) -> Result<ParsedRequest, ApiError> {
    tokio::task::spawn_blocking(move || parse_request_bytes(&body))
        .await
        .map_err(anyhow::Error::from)?
}

/// Normalize path separators to the host OS's native separator without adding
/// Windows `\\?\` verbatim prefixes.
fn absolute_native_path(root: &Path) -> std::io::Result<PathBuf> {
    let abs = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()?.join(root)
    };
    Ok(abs.components().collect())
}

pub(crate) fn write_image_file(
    runtime_root: &Path,
    bytes: &[u8],
    kind: ImageKind,
) -> anyhow::Result<(String, String)> {
    let images_dir = absolute_native_path(runtime_root)?.join("images");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(&images_dir)?;
        std::fs::set_permissions(&images_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&images_dir)?;
    }
    let file_name = format!("{}.{}", uuid::Uuid::new_v4(), kind.ext);
    let file_path = images_dir.join(&file_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&file_path)?;
    let write_result = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&file_path);
        return Err(err.into());
    }
    Ok((file_path.to_string_lossy().into_owned(), file_name))
}

async fn store_local(
    server: &Shared,
    session_ref: &str,
    data: String,
) -> Result<Response, ApiError> {
    let (bytes, kind) = tokio::task::spawn_blocking(move || decode_image(&data))
        .await
        .map_err(anyhow::Error::from)??;
    if runtime_views::find_target_session(server, session_ref)?.is_none() {
        return Err(io::unknown_session(session_ref));
    }
    let size = bytes.len();
    let runtime_root = server.runtime.clone();
    let (path, file_name) =
        tokio::task::spawn_blocking(move || write_image_file(&runtime_root, &bytes, kind))
            .await
            .map_err(anyhow::Error::from)??;
    stderr_json(
        "info",
        "server",
        "seat.image.stored",
        json!({
            "sessionRef": session_ref,
            "mediaType": kind.media_type,
            "bytes": size,
            "fileName": file_name,
        }),
    );
    Ok(Json(json!({
        "path": path,
        "node": server.federation.node_id(),
        "mediaType": kind.media_type,
        "bytes": size,
    }))
    .into_response())
}

async fn forward(
    server: &Shared,
    home: &str,
    session_ref: String,
    data: String,
) -> Result<Response, ApiError> {
    // Check base64, size and signature off the async workers before anything
    // crosses the network, and build the peer payload in the same blocking call.
    let wire_body = tokio::task::spawn_blocking(move || {
        decode_image(&data)?;
        Ok::<_, ApiError>(json!({"sessionRef": session_ref, "data": data}).to_string())
    })
    .await
    .map_err(anyhow::Error::from)??;

    let Some(peer) = server.federation.peer(home) else {
        return Err(unavailable(
            home,
            "the seat's home is not a configured peer",
            None,
        ));
    };
    claim_start::require_capability(server, peer, LABEL, CAPABILITY)
        .await
        .map_err(|e| at(home, e))?;
    let url = claim_start::url(peer, LABEL, PATH).map_err(|e| at(home, e))?;
    let response = server
        .federation
        .http_client()
        .post(url)
        .bearer_auth(&peer.token)
        .headers(request_headers())
        .header("content-type", "application/json")
        .body(wire_body)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            unavailable(
                home,
                "the seat's home is unreachable",
                Some(transport_text(&error)),
            )
        })?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|error| {
        unavailable(
            home,
            "the seat's home returned an unreadable answer",
            Some(error.to_string()),
        )
    })?;
    if status == StatusCode::NOT_FOUND && body["error"]["code"] == "not_found" {
        return Err(at(home, claim_start::upgrade_required(home, LABEL)));
    }
    let answered = if status.is_success() {
        body["path"].is_string()
            && body["node"].is_string()
            && body["mediaType"].is_string()
            && body["bytes"].is_u64()
    } else {
        body["error"]["code"].is_string()
    };
    if !answered {
        return Err(unavailable(
            home,
            format!("malformed answer (HTTP {status})"),
            None,
        ));
    }
    Ok(claim_start::relay(status, &body))
}

/// Local door: `POST /v1/sessions/images`.
pub async fn handle(server: &Shared, body: Bytes) -> Result<Response, ApiError> {
    let req = parse_off_worker(body).await?;
    let home = session_home::home(server, &req.scope).await;
    match home["state"].as_str() {
        Some("local" | "unbound") => store_local(server, &req.session_ref, req.data).await,
        Some("foreign") => {
            let Some(node) = home["nodeId"].as_str() else {
                return Err(session_home_unknown(&req.scope));
            };
            forward(server, node, req.session_ref, req.data).await
        }
        _ => Err(session_home_unknown(&req.scope)),
    }
}

/// Peer door: `POST /v1/federation/seat-image`. Never forwards again.
pub async fn receive(server: &Shared, body: Bytes) -> Result<Response, ApiError> {
    let req = parse_off_worker(body).await?;
    let home = session_home::home(server, &req.scope).await;
    match home["state"].as_str() {
        Some("local" | "unbound") => store_local(server, &req.session_ref, req.data).await,
        Some("foreign") => {
            let other = home["nodeId"].as_str().unwrap_or("unknown");
            Err(ApiError::domain(
                StatusCode::CONFLICT,
                "stale_context",
                "the seat is homed on another node",
                Some(json!({"sessionRef": req.session_ref, "homeNodeId": other})),
            ))
        }
        _ => Err(session_home_unknown(&req.scope)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_the_four_supported_signatures_and_refuses_others() {
        assert_eq!(
            detect_image(b"\x89PNG\r\n\x1a\nrest"),
            Some(ImageKind {
                media_type: "image/png",
                ext: "png",
            })
        );
        assert_eq!(
            detect_image(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(ImageKind {
                media_type: "image/jpeg",
                ext: "jpg",
            })
        );
        assert_eq!(
            detect_image(b"GIF87a..."),
            Some(ImageKind {
                media_type: "image/gif",
                ext: "gif",
            })
        );
        assert_eq!(
            detect_image(b"GIF89a..."),
            Some(ImageKind {
                media_type: "image/gif",
                ext: "gif",
            })
        );
        assert_eq!(
            detect_image(b"RIFF\x00\x00\x00\x00WEBP"),
            Some(ImageKind {
                media_type: "image/webp",
                ext: "webp",
            })
        );

        for unsupported in [
            b"".as_slice(),
            b"%PDF-1.7\n",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            b"BM\x00\x00\x00\x00",
            b"RIFF\x00\x00\x00\x00WAVE",
            b"RIFF\x00\x00\x00\x00WEB",
            b"\x89PNG\r\n\x1a",
            b"GIF90a",
        ] {
            assert_eq!(detect_image(unsupported), None, "{unsupported:?}");
        }
    }

    #[test]
    fn decode_enforces_standard_padded_base64_and_size_limit() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00";
        let encoded = STANDARD.encode(png);
        let (decoded, kind) = decode_image(&encoded).unwrap();
        assert_eq!(decoded, png);
        assert_eq!(kind.media_type, "image/png");

        // Unpadded base64 is refused as malformed_request.
        let unpadded = encoded.trim_end_matches('=');
        assert_ne!(unpadded, encoded);
        let err = decode_image(unpadded).unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (StatusCode::BAD_REQUEST, "malformed_request")
        );

        // Whitespace and URL-safe alphabet are refused as malformed_request.
        let err = decode_image(&format!("{encoded}\n")).unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (StatusCode::BAD_REQUEST, "malformed_request")
        );
        let err = decode_image("----").unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (StatusCode::BAD_REQUEST, "malformed_request")
        );

        // Unsupported signature is 415.
        let pdf = STANDARD.encode(b"%PDF-1.7\n");
        let err = decode_image(&pdf).unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, "image_type_unsupported")
        );

        // Exact 20 MiB passes.
        let mut exact = vec![0u8; MAX_BYTES];
        exact[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let exact_b64 = STANDARD.encode(&exact);
        assert_eq!(exact_b64.len(), MAX_BASE64_LEN);
        let (decoded, kind) = decode_image(&exact_b64).unwrap();
        assert_eq!(decoded.len(), MAX_BYTES);
        assert_eq!(kind.media_type, "image/png");

        // 20 MiB + 1 byte (same base64 length as 20 MiB, no trailing '=') is refused 413.
        let mut plus_one = vec![0u8; MAX_BYTES + 1];
        plus_one[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let plus_one_b64 = STANDARD.encode(&plus_one);
        assert_eq!(plus_one_b64.len(), MAX_BASE64_LEN);
        let err = decode_image(&plus_one_b64).unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (StatusCode::PAYLOAD_TOO_LARGE, "image_too_large")
        );
        assert_eq!(err.detail.unwrap()["limitBytes"], MAX_BYTES);

        // Encoded length past MAX_BASE64_LEN is refused 413 before decoding even invalid bytes.
        let over_encoded = "!".repeat(MAX_BASE64_LEN + 1);
        let err = decode_image(&over_encoded).unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (StatusCode::PAYLOAD_TOO_LARGE, "image_too_large")
        );
        assert_eq!(err.detail.unwrap()["limitBytes"], MAX_BYTES);
    }
}
