//! Management API: inspect and delete cache entries and storage locations.
#![expect(
    unused_qualifications,
    reason = "utoipa's path macro qualifies `params(...)` types"
)]

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use sea_orm::sea_query::{Expr, ExprTrait as _, Func};
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, Order, PaginatorTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, TransactionTrait as _,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_qs::DuplicateKeyBehavior;
use subtle::ConstantTimeEq as _;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, SecurityScheme};
use utoipa::openapi::{InfoBuilder, SecurityRequirement, ServerBuilder};
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use utoipa_scalar::Scalar;

use super::AppState;
use crate::cleanup::Task;
use crate::config::Config;
use crate::db::{CacheEntry, StorageLocation, cache_entries, storage_locations};
use crate::error::Failure;
use crate::storage::{CacheEntryMatch, CacheQuery, LocationDeletion};
use crate::w3::{artifact_routes as artifacts, audit, routes as w3, turbo_routes, usage};

/// GitHub limits cache keys to 512 characters.
const MAX_FILTER_VALUE_CHARS: usize = 512;
const API_KEY_HEADER: HeaderName = HeaderName::from_static("x-api-key");
const ACTOR_HEADER: HeaderName = HeaderName::from_static("x-actor");

/// An error in the shape of the original oRPC API: `{ defined, code, status, message }`.
#[derive(Debug, Serialize)]
pub(crate) struct ApiError {
    defined: bool,
    code: &'static str,
    #[serde(serialize_with = "serialize_status")]
    status: StatusCode,
    message: String,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "`serialize_with` passes the field by reference"
)]
fn serialize_status<S: serde::Serializer>(
    status: &StatusCode,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u16(status.as_u16())
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            defined: false,
            code,
            status,
            message: message.into(),
        }
    }

    pub(crate) fn not_found(message: &str) -> Self {
        Self {
            defined: true,
            ..Self::new(StatusCode::NOT_FOUND, "NOT_FOUND", message)
        }
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "BAD_REQUEST", message)
    }
}

impl From<sea_orm::DbErr> for ApiError {
    fn from(error: sea_orm::DbErr) -> Self {
        Failure::from(error).into()
    }
}

impl From<Failure> for ApiError {
    fn from(failure: Failure) -> Self {
        tracing::error!(error = %failure, "management API request failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_SERVER_ERROR",
            "Internal server error",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self)).into_response()
    }
}

/// Query parameters; repeated (`a=1&a=2`) and bracketed (`a[]=1`, `a[0]=1`) keys collect into
/// lists, and a repeated single value is rejected.
pub(crate) struct Query<T>(pub(crate) T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Query<T> {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, ApiError>> + Send {
        std::future::ready(
            serde_qs::Config::new()
                .duplicate_key_behavior(DuplicateKeyBehavior::Error)
                .deserialize_str(parts.uri.query().unwrap_or_default())
                .map(Self)
                .map_err(|error| {
                    ApiError::bad_request(format!("Input validation failed: {error}"))
                }),
        )
    }
}

/// A filter that may be left out but not set to `null`, which must not widen a deletion.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// Exact-match filters shared by listing and bulk deletion.
#[derive(Debug, Default, Deserialize, IntoParams, ToSchema)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
struct EntryFilter {
    /// Filter by exact cache key
    #[serde(default, deserialize_with = "present")]
    key: Option<String>,
    /// Filter by exact cache version
    #[serde(default, deserialize_with = "present")]
    version: Option<String>,
    /// Filter by exact cache scope
    #[serde(default, deserialize_with = "present")]
    scope: Option<String>,
    /// Filter by exact repository id
    #[serde(default, deserialize_with = "present")]
    repo_id: Option<String>,
    /// Filter by exact owner (organization) id; entries saved before owners were recorded have
    /// none and never match
    #[serde(default, deserialize_with = "present")]
    owner_id: Option<String>,
    /// Filter by cache key prefix (case-sensitive)
    #[serde(default, deserialize_with = "present")]
    key_prefix: Option<String>,
    /// Filter by cache scope prefix (case-sensitive)
    #[serde(default, deserialize_with = "present")]
    scope_prefix: Option<String>,
    /// Deletion only: allow an empty filter set, which deletes every entry
    #[serde(default)]
    all: bool,
}

/// A non-empty filter value.
fn given(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|value| !value.is_empty())
}

impl EntryFilter {
    /// Whether no filter narrows the match.
    fn is_empty(&self) -> bool {
        [
            &self.key,
            &self.version,
            &self.scope,
            &self.repo_id,
            &self.owner_id,
            &self.key_prefix,
            &self.scope_prefix,
        ]
        .into_iter()
        .all(|value| given(value.as_ref()).is_none())
    }

    /// The first filter whose value exceeds what the audit log keeps; cache keys and scopes are
    /// shorter than that anyway.
    fn too_long(&self) -> Option<&'static str> {
        [
            ("key", &self.key),
            ("version", &self.version),
            ("scope", &self.scope),
            ("repoId", &self.repo_id),
            ("ownerId", &self.owner_id),
            ("keyPrefix", &self.key_prefix),
            ("scopePrefix", &self.scope_prefix),
        ]
        .into_iter()
        .find(|(_, value)| {
            value
                .as_ref()
                .is_some_and(|value| value.chars().count() > MAX_FILTER_VALUE_CHARS)
        })
        .map(|(name, _)| name)
    }

    /// The filters that were given, for the audit log.
    fn audit(&self) -> serde_json::Value {
        let mut filter = serde_json::Map::new();
        for (name, value) in [
            ("key", &self.key),
            ("version", &self.version),
            ("scope", &self.scope),
            ("repoId", &self.repo_id),
            ("ownerId", &self.owner_id),
            ("keyPrefix", &self.key_prefix),
            ("scopePrefix", &self.scope_prefix),
        ] {
            if let Some(value) = given(value.as_ref()) {
                filter.insert(name.to_owned(), value.into());
            }
        }
        if self.all {
            filter.insert("all".to_owned(), true.into());
        }
        filter.into()
    }

    /// Every given filter must match; an empty filter matches everything.
    fn condition(&self) -> Condition {
        let prefixes = [
            (cache_entries::Column::Key, &self.key_prefix),
            (cache_entries::Column::Scope, &self.scope_prefix),
        ]
        .into_iter()
        .filter_map(|(column, value)| given(value.as_ref()).map(|value| (column, value)))
        .fold(Condition::all(), |condition, (column, prefix)| {
            // `SUBSTR` compares exactly where `LIKE` may ignore case, and needs no escaping.
            condition.add(
                Func::cust("SUBSTR")
                    .arg(column.into_expr())
                    .arg(1)
                    .arg(i32::try_from(prefix.chars().count()).unwrap_or(i32::MAX))
                    .eq(prefix),
            )
        });
        [
            (cache_entries::Column::Key, &self.key),
            (cache_entries::Column::Version, &self.version),
            (cache_entries::Column::Scope, &self.scope),
            (cache_entries::Column::RepoId, &self.repo_id),
            (cache_entries::Column::OwnerId, &self.owner_id),
        ]
        .into_iter()
        .filter_map(|(column, value)| {
            value
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| (column, value))
        })
        .fold(prefixes, |condition, (column, value)| {
            condition.add(column.eq(value))
        })
    }
}

/// Between 1 and 100.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "u8")]
struct ItemsPerPage(u8);

impl TryFrom<u8> for ItemsPerPage {
    type Error = &'static str;

    fn try_from(items: u8) -> Result<Self, Self::Error> {
        (1..=100)
            .contains(&items)
            .then_some(Self(items))
            .ok_or("itemsPerPage must be between 1 and 100")
    }
}

impl Default for ItemsPerPage {
    fn default() -> Self {
        Self(20)
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
struct Pagination {
    /// Number of items per page (1-100, default 20)
    #[param(value_type = Option<u8>, minimum = 1, maximum = 100)]
    #[serde(default)]
    items_per_page: ItemsPerPage,
    /// Page number (default 1)
    #[param(value_type = Option<u32>, minimum = 1)]
    #[serde(default = "first_page")]
    page: NonZeroU32,
}

const fn first_page() -> NonZeroU32 {
    NonZeroU32::MIN
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
struct MatchQuery {
    /// The primary cache key to match against
    primary_key: String,
    /// Optional fallback keys to try if the primary key does not match
    #[serde(default)]
    restore_keys: Vec<String>,
    /// Scopes to search within, checked in order; at least one
    scopes: Vec<String>,
    /// Repository id to match the cache entry against
    repo_id: String,
    /// Cache version identifier
    version: String,
}

#[derive(Debug, Serialize, ToSchema)]
struct CacheEntryPage {
    total: u64,
    items: Vec<CacheEntryItem>,
}

/// A cache entry as listed: its columns plus what the dashboard shows without a second lookup.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
struct CacheEntryItem {
    #[serde(flatten)]
    entry: CacheEntry,
    /// Payload bytes of the stored data; `null` while it is unknown (not yet merged)
    size_bytes: Option<i64>,
    /// When the entry was last saved, in milliseconds since the epoch. Saving a key again
    /// replaces its entry, so this is also when the current data was created.
    created_at: i64,
    /// The latest download of the entry's data, else its last save, in milliseconds
    last_accessed_at: i64,
}

/// What to order a listing by.
#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
enum SortField {
    /// Last download, else last save
    LastAccessed,
    /// Payload bytes
    Size,
    /// When the entry was saved
    Created,
}

#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Default, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
struct Sorting {
    /// Order by `lastAccessed`, `size` or `created`; default newest save first. Ties and the
    /// default break by id, so pages are stable.
    sort: Option<SortField>,
    /// `asc` or `desc` (default `desc`)
    order: Option<SortOrder>,
}

/// Get cache entry
///
/// Retrieve a single cache entry by its id.
#[utoipa::path(
    get,
    path = "/cache-entries/{id}",
    tag = "Cache Entries",
    responses(
        (status = 200, body = CacheEntry),
        (status = 404, description = "Cache entry not found"),
    ),
)]
async fn get_cache_entry(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CacheEntry>, ApiError> {
    cache_entries::Entity::find_by_id(id)
        .one(&state.storage.db.pool)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("Cache entry not found"))
}

/// Match cache entry
///
/// Find the best matching cache entry using the primary key and optional restore keys across the
/// given scopes. Returns the matched entry along with the match type, or null if no match is
/// found. Basically what the cache server does when deciding which cache entry to restore for a
/// given cache restore request.
#[utoipa::path(
    get,
    path = "/cache-entries/match",
    tag = "Cache Entries",
    params(MatchQuery),
    responses((status = 200, body = Option<CacheEntryMatch>)),
)]
async fn match_cache_entry(
    State(state): State<AppState>,
    Query(query): Query<MatchQuery>,
) -> Result<Json<Option<CacheEntryMatch>>, ApiError> {
    let query = CacheQuery {
        primary_key: query.primary_key,
        restore_keys: query.restore_keys,
        version: query.version,
        scopes: query.scopes,
        repo_id: query.repo_id,
        org: None,
    };
    if query.scopes.is_empty() {
        return Err(ApiError::bad_request(
            "Input validation failed: scopes is required",
        ));
    }
    Ok(Json(state.storage.match_cache_entry(&query).await?))
}

/// List cache entries
///
/// Retrieve a paginated list of cache entries, optionally filtered by key, version, scope,
/// repository and owner, in a stable order (newest first by default, then by id). `sort` and
/// `order` choose another; the `scope` filter takes an exact ref such as `refs/heads/main`. Items
/// carry `sizeBytes`, `createdAt` and `lastAccessedAt` besides the entry's columns.
#[utoipa::path(
    get,
    path = "/cache-entries",
    tag = "Cache Entries",
    params(EntryFilter, Sorting, Pagination),
    responses((status = 200, body = CacheEntryPage)),
)]
async fn list_cache_entries(
    State(state): State<AppState>,
    Query(filter): Query<EntryFilter>,
    Query(sorting): Query<Sorting>,
    Query(pagination): Query<Pagination>,
) -> Result<Json<CacheEntryPage>, ApiError> {
    let items_per_page = u64::from(pagination.items_per_page.0);
    let page = u64::from(pagination.page.get());
    let db = &state.storage.db.pool;
    let entries = cache_entries::Entity::find().filter(filter.condition());
    let order = match sorting.order {
        Some(SortOrder::Asc) => Order::Asc,
        Some(SortOrder::Desc) | None => Order::Desc,
    };
    let key: Expr = match sorting.sort {
        None | Some(SortField::Created) => cache_entries::Column::UpdatedAt.into_expr(),
        Some(SortField::Size) => Func::coalesce([
            storage_locations::Column::SizeBytes.into_expr(),
            Expr::val(0),
        ])
        .into(),
        Some(SortField::LastAccessed) => Func::coalesce([
            storage_locations::Column::LastDownloadedAt.into_expr(),
            cache_entries::Column::UpdatedAt.into_expr(),
        ])
        .into(),
    };
    // A total order, so that pages neither repeat nor skip entries.
    let rows = entries
        .clone()
        .find_also_related(storage_locations::Entity)
        .order_by(key, order)
        .order_by_asc(cache_entries::COLUMN.id)
        .limit(items_per_page)
        .offset(page.saturating_sub(1).saturating_mul(items_per_page))
        .all(db)
        .await?;
    let total = entries.count(db).await?;
    let items = rows
        .into_iter()
        .map(|(entry, location)| {
            let downloaded = location
                .as_ref()
                .and_then(|location| location.last_downloaded_at);
            CacheEntryItem {
                size_bytes: location.and_then(|location| location.size_bytes),
                created_at: entry.updated_at,
                last_accessed_at: downloaded.unwrap_or(entry.updated_at),
                entry,
            }
        })
        .collect();
    Ok(Json(CacheEntryPage { total, items }))
}

/// Delete cache entry
///
/// Delete a single cache entry by its id. Triggers cleanup of unreferenced storage locations.
#[utoipa::path(
    delete,
    path = "/cache-entries/{id}",
    tag = "Cache Entries",
    responses(
        (status = 200),
        (status = 404, description = "Cache entry not found; nothing is audited"),
    ),
)]
async fn delete_cache_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(), ApiError> {
    let actor = audit::actor(actor_header(&headers));
    let tx = state.storage.db.pool.begin().await?;
    let (entries, bytes) =
        usage::matching(&tx, cache_entries::Column::Id.eq(id.as_str()).into()).await?;
    if entries == 0 {
        return Err(ApiError::not_found("Cache entry not found"));
    }
    cache_entries::Entity::delete_by_id(id.as_str())
        .exec(&tx)
        .await?;
    audit::record(
        &tx,
        &actor,
        "delete_cache_entry",
        &serde_json::json!({ "id": id }),
        audit::Deleted { entries, bytes },
    )
    .await?;
    tx.commit().await?;
    state.cleanup.trigger(Task::StorageLocations);
    Ok(())
}

pub(crate) fn actor_header(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(ACTOR_HEADER)?;
    value.to_str().ok()
}

/// Delete cache entries
///
/// Delete multiple cache entries matching the given filters (all of them must match). An empty
/// filter set is rejected with 400 unless `all` is true. Writes an audit row (see
/// `GET /audit`) naming the `x-actor` header, default `api`. Triggers cleanup of unreferenced
/// storage locations.
#[utoipa::path(
    delete,
    path = "/cache-entries",
    tag = "Cache Entries",
    params(EntryFilter),
    request_body(content = EntryFilter, description = "The filters, also accepted as query"),
    responses(
        (status = 200, body = DeletedEntries),
        (status = 400, description = "No filter and `all` is not true"),
    ),
)]
async fn delete_cache_entries(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<EntryFilter>,
    body: axum::body::Bytes,
) -> Result<Json<DeletedEntries>, ApiError> {
    // Read whatever the Content-Type.
    let filter = if body.is_empty() {
        query
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| ApiError::bad_request(format!("Input validation failed: {error}")))?
    };
    if filter.is_empty() && !filter.all {
        return Err(ApiError::bad_request(
            "No filter given; pass at least one filter, or all=true to delete every entry",
        ));
    }
    if let Some(long) = filter.too_long() {
        return Err(ApiError::bad_request(format!(
            "The {long} filter is longer than {MAX_FILTER_VALUE_CHARS} characters"
        )));
    }
    let actor = audit::actor(actor_header(&headers));
    let condition = filter.condition();
    let tx = state.storage.db.pool.begin().await?;
    let (_, bytes) = usage::matching(&tx, condition.clone()).await?;
    let entries = cache_entries::Entity::delete_many()
        .filter(condition)
        .exec(&tx)
        .await?
        .rows_affected;
    audit::record(
        &tx,
        &actor,
        "delete_cache_entries",
        &filter.audit(),
        audit::Deleted { entries, bytes },
    )
    .await?;
    tx.commit().await?;
    state.cleanup.trigger(Task::StorageLocations);
    Ok(Json(DeletedEntries {
        deleted_entries: entries,
        deleted_bytes: bytes,
    }))
}

/// What a bulk deletion removed.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
struct DeletedEntries {
    deleted_entries: u64,
    /// Recorded payload bytes of the deleted entries; the data itself is removed by the storage
    /// cleanup shortly after
    deleted_bytes: u64,
}

/// Get storage location
///
/// Retrieve a single storage location by its id.
#[utoipa::path(
    get,
    path = "/storage-locations/{id}",
    tag = "Storage Locations",
    responses(
        (status = 200, body = StorageLocation),
        (status = 404, description = "Storage location not found"),
    ),
)]
async fn get_storage_location(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<StorageLocation>, ApiError> {
    storage_locations::Entity::find_by_id(id)
        .one(&state.storage.db.pool)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("Storage location not found"))
}

/// Delete storage location
///
/// Delete a storage location by its id. Removes the associated folder from storage, unless a
/// download is reading it.
#[utoipa::path(
    delete,
    path = "/storage-locations/{id}",
    tag = "Storage Locations",
    responses(
        (status = 200),
        (status = 409, description = "Storage location is being downloaded"),
    ),
)]
async fn delete_storage_location(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(), ApiError> {
    match state.storage.delete_storage_location(&id).await? {
        LocationDeletion::Deleted => {
            audit::record(
                &state.storage.db.pool,
                &audit::actor(actor_header(&headers)),
                "delete_storage_location",
                &serde_json::json!({ "id": id }),
                audit::Deleted::default(),
            )
            .await?;
            Ok(())
        }
        LocationDeletion::Missing => Ok(()),
        LocationDeletion::InUse => Err(ApiError {
            defined: true,
            ..ApiError::new(
                StatusCode::CONFLICT,
                "CONFLICT",
                "Storage location is being downloaded",
            )
        }),
    }
}

/// Compares in constant time for keys of the same length; the length of the real key is not a
/// secret worth hiding.
fn key_matches(given: &[u8], expected: &[u8]) -> bool {
    given.len() == expected.len() && bool::from(given.ct_eq(expected))
}

/// Failed attempts allowed per window before the API refuses everyone for the rest of it. The
/// API shares its port with the runners, so guessing the key must not be free. A wrong key from
/// the dashboard is a misconfiguration that fails every call anyway.
const MAX_FAILURES: u32 = 30;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct FailureLimit {
    window: Mutex<Option<(Instant, u32)>>,
}

impl FailureLimit {
    /// How much longer the API refuses requests, if it does.
    fn locked_for(&self) -> Option<Duration> {
        let current = *self.window.lock().unwrap_or_else(PoisonError::into_inner);
        let (started, failures) = current?;
        let left = FAILURE_WINDOW.checked_sub(started.elapsed())?;
        (failures >= MAX_FAILURES).then_some(left)
    }

    fn fail(&self) {
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        match *window {
            Some((started, failures)) if started.elapsed() < FAILURE_WINDOW => {
                *window = Some((started, failures.saturating_add(1)));
            }
            _ => *window = Some((Instant::now(), 1)),
        }
    }
}

pub(super) fn router(config: &Config) -> Router<AppState> {
    let Some(api_key) = config.management_api_key.clone() else {
        return Router::new().fallback(|| async {
            crate::http::HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Management API is disabled",
            )
        });
    };

    let (api, mut openapi) = OpenApiRouter::new()
        .routes(routes!(get_cache_entry, delete_cache_entry))
        .routes(routes!(match_cache_entry))
        .routes(routes!(list_cache_entries, delete_cache_entries))
        .routes(routes!(get_storage_location, delete_storage_location))
        .routes(routes!(w3::get_allowed_owners, w3::put_allowed_owners))
        .routes(routes!(w3::list_events))
        .routes(routes!(w3::revoke_turbo_tokens))
        .routes(routes!(turbo_routes::get_turbo_usage))
        .routes(routes!(turbo_routes::purge_turbo_artifacts))
        .routes(routes!(w3::get_policies, w3::put_policies))
        .routes(routes!(w3::get_usage))
        .routes(routes!(w3::list_audit))
        .routes(routes!(artifacts::list_artifacts))
        .routes(routes!(artifacts::download_artifact))
        .routes(routes!(artifacts::delete_artifact))
        .split_for_parts();
    openapi.info = InfoBuilder::new()
        .title("Cache Server Management API")
        .version("1.0.0")
        .build();
    openapi.servers = Some(vec![
        ServerBuilder::new()
            .url(format!("{}/management-api", config.api_base_url))
            .build(),
    ]);
    openapi
        .components
        .get_or_insert_with(Default::default)
        .add_security_scheme(
            "apiKeyHeader",
            SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::new("X-Api-Key"))),
        );
    openapi.security = Some(vec![SecurityRequirement::new(
        "apiKeyHeader",
        Vec::<String>::new(),
    )]);
    let docs = Html(Scalar::new(openapi.clone()).to_html());
    let spec = Json(openapi);

    let failures = Arc::new(FailureLimit::default());
    let authenticated = api.route_layer(axum::middleware::from_fn(
        move |request: Request, next: Next| {
            let failures = Arc::clone(&failures);
            let api_key = api_key.clone();
            async move {
                if let Some(wait) = failures.locked_for() {
                    let mut response = ApiError::new(
                        StatusCode::TOO_MANY_REQUESTS,
                        "TOO_MANY_REQUESTS",
                        "Too many failed attempts",
                    )
                    .into_response();
                    if let Ok(seconds) = Ord::max(wait.as_secs(), 1).to_string().parse() {
                        response.headers_mut().insert("retry-after", seconds);
                    }
                    return response;
                }
                let authorized = request
                    .headers()
                    .get(API_KEY_HEADER)
                    .is_some_and(|value| key_matches(value.as_bytes(), api_key.as_bytes()));
                if authorized {
                    next.run(request).await
                } else {
                    failures.fail();
                    ApiError::new(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "Unauthorized")
                        .into_response()
                }
            }
        },
    ));
    Router::new()
        .merge(authenticated)
        .route("/_docs", get(move || async move { docs }))
        .route("/_docs/spec.json", get(move || async move { spec }))
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found") })
}

#[cfg(test)]
mod tests;
