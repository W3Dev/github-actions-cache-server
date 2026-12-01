//! Management API endpoints of the fork: the owner allowlist and the event log.
#![expect(
    unused_qualifications,
    reason = "utoipa's path macro qualifies `params(...)` types"
)]

use std::collections::BTreeMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use sea_orm::{EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _};
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::audit;
use super::config::is_owner_id;
use super::entities::events;
use super::events::EventKind;
use super::owners::OwnerFeatures;
use super::policies::{self, Policy, ShareMode};
use super::usage::{self, GroupBy};
use crate::routes::AppState;
use crate::routes::management::{ApiError, Query, actor_header};

/// An organization id, as a string or an integer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct OwnerId(String);

impl<'de> Deserialize<'de> for OwnerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Number(u64),
        }
        let id = match Raw::deserialize(deserializer)? {
            Raw::Text(text) => text.trim().to_owned(),
            Raw::Number(number) => number.to_string(),
        };
        if is_owner_id(&id) {
            Ok(Self(id))
        } else {
            Err(serde::de::Error::custom(format!(
                "{id:?} is not a numeric owner id"
            )))
        }
    }
}

/// An owner and what it may use; a missing flag is off, except `cache`, which is on.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnerInput {
    /// Numeric organization id (`repository_owner_id`)
    #[schema(value_type = String)]
    id: OwnerId,
    /// Serve the owner's cache requests (default `true`)
    #[serde(default = "enabled")]
    cache: bool,
    /// Serve the owner's artifact requests here instead of GitHub (default `false`)
    #[serde(default)]
    artifacts: bool,
    /// Serve the owner's Turborepo remote cache (`/v8`) here (default `false`)
    #[serde(default)]
    turbo: bool,
    /// Lower bound for the owner's token epoch (default `0`). The server keeps the larger of
    /// this and its own, so the epoch only rises; a dashboard that bumps its epoch sends it here.
    #[serde(default)]
    turbo_epoch: i64,
}

const fn enabled() -> bool {
    true
}

/// Either list may be given, or both; `ownerIds` is the original form and means cache only.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AllowedOwnersUpdate {
    /// Numeric organization ids (`repository_owner_id`) that may use the cache and nothing else.
    /// Replaces the stored list together with `owners`; an id in both takes its flags from
    /// `owners`.
    #[schema(value_type = Option<Vec<String>>)]
    owner_ids: Option<Vec<OwnerId>>,
    /// Owners with a flag per feature.
    owners: Option<Vec<OwnerInput>>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnerView {
    id: String,
    cache: bool,
    artifacts: bool,
    turbo: bool,
    /// Turbo tokens minted for an earlier epoch are refused; see `POST /turbo/revoke`
    turbo_epoch: i64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AllowedOwners {
    /// Ids stored in the database through this API, whatever their flags. A client that edits
    /// this list and writes it back through `ownerIds` resets every flag to cache only; use
    /// `owners` to keep them.
    owner_ids: Vec<String>,
    /// The stored owners with their flags.
    owners: Vec<OwnerView>,
    /// Ids from `ALLOWED_OWNER_IDS`, which this API cannot change; they may use the cache.
    env_owner_ids: Vec<String>,
    /// Whether `REQUIRE_OWNER_ALLOWLIST` enforces the union of both lists for the cache.
    enforced: bool,
}

fn allowed_owners(state: &AppState) -> Json<AllowedOwners> {
    let owners = state.w3.owners.stored();
    Json(AllowedOwners {
        owner_ids: owners.iter().map(|(id, _)| id.clone()).collect(),
        owners: owners
            .into_iter()
            .map(|(id, features)| OwnerView {
                id,
                cache: features.cache,
                artifacts: features.artifacts,
                turbo: features.turbo,
                turbo_epoch: features.turbo_epoch,
            })
            .collect(),
        env_owner_ids: state.w3.owners.env_ids(),
        enforced: state.w3.owners.required(),
    })
}

/// Get allowed owners
///
/// The organizations the server knows: the stored ones with their `cache` and `artifacts` flags,
/// and separately the ids from `ALLOWED_OWNER_IDS`. `cache` matters when `REQUIRE_OWNER_ALLOWLIST`
/// is on, and refuses an owner with `false` even when it is off. `artifacts` is opt-in: only an
/// owner listed with `true` has its artifacts stored here; every other owner's artifact requests
/// go to GitHub.
#[utoipa::path(
    get,
    path = "/allowed-owners",
    tag = "Tenancy",
    responses((status = 200, body = AllowedOwners)),
)]
pub(crate) async fn get_allowed_owners(State(state): State<AppState>) -> Json<AllowedOwners> {
    allowed_owners(&state)
}

/// Replace allowed owners
///
/// Replaces the stored owners. Takes effect immediately in this process and survives restarts;
/// ids from `ALLOWED_OWNER_IDS` stay allowed regardless. Give `owners` (with flags), `ownerIds`
/// (cache only), or both, at least one of them.
#[utoipa::path(
    put,
    path = "/allowed-owners",
    tag = "Tenancy",
    request_body = AllowedOwnersUpdate,
    responses((status = 200, body = AllowedOwners)),
)]
pub(crate) async fn put_allowed_owners(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<AllowedOwners>, ApiError> {
    let update: AllowedOwnersUpdate = serde_json::from_slice(&body)
        .map_err(|error| ApiError::bad_request(format!("Input validation failed: {error}")))?;
    if update.owner_ids.is_none() && update.owners.is_none() {
        return Err(ApiError::bad_request(
            "Input validation failed: give `owners` or `ownerIds`",
        ));
    }
    let mut owners: BTreeMap<String, OwnerFeatures> = update
        .owner_ids
        .into_iter()
        .flatten()
        .map(|id| (id.0, OwnerFeatures::CACHE_ONLY))
        .collect();
    for owner in update.owners.into_iter().flatten() {
        owners.insert(
            owner.id.0,
            OwnerFeatures {
                cache: owner.cache,
                artifacts: owner.artifacts,
                turbo: owner.turbo,
                // `Owners::replace` raises it to the stored one if that is larger.
                turbo_epoch: owner.turbo_epoch.max(0),
            },
        );
    }
    let filter = serde_json::json!({
        "ownerIds": owners.keys().collect::<Vec<_>>(),
        "owners": owners
            .iter()
            .map(|(id, features)| serde_json::json!({
                "id": id,
                "cache": features.cache,
                "artifacts": features.artifacts,
                "turbo": features.turbo,
            }))
            .collect::<Vec<_>>(),
    });
    state.w3.owners.replace(&state.storage.db, owners).await?;
    audit::record(
        &state.storage.db.pool,
        &audit::actor(actor_header(&headers)),
        "put_allowed_owners",
        &filter,
        audit::Deleted::default(),
    )
    .await?;
    Ok(allowed_owners(&state))
}

const DEFAULT_EVENT_LIMIT: u64 = 100;
const MAX_EVENT_LIMIT: u64 = 500;

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub(crate) struct EventFilter {
    /// Only events of this organization
    owner_id: Option<String>,
    /// Only events of this repository
    repo_id: Option<String>,
    /// Only events of this workflow run
    run_id: Option<String>,
    /// Only events of this job
    job_id: Option<String>,
    /// Only events of this kind
    #[param(value_type = Option<EventKind>)]
    kind: Option<String>,
    /// Only events at or after this time, in milliseconds since the Unix epoch
    since: Option<i64>,
    /// Page size, 1 to 500 (default 100); larger values are capped
    limit: Option<u64>,
    /// `nextCursor` of the previous page
    cursor: Option<String>,
}

/// One logged event; fields that do not apply are `null`.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Event {
    id: i64,
    /// Milliseconds since the Unix epoch
    at: i64,
    kind: EventKind,
    /// The key restored or saved; for a restore miss, the key asked for
    key: Option<String>,
    version: Option<String>,
    scope: Option<String>,
    owner_id: Option<String>,
    repo_id: Option<String>,
    run_id: Option<String>,
    job_id: Option<String>,
    runner_id: Option<String>,
    bytes: Option<i64>,
    duration_ms: Option<i64>,
    /// For a restore served from another repository of the organization, that repository;
    /// otherwise `null`
    source_repo_id: Option<String>,
    /// Whether the restore was served from another repository of the organization
    org_shared: bool,
}

impl From<events::Model> for Event {
    fn from(row: events::Model) -> Self {
        Self {
            id: row.id,
            at: row.at,
            // A kind this version does not know can only come from a newer one.
            kind: EventKind::parse(&row.kind).unwrap_or(EventKind::AuthRejected),
            key: row.key,
            version: row.version,
            scope: row.scope,
            owner_id: row.owner_id,
            repo_id: row.repo_id,
            run_id: row.run_id,
            job_id: row.job_id,
            runner_id: row.runner_id,
            bytes: row.bytes,
            duration_ms: row.duration_ms,
            source_repo_id: row.source_repo_id,
            org_shared: row.org_shared,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventPage {
    /// Newest first
    items: Vec<Event>,
    /// Pass as `cursor` for the next page; `null` after the last
    next_cursor: Option<String>,
}

/// List events
///
/// The log of cache requests, newest first: restores (hit, partial, miss), saves, refusals.
/// Events older than `EVENTS_RETENTION_DAYS` are pruned.
#[utoipa::path(
    get,
    path = "/events",
    tag = "Tenancy",
    params(EventFilter),
    responses((status = 200, body = EventPage)),
)]
pub(crate) async fn list_events(
    State(state): State<AppState>,
    Query(filter): Query<EventFilter>,
) -> Result<Json<EventPage>, ApiError> {
    let kind = match filter.kind.as_deref().filter(|kind| !kind.is_empty()) {
        Some(raw) => Some(
            EventKind::parse(raw)
                .ok_or_else(|| ApiError::bad_request(format!("Unknown event kind {raw:?}")))?,
        ),
        None => None,
    };
    let cursor = match filter.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_error| ApiError::bad_request("Invalid cursor"))?,
        ),
        None => None,
    };
    let limit = filter
        .limit
        .unwrap_or(DEFAULT_EVENT_LIMIT)
        .clamp(1, MAX_EVENT_LIMIT);

    let mut query = events::Entity::find();
    for (column, value) in [
        (events::COLUMN.owner_id, &filter.owner_id),
        (events::COLUMN.repo_id, &filter.repo_id),
        (events::COLUMN.run_id, &filter.run_id),
        (events::COLUMN.job_id, &filter.job_id),
    ] {
        if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
            query = query.filter(column.eq(value));
        }
    }
    if let Some(kind) = kind {
        query = query.filter(events::COLUMN.kind.eq(kind.as_str()));
    }
    if let Some(since) = filter.since {
        query = query.filter(events::COLUMN.at.gte(since));
    }
    if let Some(cursor) = cursor {
        query = query.filter(events::COLUMN.id.lt(cursor));
    }

    // What was recorded before this request is visible to it.
    state.w3.events.flush().await;
    let mut rows = query
        .order_by_desc(events::COLUMN.id)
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
    Ok(Json(EventPage {
        items: rows.into_iter().map(Event::from).collect(),
        next_cursor,
    }))
}

/// An id that may arrive as a string or an integer, such as a repository id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LooseId(String);

impl<'de> Deserialize<'de> for LooseId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Number(u64),
        }
        let id = match Raw::deserialize(deserializer)? {
            Raw::Text(text) => text.trim().to_owned(),
            Raw::Number(number) => number.to_string(),
        };
        if id.is_empty() {
            Err(serde::de::Error::custom("an id must not be empty"))
        } else {
            Ok(Self(id))
        }
    }
}

/// Retention limits; every limit is optional and `null` defers to a less specific policy.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PolicyInput {
    /// Organization id; `null` for every owner
    #[schema(value_type = Option<String>)]
    owner_id: Option<OwnerId>,
    /// Repository id; `null` for every repository
    #[schema(value_type = Option<String>)]
    repo_id: Option<LooseId>,
    max_bytes: Option<i64>,
    keep_newest_per_version: Option<i64>,
    pr_scope_ttl_hours: Option<i64>,
    idle_ttl_days: Option<i64>,
    /// Whether restores may fall back to other repositories of the organization, see
    /// `PolicyView`
    share_across_repos: Option<ShareMode>,
    /// Days a self-hosted artifact is kept at most, see `PolicyView`
    artifact_retention_days: Option<i64>,
    /// Turbo cap in bytes, see `PolicyView`
    turbo_max_bytes: Option<i64>,
    turbo_idle_ttl_days: Option<i64>,
    turbo_untrusted_ttl_days: Option<i64>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PoliciesUpdate {
    items: Vec<PolicyInput>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PolicyView {
    owner_id: Option<String>,
    repo_id: Option<String>,
    /// Cap in bytes: of the repository when `repoId` is set, of the owner's total when only
    /// `ownerId` is set, of each repository without a cap of its own when neither is
    max_bytes: Option<i64>,
    /// Entries kept per repository, scope and version, newest first
    keep_newest_per_version: Option<i64>,
    /// Hours a pull request scope (`refs/pull/*`) entry may go unused
    pr_scope_ttl_hours: Option<i64>,
    /// Days any entry may go unused
    idle_ttl_days: Option<i64>,
    /// `off`, `default-branch` or `all`: whether a restore that misses in its own repository
    /// may fall back to entries other repositories of the same organization saved (`all`), or
    /// saved from their default branch (`default-branch`). `null` defers to a less specific
    /// policy; without any, `off`. Never crosses organizations.
    share_across_repos: Option<ShareMode>,
    /// Days a self-hosted artifact is kept at most: the expiry its upload asks for is capped at
    /// this long after the upload, and an upload that asks for none gets this long. `null`
    /// defers to a less specific policy; without any, 30. Applies to artifacts uploaded after
    /// the change; the cache's other limits never touch artifacts.
    artifact_retention_days: Option<i64>,
    /// Bytes of turbo artifacts an organization may keep (policies with a repository are
    /// ignored for turbo); least recently used artifacts are evicted past it. `null` defers to
    /// the global policy, then 30 GiB
    turbo_max_bytes: Option<i64>,
    /// Days a turbo artifact may go unread; `null` defers, then 14
    turbo_idle_ttl_days: Option<i64>,
    /// Days an artifact written by an untrusted token may go unread; `null` defers, then 3
    turbo_untrusted_ttl_days: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct PoliciesView {
    items: Vec<PolicyView>,
}

fn policies_view(items: Vec<Policy>) -> Json<PoliciesView> {
    Json(PoliciesView {
        items: items
            .into_iter()
            .map(|policy| PolicyView {
                owner_id: policy.owner_id,
                repo_id: policy.repo_id,
                max_bytes: policy.max_bytes,
                keep_newest_per_version: policy.keep_newest_per_version,
                pr_scope_ttl_hours: policy.pr_scope_ttl_hours,
                idle_ttl_days: policy.idle_ttl_days,
                share_across_repos: policy.share_across_repos,
                artifact_retention_days: policy.artifact_retention_days,
                turbo_max_bytes: policy.turbo_max_bytes,
                turbo_idle_ttl_days: policy.turbo_idle_ttl_days,
                turbo_untrusted_ttl_days: policy.turbo_untrusted_ttl_days,
            })
            .collect(),
    })
}

/// Get policies
///
/// The retention policies, enforced by the scheduled cleanup (every ten minutes) on top of the
/// global size limit. The most specific policy that sets a limit wins: owner and repository,
/// then repository, owner, and the global default (both `null`). `shareAcrossRepos` is not a
/// retention limit but is resolved the same way, at restore time (cached for up to 10 s).
#[utoipa::path(
    get,
    path = "/policies",
    tag = "Tenancy",
    responses((status = 200, body = PoliciesView)),
)]
pub(crate) async fn get_policies(
    State(state): State<AppState>,
) -> Result<Json<PoliciesView>, ApiError> {
    Ok(policies_view(policies::load(&state.storage.db).await?))
}

/// Replace policies
///
/// Replaces the whole list. Limits are at least 1 or `null`; a policy may appear once.
#[utoipa::path(
    put,
    path = "/policies",
    tag = "Tenancy",
    request_body = PoliciesUpdate,
    responses((status = 200, body = PoliciesView)),
)]
pub(crate) async fn put_policies(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<PoliciesView>, ApiError> {
    let update: PoliciesUpdate = serde_json::from_slice(&body)
        .map_err(|error| ApiError::bad_request(format!("Input validation failed: {error}")))?;
    let items: Vec<Policy> = update
        .items
        .into_iter()
        .map(|item| Policy {
            owner_id: item.owner_id.map(|id| id.0),
            repo_id: item.repo_id.map(|id| id.0),
            max_bytes: item.max_bytes,
            keep_newest_per_version: item.keep_newest_per_version,
            pr_scope_ttl_hours: item.pr_scope_ttl_hours,
            idle_ttl_days: item.idle_ttl_days,
            share_across_repos: item.share_across_repos,
            artifact_retention_days: item.artifact_retention_days,
            turbo_max_bytes: item.turbo_max_bytes,
            turbo_idle_ttl_days: item.turbo_idle_ttl_days,
            turbo_untrusted_ttl_days: item.turbo_untrusted_ttl_days,
        })
        .collect();
    policies::validate(&items).map_err(|invalid| ApiError::bad_request(invalid.0))?;
    policies::replace(&state.storage.db, &items).await?;
    state.w3.policies.invalidate();
    audit::record(
        &state.storage.db.pool,
        &audit::actor(actor_header(&headers)),
        "put_policies",
        &serde_json::to_value(policies_view(items.clone()).0).unwrap_or_default(),
        audit::Deleted::default(),
    )
    .await?;
    Ok(policies_view(items))
}

/// How `GET /usage` groups.
#[derive(Debug, Clone, Copy, Default, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UsageGroupBy {
    #[default]
    Owner,
    Repo,
    Scope,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub(crate) struct UsageQuery {
    /// `owner` (default), `repo` (per owner and repository) or `scope` (per owner, repository
    /// and scope)
    #[param(value_type = Option<UsageGroupBy>)]
    #[serde(default)]
    group_by: UsageGroupBy,
    /// Only entries of this organization
    owner_id: Option<String>,
    /// Only entries of this repository
    repo_id: Option<String>,
}

/// One group of the usage report.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageItem {
    /// `null` for entries saved before owners were recorded
    owner_id: Option<String>,
    /// Present when grouping by `repo` or `scope`
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_id: Option<String>,
    /// Present when grouping by `scope`
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    entries: u64,
    /// Recorded payload bytes; entries sharing a storage location each count its size. Never
    /// includes artifacts.
    bytes: u64,
    /// Self-hosted artifacts of the group; present when grouping by `owner` or `repo`
    #[serde(skip_serializing_if = "Option::is_none")]
    artifacts: Option<u64>,
    /// Bytes of those artifacts, counted apart from `bytes`; present with `artifacts`
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact_bytes: Option<u64>,
    /// Latest download of the group's data, else latest save; milliseconds since the Unix epoch
    last_accessed_at: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageReport {
    /// Largest first
    items: Vec<UsageItem>,
    /// Sum of `bytes` over `items`
    total_bytes: u64,
    /// Sum of `artifactBytes` over `items`; 0 when grouping by `scope`
    total_artifact_bytes: u64,
}

/// Get usage
///
/// Entries, bytes and last access per owner, repository or scope, optionally for one owner or
/// repository. Bytes are the sizes recorded at upload, not the disk used, which temporarily
/// doubles while an entry's parts and merged object coexist. Self-hosted artifacts are counted
/// apart (`artifacts`, `artifactBytes`) when grouping by owner or repository.
#[utoipa::path(
    get,
    path = "/usage",
    tag = "Tenancy",
    params(UsageQuery),
    responses((status = 200, body = UsageReport)),
)]
pub(crate) async fn get_usage(
    State(state): State<AppState>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<UsageReport>, ApiError> {
    let group_by = match query.group_by {
        UsageGroupBy::Owner => GroupBy::Owner,
        UsageGroupBy::Repo => GroupBy::Repo,
        UsageGroupBy::Scope => GroupBy::Scope,
    };
    let owner = query.owner_id.as_deref().filter(|id| !id.is_empty());
    let repo = query.repo_id.as_deref().filter(|id| !id.is_empty());
    let groups = usage::usage(&state.storage.db.pool, group_by, owner, repo).await?;
    let total_bytes = groups.iter().map(|group| group.bytes).sum();
    let mut items: Vec<UsageItem> = groups
        .into_iter()
        .map(|group| UsageItem {
            owner_id: group.owner_id,
            repo_id: group.repo_id,
            scope: group.scope,
            entries: group.entries,
            bytes: group.bytes,
            artifacts: None,
            artifact_bytes: None,
            last_accessed_at: group.last_accessed_at,
        })
        .collect();
    if group_by != GroupBy::Scope {
        let artifacts =
            usage::artifact_usage(&state.storage.db.pool, group_by, owner, repo).await?;
        add_artifacts(&mut items, artifacts);
    }
    let total_artifact_bytes = items
        .iter()
        .filter_map(|item| item.artifact_bytes)
        .fold(0, u64::saturating_add);
    Ok(Json(UsageReport {
        items,
        total_bytes,
        total_artifact_bytes,
    }))
}

/// Puts each group's artifacts next to its cache entries; owners and repositories that have only
/// artifacts get an item of their own.
fn add_artifacts(items: &mut Vec<UsageItem>, artifacts: Vec<usage::ArtifactGroup>) {
    let mut stored: BTreeMap<(Option<String>, Option<String>), (u64, u64)> = artifacts
        .into_iter()
        .map(|group| {
            (
                (group.owner_id, group.repo_id),
                (group.artifacts, group.bytes),
            )
        })
        .collect();
    for item in items.iter_mut() {
        let (count, bytes) = stored
            .remove(&(item.owner_id.clone(), item.repo_id.clone()))
            .unwrap_or_default();
        item.artifacts = Some(count);
        item.artifact_bytes = Some(bytes);
    }
    items.extend(stored.into_iter().map(|(key, (count, bytes))| UsageItem {
        owner_id: key.0,
        repo_id: key.1,
        scope: None,
        entries: 0,
        bytes: 0,
        artifacts: Some(count),
        artifact_bytes: Some(bytes),
        last_accessed_at: None,
    }));
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub(crate) struct AuditQuery {
    /// Number of rows, 1 to 500 (default 100); larger values are capped
    limit: Option<u64>,
}

/// One audited management action.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuditItem {
    /// Milliseconds since the Unix epoch
    at: i64,
    /// The `x-actor` header, default `api`
    actor: String,
    /// `delete_cache_entries`, `delete_cache_entry`, `delete_storage_location`, `delete_artifact`,
    /// `put_policies`, `put_allowed_owners`, `revoke_turbo_tokens`, `purge_turbo_artifacts`, or `policy_eviction` (one row per cleanup run that
    /// evicted entries by policy, actor `cleanup`)
    action: String,
    /// The filters given, as an object (`{"id": ...}` for a single entry); the new list for
    /// `put_*`; reasons and counts for `policy_eviction`. `{"truncated": true, ...}` if it was
    /// too long to keep
    #[schema(value_type = Object)]
    filter: serde_json::Value,
    deleted_entries: i64,
    deleted_bytes: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct AuditPage {
    /// Newest first
    items: Vec<AuditItem>,
}

/// Get audit log
///
/// Management deletions and configuration changes, newest first.
#[utoipa::path(
    get,
    path = "/audit",
    tag = "Tenancy",
    params(AuditQuery),
    responses((status = 200, body = AuditPage)),
)]
pub(crate) async fn list_audit(
    State(state): State<AppState>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<AuditPage>, ApiError> {
    let rows = audit::list(&state.storage.db, query.limit.unwrap_or(100).clamp(1, 500)).await?;
    Ok(Json(AuditPage {
        items: rows
            .into_iter()
            .map(|row| AuditItem {
                at: row.at,
                actor: row.actor,
                action: row.action,
                filter: serde_json::from_str(&row.filter).unwrap_or(serde_json::Value::Null),
                deleted_entries: row.deleted_entries,
                deleted_bytes: row.deleted_bytes,
            })
            .collect(),
    }))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboRevoke {
    /// Numeric organization id (`repository_owner_id`) of a stored owner
    #[schema(value_type = String)]
    owner_id: OwnerId,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurboRevoked {
    owner_id: String,
    /// The owner's new token epoch; tokens minted for an earlier one are refused
    turbo_epoch: i64,
}

/// Revoke turbo tokens
///
/// Raises the turbo token epoch of a stored owner, so that every turbo token minted for an
/// earlier epoch is refused with 403 from now on. The dashboard mints new tokens with the
/// returned epoch. The epoch survives restarts and `PUT /allowed-owners`.
#[utoipa::path(
    post,
    path = "/turbo/revoke",
    tag = "Tenancy",
    request_body = TurboRevoke,
    responses((status = 200, body = TurboRevoked), (status = 404, description = "The owner is not stored")),
)]
pub(crate) async fn revoke_turbo_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<TurboRevoked>, ApiError> {
    let request: TurboRevoke = serde_json::from_slice(&body)
        .map_err(|error| ApiError::bad_request(format!("Input validation failed: {error}")))?;
    let owner_id = request.owner_id.0;
    let Some(turbo_epoch) = state
        .w3
        .owners
        .bump_turbo_epoch(&state.storage.db, &owner_id)
        .await?
    else {
        return Err(ApiError::not_found("Owner is not stored"));
    };
    audit::record(
        &state.storage.db.pool,
        &audit::actor(actor_header(&headers)),
        "revoke_turbo_tokens",
        &serde_json::json!({ "ownerId": owner_id, "turboEpoch": turbo_epoch }),
        audit::Deleted::default(),
    )
    .await?;
    Ok(Json(TurboRevoked {
        owner_id,
        turbo_epoch,
    }))
}
