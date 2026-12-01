//! The Turborepo remote cache protocol (`/v8`), for the owners that have the `turbo` flag.
//!
//! Tenancy comes from the token only: every query filters on the token's owner, and the bytes of
//! an artifact live under `turbo/<ownerId>/<hash>/blob`. `teamId` and `slug` are ignored.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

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
use super::events::{EventKind, NewEvent};
use super::turbo_auth::{Mode, TokenError, TurboToken, TurboVerifier, bearer};
use super::turbo_store::{self, Limits};
use crate::db::now_ms;
use crate::routes::AppState;
use crate::storage::{Extent, ReadError, UploadKind};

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
    /// Bytes all artifacts may occupy together.
    pub(crate) max_bytes: u64,
    /// One eviction pass at a time, so that concurrent uploads do not evict the same rows twice.
    evicting: tokio::sync::Mutex<()>,
    /// One upload per artifact at a time, so that the blob and its row always describe the same
    /// bytes. Entries die with their last holder and are pruned on the next acquisition.
    uploading: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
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
            max_bytes: config.turbo_max_bytes,
            evicting: tokio::sync::Mutex::new(()),
            uploading: Mutex::new(HashMap::new()),
        }
    }

    /// Waits for any other upload of the same artifact; the lock is held as long as the guard.
    async fn lock_upload(&self, owner_id: &str, hash: &str) -> UploadGuard {
        let lock = {
            let mut uploading = self
                .uploading
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            uploading.retain(|_key, lock| lock.strong_count() > 0);
            let key = format!("{owner_id}/{hash}");
            uploading
                .get(&key)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    uploading.insert(key, Arc::downgrade(&lock));
                    lock
                })
        };
        UploadGuard(lock.lock_owned().await)
    }
}

/// Held while an artifact is being stored.
#[must_use]
struct UploadGuard(
    #[expect(dead_code, reason = "held for its drop")] tokio::sync::OwnedMutexGuard<()>,
);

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

/// Why a request was refused, as the event log and the metrics name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    BadToken,
    FlagOff,
    Epoch,
    ReadOnly,
    OverLimit,
    TooLarge,
}

impl Refusal {
    const fn as_str(self) -> &'static str {
        match self {
            Self::BadToken => "bad_token",
            Self::FlagOff => "flag_off",
            Self::Epoch => "epoch",
            Self::ReadOnly => "read_only",
            Self::OverLimit => "over_limit",
            Self::TooLarge => "too_large",
        }
    }

    /// Whether the refusal is the token's or the owner's, not a limit of a verified writer.
    const fn is_auth(self) -> bool {
        matches!(self, Self::BadToken | Self::FlagOff | Self::Epoch)
    }
}

fn event(kind: EventKind, token: Option<&TurboToken>, hash: Option<&str>) -> NewEvent {
    let mut event = NewEvent::new(kind);
    event.key = hash.map(str::to_owned);
    if let Some(token) = token {
        event.owner_id = Some(token.owner_id.clone());
        event.repo_id.clone_from(&token.repo_id);
        event.run_id.clone_from(&token.run_id);
        event.job_id.clone_from(&token.lease);
    }
    event
}

/// Logs and counts a refusal. Refusals of tokens and owners are throttled per job and minute;
/// they are the ones an unauthenticated caller can repeat without limit.
fn refuse(state: &AppState, why: Refusal, token: Option<&TurboToken>, hash: Option<&str>) {
    state.metrics.record_turbo("rejected");
    let mut rejected = event(EventKind::TurboRejected, token, hash);
    rejected.scope = Some(why.as_str().to_owned());
    if why.is_auth() {
        state.metrics.record_turbo_auth_failure();
        state.w3.rejections.record(&state.w3.events, rejected);
    } else {
        state.w3.events.record(rejected);
    }
}

/// A valid token of an owner that has turbo on, at an epoch not revoked.
fn authorize(state: &AppState, headers: &HeaderMap) -> Result<TurboToken, Box<Response>> {
    let token = bearer(headers)
        .and_then(|token| state.w3.turbo.verifier.verify(token))
        .map_err(|reason: TokenError| {
            refuse(state, Refusal::BadToken, None, None);
            Box::new(error(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                reason.reason(),
            ))
        })?;
    match state.w3.owners.turbo_epoch(&token.owner_id) {
        Some(epoch) if token.epoch >= epoch => Ok(token),
        Some(_) => {
            refuse(state, Refusal::Epoch, Some(&token), None);
            Err(Box::new(disabled()))
        }
        None => {
            refuse(state, Refusal::FlagOff, Some(&token), None);
            Err(Box::new(disabled()))
        }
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

fn hit(state: &AppState, token: &TurboToken, hash: &str, row: &table::Model) {
    state.metrics.record_turbo("hit");
    let mut served = event(EventKind::TurboHit, Some(token), Some(hash));
    served.bytes = Some(row.size_bytes);
    served.duration_ms = Some(row.duration_ms);
    state.w3.events.record(served);
}

fn miss(state: &AppState, token: &TurboToken, hash: &str) {
    state.metrics.record_turbo("miss");
    state
        .w3
        .events
        .record(event(EventKind::TurboMiss, Some(token), Some(hash)));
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
        Ok(None) => {
            miss(&state, &token, &hash);
            return error(StatusCode::NOT_FOUND, "not_found", "artifact not found");
        }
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
            miss(&state, &token, &hash);
            return error(StatusCode::NOT_FOUND, "not_found", "artifact not found");
        }
        Err(error) => return internal(error),
    };
    hit(&state, &token, &hash, &row);
    touch(&state, &row).await;
    let mut response = Response::new(Body::from_stream(download.stream));
    artifact_headers(&mut response, &row);
    // The length of the bytes being sent, not the row's: the two agree unless a write was cut
    // short, and a wrong Content-Length hangs or truncates turbo's download.
    if let Extent::Whole { size } = download.extent {
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(size));
    }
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

/// Streams a request body into storage, hashing it; returns the digest state and the byte count,
/// or `None` when the body is longer than `max` (and nothing is stored).
async fn receive(
    state: &AppState,
    token: &TurboToken,
    hash: &str,
    body: Body,
    announced: Option<u64>,
    max: u64,
) -> Result<Option<(Sha256, u64)>, Box<Response>> {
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
        return Ok(None);
    }
    if let Err(failure) = uploaded {
        return Err(Box::new(internal(failure)));
    }
    let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(Some((std::mem::take(&mut progress.0), progress.1)))
}

/// The row of an artifact just stored, from the request's headers.
fn new_row(
    token: &TurboToken,
    hash: &str,
    headers: &HeaderMap,
    size: u64,
    hasher: Sha256,
) -> table::Model {
    let now = now_ms();
    table::Model {
        owner_id: token.owner_id.clone(),
        hash: hash.to_owned(),
        size_bytes: i64::try_from(size).unwrap_or(i64::MAX),
        duration_ms: header_text(headers, "x-artifact-duration")
            .and_then(|value| value.parse::<i64>().ok())
            .map_or(0, |value| value.max(0)),
        tag: header_text(headers, "x-artifact-tag"),
        sha: header_text(headers, "x-artifact-sha"),
        dirty_hash: header_text(headers, "x-artifact-dirty-hash"),
        content_sha256: format!("{:x}", hasher.finalize()),
        repo_id: token.repo_id.clone(),
        // A read-only token never gets here; whether the writer is trusted is the token's claim.
        trusted: token.trusted,
        created_at: now,
        last_accessed_at: now,
    }
}

/// 403 that makes turbo stop uploading for the rest of its run.
fn over_limit() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "remote_caching_over_limit",
        "Remote caching is over its storage limit",
    )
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
        refuse(&state, Refusal::ReadOnly, Some(&token), Some(&hash));
        return read_only();
    }
    if !valid_hash(&hash) {
        return error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "invalid artifact hash",
        );
    }
    let limits = match state
        .w3
        .policies
        .turbo_limits(&state.storage.db, &token.owner_id)
        .await
    {
        Ok(limits) => limits,
        Err(failure) => return internal(failure),
    };
    // What one artifact may be: the per-artifact ceiling answers 413, the owner's cap and the
    // global budget answer 403 `remote_caching_over_limit`.
    let ceiling = state.w3.turbo.max_artifact_bytes;
    let room = limits.max_bytes.min(state.w3.turbo.max_bytes);
    let announced = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if announced.is_some_and(|length| length > ceiling) {
        refuse(&state, Refusal::TooLarge, Some(&token), Some(&hash));
        return too_large();
    }
    if announced.is_some_and(|length| length > room) {
        refuse(&state, Refusal::OverLimit, Some(&token), Some(&hash));
        return over_limit();
    }

    let _upload = state.w3.turbo.lock_upload(&token.owner_id, &hash).await;
    let Some((hasher, size)) =
        (match receive(&state, &token, &hash, body, announced, ceiling.min(room)).await {
            Ok(received) => received,
            Err(response) => return *response,
        })
    else {
        return if room < ceiling {
            refuse(&state, Refusal::OverLimit, Some(&token), Some(&hash));
            over_limit()
        } else {
            refuse(&state, Refusal::TooLarge, Some(&token), Some(&hash));
            too_large()
        };
    };
    let row = new_row(&token, &hash, &headers, size, hasher);
    let duration_ms = row.duration_ms;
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
    if let Err(failure) = stored {
        // The blob is already in place; a row left from an earlier upload would describe other
        // bytes. A miss is the honest answer until the next upload.
        drop(
            table::Entity::delete_by_id((token.owner_id.clone(), hash.clone()))
                .exec(&state.storage.db.pool)
                .await,
        );
        return internal(failure);
    }
    state.metrics.record_turbo("put");
    state.metrics.record_turbo_put_bytes(size);
    let mut put = event(EventKind::TurboPut, Some(&token), Some(&hash));
    put.bytes = i64::try_from(size).ok();
    put.duration_ms = Some(duration_ms);
    state.w3.events.record(put);
    make_room(&state, &token.owner_id, &hash, &limits).await;
    Json(json!({ "urls": [format!("/v8/artifacts/{hash}")] })).into_response()
}

/// Evicts least recently read artifacts, never the one just stored, until the owner is within
/// its cap and the store within the global budget. A failure is logged: the upload has
/// succeeded, and the scheduled sweep tries again.
async fn make_room(state: &AppState, owner: &str, hash: &str, limits: &Limits) {
    let _guard = state.w3.turbo.evicting.lock().await;
    let evicted = turbo_store::enforce(
        &state.storage,
        owner,
        limits,
        state.w3.turbo.max_bytes,
        Some((owner, hash)),
    )
    .await;
    match evicted {
        Ok(removed) if removed.artifacts > 0 => tracing::info!(
            owner,
            artifacts = removed.artifacts,
            bytes = removed.bytes,
            "turbo eviction made room for an upload"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "turbo eviction failed"),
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
        hit(&state, &token, &row.hash, &row);
        answer.insert(
            row.hash,
            Some(QueryHit {
                task_duration_ms: row.duration_ms,
                sha: row.sha,
                dirty_hash: row.dirty_hash,
            }),
        );
    }
    for (hash, found) in &answer {
        if found.is_none() && valid_hash(hash) {
            miss(&state, &token, hash);
        }
    }
    Json(answer).into_response()
}

/// `POST /v8/artifacts/events`: analytics are accepted and discarded.
async fn events(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(response) = authorize(&state, &parts.headers) {
        return *response;
    }
    // Read a bounded amount, count the events and discard them.
    if let Ok(bytes) = axum::body::to_bytes(body, JSON_BODY_LIMIT).await
        && let Ok(serde_json::Value::Array(sent)) = serde_json::from_slice(&bytes)
    {
        state
            .metrics
            .record_turbo_analytics(u64::try_from(sent.len()).unwrap_or(u64::MAX));
    }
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
