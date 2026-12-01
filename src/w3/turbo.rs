//! The Turborepo remote cache protocol (`/v8`), for the owners that have the `turbo` flag.
//!
//! Tenancy comes from the token only: every query filters on the token's owner, and the bytes of
//! an artifact live under `turbo/<ownerId>/<hash>/blob`. `teamId` and `slug` are ignored.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use futures_util::{StreamExt as _, TryStreamExt as _};
use sea_orm::sea_query::OnConflict;
use sea_orm::{ColumnTrait as _, EntityTrait as _, IntoActiveModel as _, QueryFilter as _};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use super::config::W3Config;
use super::entities::turbo_artifacts as table;
use super::turbo_auth::{Mode, TokenError, TurboToken, TurboVerifier, bearer};
use crate::db::now_ms;
use crate::routes::AppState;
use crate::storage::{ReadError, UploadKind};

/// Longest hash accepted, in bytes; turbo's are 16 hex digits.
const MAX_HASH_BYTES: usize = 128;
/// Hashes one batch query may ask about.
const MAX_QUERY_HASHES: usize = 1000;
/// Bodies of the small JSON endpoints.
const JSON_BODY_LIMIT: usize = 1024 * 1024;
/// A hit is recorded as an access at most this often per artifact.
const ACCESS_RESOLUTION_MS: i64 = 60_000;
/// Longest header value kept as metadata.
const MAX_HEADER_BYTES: usize = 255;

/// What the fork keeps for the Turborepo remote cache.
#[derive(Debug)]
pub(crate) struct Turbo {
    pub(crate) enabled: bool,
    pub(crate) verifier: TurboVerifier,
    pub(crate) max_artifact_bytes: u64,
}

impl Turbo {
    pub(crate) fn new(config: &W3Config) -> Self {
        Self {
            enabled: config.turbo_enabled,
            verifier: TurboVerifier::new(
                config.turbo_token_secret.as_ref(),
                config.turbo_token_secret_previous.as_ref(),
            ),
            max_artifact_bytes: config.turbo_max_artifact_bytes,
        }
    }
}

/// The top-level storage folder of every turbo artifact.
pub(crate) const STORAGE_ROOT: &str = "turbo";

/// The folder of an artifact in storage.
fn folder(owner_id: &str, hash: &str) -> String {
    format!("{STORAGE_ROOT}/{owner_id}/{hash}")
}

fn blob(owner_id: &str, hash: &str) -> String {
    format!("{}/blob", folder(owner_id, hash))
}

/// Turbo's own hashes are hex; anything that could name a path is refused.
fn valid_hash(hash: &str) -> bool {
    !hash.is_empty()
        && hash.len() <= MAX_HASH_BYTES
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response()
}

fn internal(failure: impl std::fmt::Display) -> Response {
    tracing::error!(error = %failure, "turbo request failed");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "internal error",
    )
}

/// 403 that makes turbo stop asking for the rest of its run.
fn disabled() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "remote_caching_disabled",
        "Remote caching is disabled for this team",
    )
}

fn read_only() -> Response {
    error(StatusCode::FORBIDDEN, "forbidden", "read only")
}

/// A valid token of an owner that has turbo on, at an epoch not revoked.
fn authorize(state: &AppState, headers: &HeaderMap) -> Result<TurboToken, Box<Response>> {
    let token = bearer(headers)
        .and_then(|token| state.w3.turbo.verifier.verify(token))
        .map_err(|reason: TokenError| {
            Box::new(error(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                reason.reason(),
            ))
        })?;
    match state.w3.owners.turbo_epoch(&token.owner_id) {
        Some(epoch) if token.epoch >= epoch => Ok(token),
        _ => Err(Box::new(disabled())),
    }
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= MAX_HEADER_BYTES)
        .map(str::to_owned)
}

fn artifact_headers(response: &mut Response, row: &table::Model) {
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(CONTENT_LENGTH, HeaderValue::from(row.size_bytes.max(0)));
    headers.insert("x-artifact-duration", HeaderValue::from(row.duration_ms));
    if let Some(tag) = row
        .tag
        .as_deref()
        .and_then(|tag| HeaderValue::from_str(tag).ok())
    {
        headers.insert("x-artifact-tag", tag);
    }
}

async fn find(
    state: &AppState,
    owner_id: &str,
    hash: &str,
) -> Result<Option<table::Model>, Box<Response>> {
    table::Entity::find_by_id((owner_id.to_owned(), hash.to_owned()))
        .one(&state.storage.db.pool)
        .await
        .map_err(|failure| Box::new(internal(failure)))
}

/// `GET /v8/artifacts/{hash}`
async fn get_artifact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(hash): Path<String>,
) -> Response {
    let token = match authorize(&state, &headers) {
        Ok(token) => token,
        Err(response) => return *response,
    };
    if !valid_hash(&hash) {
        return error(StatusCode::NOT_FOUND, "not_found", "artifact not found");
    }
    let row = match find(&state, &token.owner_id, &hash).await {
        Ok(Some(row)) => row,
        Ok(None) => return error(StatusCode::NOT_FOUND, "not_found", "artifact not found"),
        Err(response) => return *response,
    };
    let download = match state
        .storage
        .adapter
        .download_stream(&blob(&token.owner_id, &hash), None)
        .await
    {
        Ok(download) => download,
        Err(ReadError::NotFound(_)) => {
            // The bytes are gone; the row must not promise them.
            drop(
                table::Entity::delete_by_id((token.owner_id.clone(), hash.clone()))
                    .exec(&state.storage.db.pool)
                    .await,
            );
            return error(StatusCode::NOT_FOUND, "not_found", "artifact not found");
        }
        Err(error) => return internal(error),
    };
    touch(&state, &row).await;
    let mut response = Response::new(Body::from_stream(download.stream));
    artifact_headers(&mut response, &row);
    response
}

/// Records an access for LRU eviction, without writing on every hit.
async fn touch(state: &AppState, row: &table::Model) {
    let now = now_ms();
    if now.saturating_sub(row.last_accessed_at) < ACCESS_RESOLUTION_MS {
        return;
    }
    let result = table::Entity::update_many()
        .col_expr(table::Column::LastAccessedAt, now.into())
        .filter(table::Column::OwnerId.eq(row.owner_id.as_str()))
        .filter(table::Column::Hash.eq(row.hash.as_str()))
        .exec(&state.storage.db.pool)
        .await;
    if let Err(error) = result {
        tracing::warn!(%error, "recording a turbo access failed");
    }
}

/// `HEAD /v8/artifacts/{hash}`
async fn head_artifact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(hash): Path<String>,
) -> Response {
    let token = match authorize(&state, &headers) {
        Ok(token) => token,
        Err(response) => return *response,
    };
    if !valid_hash(&hash) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match find(&state, &token.owner_id, &hash).await {
        Ok(Some(row)) => {
            let mut response = Response::new(Body::empty());
            artifact_headers(&mut response, &row);
            response
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(response) => *response,
    }
}

/// Streams a request body into storage, hashing it and refusing more than the limit; returns
/// the digest state and the byte count.
async fn receive(
    state: &AppState,
    token: &TurboToken,
    hash: &str,
    body: Body,
    announced: Option<u64>,
) -> Result<(Sha256, u64), Box<Response>> {
    let max = state.w3.turbo.max_artifact_bytes;
    let progress = Arc::new(Mutex::new((Sha256::new(), 0_u64)));
    let exceeded = Arc::new(AtomicBool::new(false));
    let stream = {
        let (progress, exceeded) = (Arc::clone(&progress), Arc::clone(&exceeded));
        body.into_data_stream()
            .map_err(io::Error::other)
            .map(move |chunk| {
                let chunk = chunk?;
                let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
                let length = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                progress.1 = progress.1.saturating_add(length);
                if progress.1 > max {
                    exceeded.store(true, Ordering::Relaxed);
                    return Err(io::Error::other("artifact too large"));
                }
                progress.0.update(&chunk);
                drop(progress);
                Ok(chunk)
            })
            .boxed()
    };
    let uploaded = state
        .storage
        .adapter
        .upload_stream(
            &blob(&token.owner_id, hash),
            stream,
            UploadKind::Part { length: announced },
        )
        .await;
    if exceeded.load(Ordering::Relaxed) {
        return Err(Box::new(too_large()));
    }
    if let Err(failure) = uploaded {
        return Err(Box::new(internal(failure)));
    }
    let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
    Ok((std::mem::take(&mut progress.0), progress.1))
}

fn too_large() -> Response {
    error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        "artifact too large",
    )
}

/// `PUT /v8/artifacts/{hash}`
async fn put_artifact(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let token = match authorize(&state, &headers) {
        Ok(token) => token,
        Err(response) => return *response,
    };
    if token.mode == Mode::Ro {
        return read_only();
    }
    if !valid_hash(&hash) {
        return error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "invalid artifact hash",
        );
    }
    let max = state.w3.turbo.max_artifact_bytes;
    let announced = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if announced.is_some_and(|length| length > max) {
        return too_large();
    }

    let (hasher, size) = match receive(&state, &token, &hash, body, announced).await {
        Ok(received) => received,
        Err(response) => return *response,
    };
    let now = now_ms();
    let row = table::Model {
        owner_id: token.owner_id.clone(),
        hash: hash.clone(),
        size_bytes: i64::try_from(size).unwrap_or(i64::MAX),
        duration_ms: header_text(&headers, "x-artifact-duration")
            .and_then(|value| value.parse::<i64>().ok())
            .map_or(0, |value| value.max(0)),
        tag: header_text(&headers, "x-artifact-tag"),
        sha: header_text(&headers, "x-artifact-sha"),
        dirty_hash: header_text(&headers, "x-artifact-dirty-hash"),
        content_sha256: format!("{:x}", hasher.finalize()),
        repo_id: token.repo_id.clone(),
        // A read-only token never gets here, so whoever writes is trusted to.
        trusted: true,
        created_at: now,
        last_accessed_at: now,
    };
    let stored = table::Entity::insert(row.into_active_model())
        .on_conflict(
            OnConflict::columns([table::Column::OwnerId, table::Column::Hash])
                .update_columns([
                    table::Column::SizeBytes,
                    table::Column::DurationMs,
                    table::Column::Tag,
                    table::Column::Sha,
                    table::Column::DirtyHash,
                    table::Column::ContentSha256,
                    table::Column::RepoId,
                    table::Column::Trusted,
                    table::Column::LastAccessedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(&state.storage.db.pool)
        .await;
    match stored {
        Ok(_) => Json(json!({ "urls": [format!("/v8/artifacts/{hash}")] })).into_response(),
        Err(failure) => internal(failure),
    }
}

#[derive(Debug, Deserialize)]
struct QueryBody {
    hashes: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryHit {
    task_duration_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dirty_hash: Option<String>,
}

/// `POST /v8/artifacts`: which of the hashes exist.
async fn query_artifacts(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let token = match authorize(&state, &parts.headers) {
        Ok(token) => token,
        Err(response) => return *response,
    };
    let Ok(bytes) = axum::body::to_bytes(body, JSON_BODY_LIMIT).await else {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "body too large",
        );
    };
    let Ok(query) = serde_json::from_slice::<QueryBody>(&bytes) else {
        return error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "expected {\"hashes\": [...]}",
        );
    };
    if query.hashes.len() > MAX_QUERY_HASHES {
        return error(StatusCode::BAD_REQUEST, "bad_request", "too many hashes");
    }
    let asked: Vec<&String> = query
        .hashes
        .iter()
        .filter(|hash| valid_hash(hash))
        .collect();
    let rows = match table::Entity::find()
        .filter(table::Column::OwnerId.eq(token.owner_id.as_str()))
        .filter(table::Column::Hash.is_in(asked))
        .all(&state.storage.db.pool)
        .await
    {
        Ok(rows) => rows,
        Err(failure) => return internal(failure),
    };
    let mut answer: BTreeMap<String, Option<QueryHit>> =
        query.hashes.into_iter().map(|hash| (hash, None)).collect();
    for row in rows {
        answer.insert(
            row.hash,
            Some(QueryHit {
                task_duration_ms: row.duration_ms,
                sha: row.sha,
                dirty_hash: row.dirty_hash,
            }),
        );
    }
    Json(answer).into_response()
}

/// `POST /v8/artifacts/events`: analytics are accepted and discarded.
async fn events(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(response) = authorize(&state, &parts.headers) {
        return *response;
    }
    // Drain a bounded amount so the client sees its request taken.
    drop(axum::body::to_bytes(body, JSON_BODY_LIMIT).await);
    Json(json!({})).into_response()
}

/// `GET /v8/artifacts/status`
async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match authorize(&state, &headers) {
        Ok(_) => Json(json!({ "status": "enabled" })).into_response(),
        Err(response) => *response,
    }
}

async fn not_served() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "not_found",
        "turbo remote cache is off",
    )
}

/// The `/v8` routes. With `TURBO_ENABLED` off every path under it is a 404.
pub(crate) fn router(turbo: &Turbo) -> axum::Router<AppState> {
    if !turbo.enabled {
        return axum::Router::new().fallback(not_served);
    }
    axum::Router::new()
        .route("/artifacts", post(query_artifacts))
        .route("/artifacts/events", post(events))
        .route("/artifacts/status", get(status))
        .route(
            "/artifacts/{hash}",
            get(get_artifact).head(head_artifact).put(put_artifact),
        )
}
