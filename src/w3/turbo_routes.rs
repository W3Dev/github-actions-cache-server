//! Management API endpoints for turbo: what each owner stores and how it is used, and purges.
#![expect(
    unused_qualifications,
    reason = "utoipa's path macro qualifies `params(...)` types"
)]

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use sea_orm::sea_query::ExprTrait as _;
use sea_orm::{
    ColumnTrait as _, EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::audit;
use super::config::is_owner_id;
use super::entities::{events, turbo_artifacts as table};
use super::events::EventKind;
use super::policies::{self, Policy};
use super::turbo_store;
use crate::db::now_ms;
use crate::routes::AppState;
use crate::routes::management::{ApiError, Query, actor_header};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_TOP: u64 = 100;

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub(crate) struct TurboUsageQuery {
    /// Only this organization
    owner_id: Option<String>,
    /// Also list this many of the largest artifacts of each organization, 0 to 100 (default 0)
    top: Option<u64>,
}

/// What the owner's requests did in the last 24 hours.
#[derive(Debug, Default, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboLastDay {
    hits: u64,
    misses: u64,
    puts: u64,
    rejected: u64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboTopArtifact {
    hash: String,
    bytes: u64,
    duration_ms: i64,
    trusted: bool,
    last_accessed_at: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboUsageItem {
    owner_id: String,
    artifacts: u64,
    /// Bytes recorded at upload
    bytes: u64,
    /// Artifacts and bytes written by untrusted tokens, included in the totals above
    untrusted_artifacts: u64,
    untrusted_bytes: u64,
    /// The owner's byte cap: its policy, else the global policy, else 30 GiB
    max_bytes: u64,
    /// Milliseconds since the Unix epoch of the latest read or write
    last_accessed_at: Option<i64>,
    last24h: TurboLastDay,
    /// The largest artifacts, when `top` is given
    #[serde(skip_serializing_if = "Vec::is_empty")]
    top: Vec<TurboTopArtifact>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboUsage {
    /// Largest first
    items: Vec<TurboUsageItem>,
    /// Bytes of every owner's artifacts together
    total_bytes: u64,
    /// `TURBO_MAX_BYTES`: what all artifacts together may occupy
    budget_bytes: u64,
}

fn clamp(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Get turbo usage
///
/// Artifacts and bytes per organization with their cap, and the hits, misses, uploads and
/// refusals of the last 24 hours (from the event log, so only as complete as it is).
#[utoipa::path(
    get,
    path = "/turbo/usage",
    tag = "Turbo",
    params(TurboUsageQuery),
    responses((status = 200, body = TurboUsage)),
)]
pub(crate) async fn get_turbo_usage(
    State(state): State<AppState>,
    Query(query): Query<TurboUsageQuery>,
) -> Result<Json<TurboUsage>, ApiError> {
    let db = &state.storage.db;
    let owner = query.owner_id.as_deref().filter(|id| !id.is_empty());
    if let Some(id) = owner
        && !is_owner_id(id)
    {
        return Err(ApiError::bad_request("ownerId is not a numeric owner id"));
    }
    let top = std::cmp::Ord::min(query.top.unwrap_or(0), MAX_TOP);
    let rules = policies::load(db).await?;

    let grouped = |untrusted_only: bool| {
        let mut select = table::Entity::find()
            .select_only()
            .column(table::Column::OwnerId)
            .column_as(table::Column::Hash.into_expr().count(), "artifacts")
            .column_as(db.dialect.sum_bigint(table::Column::SizeBytes), "bytes")
            .column_as(table::Column::LastAccessedAt.into_expr().max(), "last")
            .group_by(table::Column::OwnerId);
        if let Some(owner) = owner {
            select = select.filter(table::Column::OwnerId.eq(owner));
        }
        if untrusted_only {
            select = select.filter(table::Column::Trusted.eq(false));
        }
        select
            .into_tuple::<(String, i64, i64, Option<i64>)>()
            .all(&db.pool)
    };
    let mut items: BTreeMap<String, TurboUsageItem> = BTreeMap::new();
    for (owner_id, artifacts, bytes, last) in grouped(false).await? {
        let item = items
            .entry(owner_id.clone())
            .or_insert_with(|| blank(&rules, &owner_id));
        item.artifacts = clamp(artifacts);
        item.bytes = clamp(bytes);
        item.last_accessed_at = last;
    }
    for (owner_id, artifacts, bytes, _) in grouped(true).await? {
        if let Some(item) = items.get_mut(&owner_id) {
            item.untrusted_artifacts = clamp(artifacts);
            item.untrusted_bytes = clamp(bytes);
        }
    }

    add_last_day(&state, owner, &mut items, &rules).await?;
    if top > 0 {
        add_top(&state, &mut items, top).await?;
    }

    let mut items: Vec<TurboUsageItem> = items.into_values().collect();
    items.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.owner_id.cmp(&b.owner_id))
    });
    Ok(Json(TurboUsage {
        items,
        total_bytes: turbo_store::stored_bytes(db, None).await?,
        budget_bytes: state.w3.turbo.max_bytes,
    }))
}

type Items = BTreeMap<String, TurboUsageItem>;

fn blank(rules: &[Policy], owner_id: &str) -> TurboUsageItem {
    TurboUsageItem {
        owner_id: owner_id.to_owned(),
        artifacts: 0,
        bytes: 0,
        untrusted_artifacts: 0,
        untrusted_bytes: 0,
        max_bytes: turbo_store::limits(rules, owner_id).max_bytes,
        last_accessed_at: None,
        last24h: TurboLastDay::default(),
        top: Vec::new(),
    }
}

/// Adds the last day's hits, misses, uploads and refusals from the event log.
async fn add_last_day(
    state: &AppState,
    owner: Option<&str>,
    items: &mut Items,
    rules: &[Policy],
) -> Result<(), ApiError> {
    let db = &state.storage.db;
    // What was recorded before this request is visible to it.
    state.w3.events.flush().await;
    let kinds = [
        EventKind::TurboHit,
        EventKind::TurboMiss,
        EventKind::TurboPut,
        EventKind::TurboRejected,
    ]
    .map(EventKind::as_str);
    let mut recent = events::Entity::find()
        .select_only()
        .column(events::Column::OwnerId)
        .column(events::Column::Kind)
        .column_as(events::Column::Id.into_expr().count(), "n")
        .filter(events::Column::At.gte(now_ms().saturating_sub(DAY_MS)))
        .filter(events::Column::Kind.is_in(kinds))
        .filter(events::Column::OwnerId.is_not_null())
        .group_by(events::Column::OwnerId)
        .group_by(events::Column::Kind);
    if let Some(owner) = owner {
        recent = recent.filter(events::Column::OwnerId.eq(owner));
    }
    let counts: Vec<(Option<String>, String, i64)> = recent.into_tuple().all(&db.pool).await?;
    for (owner_id, kind, count) in counts {
        let Some(owner_id) = owner_id else { continue };
        let item = items
            .entry(owner_id.clone())
            .or_insert_with(|| blank(rules, &owner_id));
        let count = clamp(count);
        match EventKind::parse(&kind) {
            Some(EventKind::TurboHit) => item.last24h.hits = count,
            Some(EventKind::TurboMiss) => item.last24h.misses = count,
            Some(EventKind::TurboPut) => item.last24h.puts = count,
            Some(EventKind::TurboRejected) => item.last24h.rejected = count,
            _ => {}
        }
    }

    Ok(())
}

/// Adds each owner's largest artifacts.
async fn add_top(state: &AppState, items: &mut Items, top: u64) -> Result<(), ApiError> {
    let db = &state.storage.db;
    for item in items.values_mut() {
        let rows = table::Entity::find()
            .filter(table::Column::OwnerId.eq(item.owner_id.as_str()))
            .order_by_desc(table::Column::SizeBytes)
            .order_by_asc(table::Column::Hash)
            .limit(top)
            .all(&db.pool)
            .await?;
        item.top = rows
            .into_iter()
            .map(|row| TurboTopArtifact {
                hash: row.hash,
                bytes: clamp(row.size_bytes),
                duration_ms: row.duration_ms,
                trusted: row.trusted,
                last_accessed_at: row.last_accessed_at,
            })
            .collect();
    }
    Ok(())
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub(crate) struct TurboPurgeQuery {
    /// The organization whose artifacts are deleted; required
    owner_id: String,
    /// Only artifacts not read for at least this many days
    older_than_days: Option<i64>,
    /// Allow deleting every artifact of the organization when `olderThanDays` is not given
    #[serde(default)]
    all: bool,
    /// Only count what would be deleted; true unless given as false
    dry_run: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboPurged {
    dry_run: bool,
    /// Deleted artifacts, or with `dryRun` those that would be
    artifacts: u64,
    bytes: u64,
}

/// Purge turbo artifacts
///
/// Deletes the artifacts of one organization, those not read for `olderThanDays` days or, with
/// `all=true`, every one. A dry run (the default) only counts. A real purge writes an audit row
/// (`purge_turbo_artifacts`) naming the `x-actor` header.
#[utoipa::path(
    delete,
    path = "/turbo/artifacts",
    tag = "Turbo",
    params(TurboPurgeQuery),
    responses(
        (status = 200, body = TurboPurged),
        (status = 400, description = "No `olderThanDays` and `all` is not true"),
    ),
)]
pub(crate) async fn purge_turbo_artifacts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TurboPurgeQuery>,
) -> Result<Json<TurboPurged>, ApiError> {
    if !is_owner_id(&query.owner_id) {
        return Err(ApiError::bad_request("ownerId is not a numeric owner id"));
    }
    if query.older_than_days.is_some_and(|days| days < 0) {
        return Err(ApiError::bad_request("olderThanDays must not be negative"));
    }
    if query.older_than_days.is_none() && !query.all {
        return Err(ApiError::bad_request(
            "No filter given; pass olderThanDays, or all=true to delete every artifact",
        ));
    }
    let dry_run = query.dry_run.unwrap_or(true);
    let db = &state.storage.db;
    let cutoff = query
        .older_than_days
        .map(|days| now_ms().saturating_sub(days.saturating_mul(DAY_MS)));
    let matching = || {
        let mut select =
            table::Entity::find().filter(table::Column::OwnerId.eq(query.owner_id.as_str()));
        if let Some(cutoff) = cutoff {
            select = select.filter(table::Column::LastAccessedAt.lt(cutoff));
        }
        select
    };

    let mut purged = TurboPurged {
        dry_run,
        artifacts: 0,
        bytes: 0,
    };
    if dry_run {
        let (count, bytes): (i64, i64) = matching()
            .select_only()
            .column_as(table::Column::Hash.into_expr().count(), "n")
            .column_as(db.dialect.sum_bigint(table::Column::SizeBytes), "bytes")
            .into_tuple()
            .one(&db.pool)
            .await?
            .unwrap_or_default();
        purged.artifacts = clamp(count);
        purged.bytes = clamp(bytes);
        return Ok(Json(purged));
    }
    loop {
        let page = matching()
            .order_by_asc(table::Column::LastAccessedAt)
            .limit(200)
            .all(&db.pool)
            .await?;
        if page.is_empty() {
            break;
        }
        let mut progressed = false;
        for row in page {
            if turbo_store::delete(
                &state.storage,
                &row.owner_id,
                &row.hash,
                Some(row.last_accessed_at),
            )
            .await?
            {
                progressed = true;
                purged.artifacts = purged.artifacts.saturating_add(1);
                purged.bytes = purged.bytes.saturating_add(clamp(row.size_bytes));
            }
        }
        if !progressed {
            break;
        }
    }
    audit::record(
        &db.pool,
        &audit::actor(actor_header(&headers)),
        "purge_turbo_artifacts",
        &serde_json::json!({
            "ownerId": query.owner_id,
            "olderThanDays": query.older_than_days,
            "all": query.all,
        }),
        audit::Deleted {
            entries: purged.artifacts,
            bytes: purged.bytes,
        },
    )
    .await?;
    Ok(Json(purged))
}
