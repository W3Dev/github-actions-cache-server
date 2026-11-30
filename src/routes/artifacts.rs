//! Twirp `ArtifactService` (artifacts v4) for the owners that have it, and the artifact download.
//!
//! The service is handled by hand rather than by twirp-rs, for two reasons: a request of an owner
//! without artifacts is forwarded to GitHub whole, so the decision is made per request before
//! anything is parsed, and the messages are JSON only (that is what `@actions/artifact` speaks).
//! Field names follow `actions/toolkit`'s `artifact.proto`: snake case on the wire, int64 as
//! strings, timestamps as RFC 3339.

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use sea_orm::ActiveValue::Set;
use sea_orm::{EntityTrait as _, QueryFilter as _};
use serde::{Deserialize, Deserializer};
use serde_json::json;

use super::AppState;
use crate::db::{now_ms, uploads};
use crate::error::Failure;
use crate::http::HttpError;
use crate::scope::ResultsAccess;
use crate::storage::{
    CreatedUpload, FinishedUpload, artifact_stream, discard_upload, finish_upload,
};
use crate::w3::artifacts::{
    self, Artifact, Committed, MAX_ID_CHARS, MAX_NAME_CHARS, NewArtifact,
    SUPPORTED_REQUEST_VERSIONS,
};
use crate::w3::usage::{self, GroupBy};
use crate::w3::{EventKind, NewEvent};

/// Messages are a few hundred bytes; this only bounds what a client may make us buffer.
const BODY_LIMIT: usize = 1024 * 1024;

/// A Twirp error: the HTTP status, the Twirp code and a message for the client.
#[derive(Debug)]
struct TwirpError {
    status: StatusCode,
    code: &'static str,
    msg: String,
}

impl TwirpError {
    fn new(status: StatusCode, code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status,
            code,
            msg: msg.into(),
        }
    }

    fn invalid(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_argument", msg)
    }

    fn denied(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "permission_denied", msg)
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", msg)
    }

    fn exhausted(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "resource_exhausted", msg)
    }

    fn conflict(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "already_exists", msg)
    }
}

impl From<Failure> for TwirpError {
    fn from(failure: Failure) -> Self {
        tracing::error!(error = %failure, "artifact request failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Internal Server Error",
        )
    }
}

impl From<sea_orm::DbErr> for TwirpError {
    fn from(error: sea_orm::DbErr) -> Self {
        Failure::from(error).into()
    }
}

impl axum::response::IntoResponse for TwirpError {
    fn into_response(self) -> Response {
        (
            self.status,
            axum::Json(json!({ "code": self.code, "msg": self.msg })),
        )
            .into_response()
    }
}

/// An int64 as the string protobuf JSON writes, or a number.
fn loose_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Number(i64),
    }
    Option::<Raw>::deserialize(deserializer)?
        .map(|raw| match raw {
            Raw::Number(number) => Ok(number),
            Raw::Text(text) => text
                .trim()
                .parse()
                .map_err(|_error| serde::de::Error::custom(format!("{text:?} is not an integer"))),
        })
        .transpose()
}

/// The ids every request carries.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Ids {
    #[serde(alias = "workflowRunBackendId")]
    workflow_run_backend_id: String,
    #[serde(alias = "workflowJobRunBackendId")]
    workflow_job_run_backend_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreateRequest {
    #[serde(flatten)]
    ids: Ids,
    name: String,
    #[serde(alias = "expiresAt")]
    expires_at: Option<String>,
    version: i32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FinalizeRequest {
    #[serde(flatten)]
    ids: Ids,
    name: String,
    #[serde(deserialize_with = "loose_int")]
    size: Option<i64>,
    hash: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListRequest {
    #[serde(flatten)]
    ids: Ids,
    #[serde(alias = "nameFilter")]
    name_filter: Option<String>,
    #[serde(alias = "idFilter", deserialize_with = "loose_int")]
    id_filter: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NamedRequest {
    #[serde(flatten)]
    ids: Ids,
    name: String,
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, TwirpError> {
    // An empty body is every field absent.
    let body = if body.is_empty() { b"{}" } else { body };
    serde_json::from_slice(body).map_err(|error| {
        TwirpError::new(
            StatusCode::BAD_REQUEST,
            "malformed",
            format!("the request is not valid JSON: {error}"),
        )
    })
}

/// The repository of a request, once its run and job are known to be the token's.
struct Scoped<'a> {
    access: &'a ResultsAccess,
    owner_id: &'a str,
    repo_id: &'a str,
    run: &'a str,
    job: &'a str,
}

/// Checks the ids of a request against the token's `Actions.Results` scopes. A mismatch is
/// refused and logged: the token is verified, so the event is evidence.
///
/// `Match::Job` (create, finalize) needs the run and the job to be the token's. `Match::Run` (list,
/// signed URL, delete) needs the run only: the real client addresses an existing artifact with the
/// job that uploaded it, which is not the downloading job's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    Job,
    Run,
}

fn scoped<'a>(
    state: &AppState,
    access: &'a ResultsAccess,
    ids: &'a Ids,
    matching: Match,
) -> Result<Scoped<'a>, TwirpError> {
    let (run, job) = (
        ids.workflow_run_backend_id.as_str(),
        ids.workflow_job_run_backend_id.as_str(),
    );
    if run.is_empty() || job.is_empty() || run.len() > MAX_ID_CHARS || job.len() > MAX_ID_CHARS {
        return Err(TwirpError::invalid(
            "workflow_run_backend_id and workflow_job_run_backend_id are required",
        ));
    }
    let (Some(owner_id), Some(repo_id)) = (
        access.context.owner_id.as_deref(),
        access.context.repo_id.as_deref(),
    ) else {
        return Err(TwirpError::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Token does not contain owner and repository ids",
        ));
    };
    let covered = match matching {
        Match::Job => access.covers(run, job),
        Match::Run => access.covers_run(run),
    };
    if !covered {
        state.w3.rejections.record(
            &state.w3.events,
            access.context.event(EventKind::AuthRejected),
        );
        return Err(TwirpError::denied(
            "The workflow run or job does not match the token",
        ));
    }
    Ok(Scoped {
        access,
        owner_id,
        repo_id,
        run,
        job,
    })
}

fn artifact_name(name: &str) -> Result<&str, TwirpError> {
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(TwirpError::invalid(format!(
            "name must be 1 to {MAX_NAME_CHARS} characters without control characters"
        )));
    }
    Ok(name)
}

/// `/twirp/github.actions.results.api.v1.ArtifactService/{method}`.
pub(super) async fn twirp(
    State(state): State<AppState>,
    Path(method): Path<String>,
    request: Request,
) -> Result<Response, HttpError> {
    let (parts, body) = request.into_parts();
    let access = state.verifier.results_access(&parts.headers).await;
    // Everything that is not provably an owner with artifacts is GitHub's: another owner, a token
    // that does not verify (GitHub refuses it), no token.
    let Some(access) = access.filter(|access| {
        state
            .w3
            .owners
            .serves_artifacts(access.context.owner_id.as_deref())
    }) else {
        return super::passthrough::forward(State(state), Request::from_parts(parts, body)).await;
    };
    let bytes = axum::body::to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|error| HttpError::new(StatusCode::PAYLOAD_TOO_LARGE, error.to_string()))?;
    let json = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| value.to_ascii_lowercase().starts_with("application/json"));
    if !json {
        return Ok(TwirpError::new(
            StatusCode::BAD_REQUEST,
            "malformed",
            "only application/json is supported",
        )
        .into_response());
    }
    let outcome = match method.as_str() {
        "CreateArtifact" => create(&state, &access, &bytes).await,
        "FinalizeArtifact" => finalize(&state, &access, &bytes).await,
        "ListArtifacts" => list(&state, &access, &bytes).await,
        "GetSignedArtifactURL" => signed_url(&state, &access, &bytes).await,
        "DeleteArtifact" => delete(&state, &access, &bytes).await,
        other => Err(TwirpError::new(
            StatusCode::NOT_FOUND,
            "bad_route",
            format!("no such method: {other}"),
        )),
    };
    Ok(match outcome {
        Ok(answer) => axum::Json(answer).into_response(),
        Err(error) => error.into_response(),
    })
}

async fn create(
    state: &AppState,
    access: &ResultsAccess,
    body: &[u8],
) -> Result<serde_json::Value, TwirpError> {
    let request: CreateRequest = parse(body)?;
    let scoped = scoped(state, access, &request.ids, Match::Job)?;
    let name = artifact_name(&request.name)?;
    // `@actions/artifact` >= 6 announces version 7 (the revision that added `skipArchive`) for
    // every upload; the bytes are still a zip unless the caller skipped the archive. Both are
    // stored as v4 and served back unchanged.
    if !SUPPORTED_REQUEST_VERSIONS.contains(&request.version) {
        return Err(TwirpError::invalid(format!(
            "only artifact versions {SUPPORTED_REQUEST_VERSIONS:?} are supported"
        )));
    }
    if let Some(existing) = artifacts::find(
        &state.storage.db,
        scoped.owner_id,
        scoped.repo_id,
        scoped.run,
        name,
    )
    .await?
    {
        if existing.expires_at > now_ms() {
            return Err(TwirpError::conflict(
                "an artifact with this name already exists on the workflow run",
            ));
        }
        // Expired but not yet cleaned up: it would hold the name for up to ten minutes.
        artifacts::remove(&state.storage, &existing).await?;
    }
    // Artifacts are not evicted like cache entries, so their total is bounded by the storage
    // budget: past it, new ones are refused until expiry or deletion frees room.
    if let Some(budget) = state.config.cache_max_size_bytes {
        let stored = usage::artifact_usage(&state.storage.db.pool, GroupBy::Owner, None, None)
            .await?
            .iter()
            .fold(0_u64, |sum, group| sum.saturating_add(group.bytes));
        if stored >= budget.get() {
            return Err(TwirpError::exhausted(
                "the artifact storage is full; delete artifacts or wait for them to expire",
            ));
        }
    }
    let retention = state
        .w3
        .policies
        .artifact_retention_days(
            &state.storage.db,
            access.context.owner_id.as_deref(),
            scoped.repo_id,
        )
        .await?;
    let expires_at = artifacts::expires_at(
        request
            .expires_at
            .as_deref()
            .and_then(artifacts::parse_timestamp),
        now_ms(),
        retention,
    );
    let identity = artifacts::upload_identity(
        access.context.owner_id.as_deref(),
        scoped.repo_id,
        scoped.run,
        name,
    );
    match state.storage.create_upload(&identity).await? {
        CreatedUpload::AlreadyExists => Err(TwirpError::conflict(
            "an artifact with this name is already being uploaded to the workflow run",
        )),
        CreatedUpload::Created { upload, capability } => {
            uploads::Entity::update_many()
                .set(uploads::ActiveModel {
                    artifact_expires_at: Set(Some(expires_at)),
                    ..Default::default()
                })
                .filter(uploads::COLUMN.id.eq(upload.id))
                .exec(&state.storage.db.pool)
                .await?;
            Ok(json!({
                "ok": true,
                // The capability is base64url, so it needs no escaping.
                "signed_upload_url": format!(
                    "{}/devstoreaccount1/upload/{}?sig={capability}",
                    state.config.api_base_url, upload.id
                ),
            }))
        }
    }
}

async fn finalize(
    state: &AppState,
    access: &ResultsAccess,
    body: &[u8],
) -> Result<serde_json::Value, TwirpError> {
    let request: FinalizeRequest = parse(body)?;
    let scoped = scoped(state, access, &request.ids, Match::Job)?;
    let name = artifact_name(&request.name)?;
    let identity = artifacts::upload_identity(
        access.context.owner_id.as_deref(),
        scoped.repo_id,
        scoped.run,
        name,
    );
    let Some(finished) = finish_upload(&state.storage, &identity).await? else {
        // A retry of a finalization that went through is answered as the first was.
        let done = artifacts::find(
            &state.storage.db,
            scoped.owner_id,
            scoped.repo_id,
            scoped.run,
            name,
        )
        .await?
        .filter(|artifact| artifact.job_backend_id == scoped.job);
        return done.map_or_else(
            || {
                Err(TwirpError::not_found(
                    "no upload of this artifact is in progress",
                ))
            },
            |artifact| Ok(json!({ "ok": true, "artifact_id": artifact.id.to_string() })),
        );
    };
    if request
        .size
        .is_some_and(|size| size > 0 && size != finished.size_bytes)
    {
        tracing::warn!(
            announced = request.size,
            stored = finished.size_bytes,
            "an artifact's size differs from the one announced; keeping the stored one"
        );
    }
    let created_ms = finished.upload.created_at;
    // The expiry normally comes from the reservation; without it, the policy decides again.
    let expires_at = if let Some(expires_at) = finished.upload.artifact_expires_at {
        expires_at
    } else {
        let retention = state
            .w3
            .policies
            .artifact_retention_days(
                &state.storage.db,
                access.context.owner_id.as_deref(),
                scoped.repo_id,
            )
            .await?;
        artifacts::expires_at(None, now_ms(), retention)
    };
    let new = NewArtifact {
        owner_id: access.context.owner_id.clone(),
        repo_id: scoped.repo_id.to_owned(),
        run_backend_id: scoped.run.to_owned(),
        job_backend_id: scoped.job.to_owned(),
        run_id: scoped.access.context.run_id.clone(),
        job_id: scoped.access.context.job_id.clone(),
        name: name.to_owned(),
        digest: request
            .hash
            .filter(|hash| !hash.is_empty() && hash.len() <= 128),
        expires_at,
    };
    match artifacts::commit(&state.storage.db, &finished, new).await? {
        Committed::Created(artifact) => {
            record(
                state,
                access,
                EventKind::ArtifactUpload,
                &artifact,
                Some(created_ms),
            );
            Ok(json!({ "ok": true, "artifact_id": artifact.id.to_string() }))
        }
        Committed::Duplicate => {
            discard(state, &finished).await;
            Err(TwirpError::conflict(
                "an artifact with this name already exists on the workflow run",
            ))
        }
    }
}

async fn discard(state: &AppState, finished: &FinishedUpload) {
    discard_upload(
        &state.storage,
        &finished.upload,
        "the artifact already exists",
    )
    .await;
}

fn record(
    state: &AppState,
    access: &ResultsAccess,
    kind: EventKind,
    artifact: &Artifact,
    started_at: Option<i64>,
) {
    state.w3.events.record(NewEvent {
        key: Some(artifact.name.clone()),
        version: Some(format!("v{}", artifact.version)),
        bytes: Some(artifact.size_bytes),
        duration_ms: started_at.map(|started| now_ms().saturating_sub(started)),
        ..access.context.event(kind)
    });
}

async fn list(
    state: &AppState,
    access: &ResultsAccess,
    body: &[u8],
) -> Result<serde_json::Value, TwirpError> {
    let request: ListRequest = parse(body)?;
    let scoped = scoped(state, access, &request.ids, Match::Run)?;
    let found = artifacts::of_run(
        &state.storage.db,
        scoped.owner_id,
        scoped.repo_id,
        scoped.run,
        request
            .name_filter
            .as_deref()
            .filter(|name| !name.is_empty()),
        request.id_filter,
    )
    .await?;
    let items: Vec<_> = found
        .iter()
        .map(|artifact| {
            let mut item = json!({
                "workflow_run_backend_id": artifact.run_backend_id,
                "workflow_job_run_backend_id": artifact.job_backend_id,
                "database_id": artifact.id.to_string(),
                "name": artifact.name,
                "size": artifact.size_bytes.to_string(),
                "created_at": artifacts::format_timestamp(artifact.created_at),
            });
            if let (Some(digest), Some(map)) = (&artifact.digest, item.as_object_mut()) {
                map.insert("digest".to_owned(), digest.clone().into());
            }
            item
        })
        .collect();
    Ok(json!({ "artifacts": items }))
}

async fn signed_url(
    state: &AppState,
    access: &ResultsAccess,
    body: &[u8],
) -> Result<serde_json::Value, TwirpError> {
    let request: NamedRequest = parse(body)?;
    let scoped = scoped(state, access, &request.ids, Match::Run)?;
    let name = artifact_name(&request.name)?;
    let artifact = artifacts::find(
        &state.storage.db,
        scoped.owner_id,
        scoped.repo_id,
        scoped.run,
        name,
    )
    .await?
    .filter(|artifact| artifact.expires_at > now_ms())
    .ok_or_else(|| TwirpError::not_found("Artifact not found"))?;
    record(state, access, EventKind::ArtifactDownload, &artifact, None);
    Ok(json!({
        "signed_url": format!(
            "{}/artifact-download/{}",
            state.config.api_base_url, artifact.download_id
        ),
    }))
}

async fn delete(
    state: &AppState,
    access: &ResultsAccess,
    body: &[u8],
) -> Result<serde_json::Value, TwirpError> {
    let request: NamedRequest = parse(body)?;
    let scoped = scoped(state, access, &request.ids, Match::Run)?;
    let name = artifact_name(&request.name)?;
    let artifact = artifacts::find(
        &state.storage.db,
        scoped.owner_id,
        scoped.repo_id,
        scoped.run,
        name,
    )
    .await?
    .ok_or_else(|| TwirpError::not_found("Artifact not found"))?;
    artifacts::remove(&state.storage, &artifact).await?;
    Ok(json!({ "ok": true, "artifact_id": artifact.id.to_string() }))
}

/// A header-safe file name for an artifact's zip.
fn file_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.zip")
}

/// Streams an artifact's zip.
pub(crate) fn download_response(state: &AppState, artifact: &Artifact) -> Response {
    let stream = artifact_stream(&state.storage, &artifact.folder_name, artifact.part_count);
    let mut response = Response::new(Body::from_stream(stream));
    let headers: &mut HeaderMap = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    headers.insert(
        CONTENT_LENGTH,
        HeaderValue::from(artifact.size_bytes.max(0).unsigned_abs()),
    );
    if let Ok(disposition) = HeaderValue::from_str(&format!(
        "attachment; filename=\"{}\"",
        file_name(&artifact.name)
    )) {
        headers.insert(CONTENT_DISPOSITION, disposition);
    }
    response
}

/// `GET /artifact-download/{download_id}`: the URL `GetSignedArtifactURL` hands out. The id is an
/// unguessable secret, like the id in a cache download URL.
pub(super) async fn download(
    State(state): State<AppState>,
    Path(download_id): Path<String>,
) -> Result<Response, HttpError> {
    let artifact = artifacts::find_by_download_id(&state.storage.db, &download_id)
        .await?
        .ok_or_else(|| HttpError::new(StatusCode::NOT_FOUND, "Artifact not found"))?;
    Ok(download_response(&state, &artifact))
}
