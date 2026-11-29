//! Twirp `CacheService` handlers and the metrics endpoint.

use std::time::Instant;

use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse as _, Response};
use twirp::{Request, TwirpErrorResponse};

use super::AppState;
use crate::db::now_ms;
use crate::error::Failure;
use crate::http::HttpError;
use crate::metrics::LookupResult;
use crate::scope::{CacheScope, Unauthorized};
use crate::storage::{CacheQuery, CreatedUpload, EntryIdentity, OrgLookup};
use crate::twirp::{
    CreateCacheEntryRequest, CreateCacheEntryResponse, FinalizeCacheEntryUploadRequest,
    FinalizeCacheEntryUploadResponse, GetCacheEntryDownloadUrlRequest,
    GetCacheEntryDownloadUrlResponse,
};
use crate::w3::policies::ShareMode;
use crate::w3::{EventKind, NewEvent, TokenContext};

impl From<Unauthorized> for TwirpErrorResponse {
    fn from(unauthorized: Unauthorized) -> Self {
        twirp::unauthenticated(unauthorized.0)
    }
}

impl From<Failure> for TwirpErrorResponse {
    fn from(failure: Failure) -> Self {
        tracing::error!(error = %failure, "request failed");
        twirp::internal("Internal Server Error")
    }
}

/// The identity a save writes under: the token's first writable scope.
fn save_identity(
    scope: &CacheScope,
    context: &TokenContext,
    key: String,
    version: String,
) -> twirp::Result<EntryIdentity> {
    let write_scope = scope
        .write_scope()
        .ok_or_else(|| twirp::permission_denied("No scope with write permission found"))?;
    Ok(EntryIdentity {
        key: non_empty(key)?,
        version: non_empty(version)?,
        scope: write_scope.scope.clone(),
        repo_id: scope.repo_id.clone(),
        owner_id: context.owner_id.clone(),
        saved_from_default_branch: scope.is_default_branch(),
    })
}

/// Rejects the empty `key` or `version` an omitted field decodes to.
fn non_empty(field: String) -> twirp::Result<String> {
    if field.is_empty() {
        return Err(twirp::invalid_argument(
            "key and version must be non-empty strings",
        ));
    }
    Ok(field)
}

/// Milliseconds since `started`.
fn elapsed_ms(started: Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)
}

/// Logs a save that was refused, with whatever of its identity is known.
fn save_rejected(
    state: &AppState,
    context: &TokenContext,
    scope: Option<String>,
    key: String,
    version: String,
) {
    state.w3.events.record(NewEvent {
        key: Some(key),
        version: Some(version),
        scope,
        ..context.event(EventKind::SaveRejected)
    });
}

#[twirp::async_trait::async_trait]
impl crate::twirp::CacheService for AppState {
    async fn create_cache_entry(
        &self,
        req: Request<CreateCacheEntryRequest>,
    ) -> twirp::Result<twirp::Response<CreateCacheEntryResponse>> {
        let (scope, context) = self.authorize(req.headers()).await?;
        let CreateCacheEntryRequest { key, version } = req.into_body();
        let identity = save_identity(&scope, &context, key.clone(), version.clone())
            .inspect_err(|_rejected| save_rejected(self, &context, None, key, version))?;
        match self.storage.create_upload(&identity).await? {
            CreatedUpload::Created { upload, capability } => {
                Ok(twirp::Response::new(CreateCacheEntryResponse {
                    ok: true,
                    // The capability is base64url, so it needs no escaping.
                    signed_upload_url: format!(
                        "{}/devstoreaccount1/upload/{}?sig={capability}",
                        self.config.api_base_url, upload.id
                    ),
                    message: String::new(),
                }))
            }
            // GitHub answers a duplicate reservation with 409, not 200 with ok: false.
            CreatedUpload::AlreadyExists => {
                save_rejected(
                    self,
                    &context,
                    Some(identity.scope),
                    identity.key,
                    identity.version,
                );
                Err(twirp::already_exists(
                    "cache entry with the same key, version, and scope already exists",
                ))
            }
        }
    }

    async fn finalize_cache_entry_upload(
        &self,
        req: Request<FinalizeCacheEntryUploadRequest>,
    ) -> twirp::Result<twirp::Response<FinalizeCacheEntryUploadResponse>> {
        let (scope, context) = self.authorize(req.headers()).await?;
        let FinalizeCacheEntryUploadRequest { key, version, .. } = req.into_body();
        let identity = save_identity(&scope, &context, key.clone(), version.clone())
            .inspect_err(|_rejected| save_rejected(self, &context, None, key, version))?;
        let Some((upload, size_bytes)) = self.storage.complete_upload_sized(&identity).await?
        else {
            save_rejected(
                self,
                &context,
                Some(identity.scope),
                identity.key,
                identity.version,
            );
            return Err(twirp::not_found("Upload not found"));
        };
        self.metrics.record_upload();
        self.w3.events.record(NewEvent {
            key: Some(identity.key),
            version: Some(identity.version),
            scope: Some(identity.scope),
            bytes: Some(size_bytes),
            // From reservation to finalization: how long the save took the job.
            duration_ms: Some(now_ms().saturating_sub(upload.created_at)),
            ..context.event(EventKind::Save)
        });
        Ok(twirp::Response::new(FinalizeCacheEntryUploadResponse {
            ok: true,
            entry_id: upload.id,
            message: String::new(),
        }))
    }

    async fn get_cache_entry_download_url(
        &self,
        req: Request<GetCacheEntryDownloadUrlRequest>,
    ) -> twirp::Result<twirp::Response<GetCacheEntryDownloadUrlResponse>> {
        let (scope, context) = self.authorize(req.headers()).await?;
        let GetCacheEntryDownloadUrlRequest {
            key,
            restore_keys,
            version,
        } = req.into_body();
        let share = match context.owner_id.as_deref() {
            None => ShareMode::Off,
            Some(owner) => {
                self.w3
                    .policies
                    .share_mode(&self.storage.db, Some(owner), &scope.repo_id)
                    .await?
            }
        };
        let query = CacheQuery {
            primary_key: non_empty(key)?,
            restore_keys,
            version: non_empty(version)?,
            scopes: scope.read_scopes(),
            repo_id: scope.repo_id.clone(),
            org: context
                .owner_id
                .clone()
                .filter(|_owner| share != ShareMode::Off)
                .map(|owner_id| OrgLookup {
                    owner_id,
                    default_branch_only: share == ShareMode::DefaultBranch,
                }),
        };
        let started = Instant::now();
        let lookup = self.storage.cache_entry_with_download_url(&query);
        let matched = match self.w3.lookup_deadline {
            None => lookup.await?,
            // Dropping the lookup at the deadline is safe: it holds no state that outlives it
            // (see `Storage::cache_entry_with_download_url`).
            Some(deadline) => match tokio::time::timeout(deadline, lookup).await {
                Ok(outcome) => outcome?,
                Err(_elapsed) => {
                    tracing::warn!(
                        key = query.primary_key,
                        deadline_ms = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
                        "lookup exceeded its deadline; answering as a miss"
                    );
                    self.metrics.record_lookup(LookupResult::Miss);
                    self.w3.events.record(NewEvent {
                        key: Some(query.primary_key.clone()),
                        version: Some(query.version.clone()),
                        scope: query.scopes.first().cloned(),
                        duration_ms: Some(elapsed_ms(started)),
                        ..context.event(EventKind::LookupTimeout)
                    });
                    return Ok(twirp::Response::new(
                        GetCacheEntryDownloadUrlResponse::default(),
                    ));
                }
            },
        };
        self.metrics.record_lookup(if matched.is_some() {
            LookupResult::Hit
        } else {
            LookupResult::Miss
        });
        let event = match &matched {
            Some(matched) => NewEvent {
                key: Some(matched.entry.key.clone()),
                scope: Some(matched.entry.scope.clone()),
                bytes: matched.size_bytes,
                source_repo_id: matched.org_shared.then(|| matched.entry.repo_id.clone()),
                org_shared: matched.org_shared,
                ..context.event(if matched.entry.key == query.primary_key {
                    EventKind::RestoreHit
                } else {
                    EventKind::RestorePartial
                })
            },
            None => NewEvent {
                key: Some(query.primary_key.clone()),
                scope: query.scopes.first().cloned(),
                ..context.event(EventKind::RestoreMiss)
            },
        };
        self.w3.events.record(NewEvent {
            version: Some(query.version.clone()),
            duration_ms: Some(elapsed_ms(started)),
            ..event
        });
        Ok(twirp::Response::new(matched.map_or_else(
            Default::default,
            |matched| GetCacheEntryDownloadUrlResponse {
                ok: true,
                signed_download_url: matched.download_url,
                matched_key: matched.entry.key,
            },
        )))
    }
}

pub(super) async fn metrics(State(state): State<AppState>) -> Result<Response, HttpError> {
    let body = state.metrics.render(&state.storage.db).await?;
    Ok(([(CONTENT_TYPE, prometheus::TEXT_FORMAT)], body).into_response())
}
