//! Management API endpoints for self-hosted artifacts.
#![expect(
    unused_qualifications,
    reason = "utoipa's path macro qualifies `params(...)` types"
)]

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use sea_orm::{
    ColumnTrait as _, EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::artifacts::{self, Artifact};
use super::audit;
use super::entities::artifacts as table;
use crate::db::now_ms;
use crate::routes::AppState;
use crate::routes::management::{ApiError, Query, actor_header};

const DEFAULT_LIMIT: u64 = 100;
const MAX_LIMIT: u64 = 500;

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub(crate) struct ArtifactFilter {
    /// Only artifacts of this organization
    owner_id: Option<String>,
    /// Only artifacts of this repository
    repo_id: Option<String>,
    /// Only artifacts of this workflow run, by the numeric run id of the runtime token (the one
    /// in GitHub's run URL)
    run_id: Option<String>,
    /// Only artifacts of this workflow run, by its backend id
    run_backend_id: Option<String>,
    /// Only the artifact of this exact name
    name: Option<String>,
    /// Page size, 1 to 500 (default 100); larger values are capped
    limit: Option<u64>,
    /// `nextCursor` of the previous page
    cursor: Option<String>,
}

/// One stored artifact; fields that do not apply are `null`.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArtifactView {
    id: i64,
    owner_id: Option<String>,
    repo_id: String,
    /// The numeric run id of the uploading job's token
    run_id: Option<String>,
    /// The numeric job id of the uploading job's token
    job_id: Option<String>,
    /// `workflow_run_backend_id`
    run_backend_id: String,
    /// `workflow_job_run_backend_id` of the uploading job
    job_backend_id: String,
    name: String,
    version: i32,
    size_bytes: i64,
    /// `sha256:<hex>` of the zip, as `upload-artifact` computed it
    digest: Option<String>,
    /// Milliseconds since the Unix epoch
    created_at: i64,
    /// Milliseconds since the Unix epoch; the artifact is deleted shortly after
    expires_at: i64,
}

impl From<Artifact> for ArtifactView {
    fn from(row: Artifact) -> Self {
        Self {
            id: row.id,
            owner_id: row.owner_id,
            repo_id: row.repo_id,
            run_id: row.run_id,
            job_id: row.job_id,
            run_backend_id: row.run_backend_id,
            job_backend_id: row.job_backend_id,
            name: row.name,
            version: row.version,
            size_bytes: row.size_bytes,
            digest: row.digest,
            created_at: row.created_at,
            expires_at: row.expires_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArtifactPage {
    /// Newest first; artifacts past their expiry are not listed
    items: Vec<ArtifactView>,
    /// Pass as `cursor` for the next page; `null` after the last
    next_cursor: Option<String>,
}

/// List artifacts
///
/// The self-hosted artifacts (`upload-artifact` v4), newest first, optionally of one
/// organization, repository or workflow run. They are not visible on GitHub.
#[utoipa::path(
    get,
    path = "/artifacts",
    tag = "Artifacts",
    params(ArtifactFilter),
    responses((status = 200, body = ArtifactPage)),
)]
pub(crate) async fn list_artifacts(
    State(state): State<AppState>,
    Query(filter): Query<ArtifactFilter>,
) -> Result<Json<ArtifactPage>, ApiError> {
    let cursor = match filter.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_error| ApiError::bad_request("Invalid cursor"))?,
        ),
        None => None,
    };
    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let mut query = table::Entity::find().filter(table::COLUMN.expires_at.gt(now_ms()));
    for (column, value) in [
        (table::Column::OwnerId, &filter.owner_id),
        (table::Column::RepoId, &filter.repo_id),
        (table::Column::RunId, &filter.run_id),
        (table::Column::RunBackendId, &filter.run_backend_id),
        (table::Column::Name, &filter.name),
    ] {
        if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
            query = query.filter(column.eq(value));
        }
    }
    if let Some(cursor) = cursor {
        query = query.filter(table::COLUMN.id.lt(cursor));
    }
    let mut rows = query
        .order_by_desc(table::COLUMN.id)
        .limit(limit.saturating_add(1))
        .all(&state.storage.db.pool)
        .await?;
    let has_more = u64::try_from(rows.len()).is_ok_and(|len| len > limit);
    if has_more {
        rows.pop();
    }
    let next_cursor = has_more
        .then(|| rows.last().map(|row| row.id.to_string()))
        .flatten();
    Ok(Json(ArtifactPage {
        items: rows.into_iter().map(ArtifactView::from).collect(),
        next_cursor,
    }))
}

/// Download artifact
///
/// Streams the artifact's zip, as uploaded. Not audited.
#[utoipa::path(
    get,
    path = "/artifacts/{id}/download",
    tag = "Artifacts",
    responses(
        (status = 200, content_type = "application/zip", description = "The zip bytes"),
        (status = 404, description = "No such artifact, or it has expired"),
    ),
)]
pub(crate) async fn download_artifact(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let artifact = artifacts::find_by_id(&state.storage.db, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Artifact not found"))?;
    Ok(crate::routes::artifacts::download_response(
        &state, &artifact,
    ))
}

/// What a deletion removed.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeletedArtifact {
    id: i64,
    /// Recorded size of the artifact
    deleted_bytes: i64,
}

/// Delete artifact
///
/// Deletes one artifact and its data. Writes an audit row (`delete_artifact`) naming the
/// `x-actor` header, default `api`. A download in progress may be cut short.
#[utoipa::path(
    delete,
    path = "/artifacts/{id}",
    tag = "Artifacts",
    responses(
        (status = 200, body = DeletedArtifact),
        (status = 404, description = "No such artifact; nothing is audited"),
    ),
)]
pub(crate) async fn delete_artifact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<DeletedArtifact>, ApiError> {
    // Also an expired one the cleanup has not reached yet.
    let artifact = table::Entity::find_by_id(id)
        .one(&state.storage.db.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("Artifact not found"))?;
    if !artifacts::remove(&state.storage, &artifact).await? {
        return Err(ApiError::not_found("Artifact not found"));
    }
    audit::record(
        &state.storage.db.pool,
        &audit::actor(actor_header(&headers)),
        "delete_artifact",
        &serde_json::json!({
            "id": artifact.id,
            "name": artifact.name,
            "ownerId": artifact.owner_id,
            "repoId": artifact.repo_id,
            "runId": artifact.run_id,
        }),
        audit::Deleted {
            entries: 1,
            bytes: u64::try_from(artifact.size_bytes).unwrap_or(0),
        },
    )
    .await?;
    Ok(Json(DeletedArtifact {
        id: artifact.id,
        deleted_bytes: artifact.size_bytes,
    }))
}
