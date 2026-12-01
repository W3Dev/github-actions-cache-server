//! Multi-tenant additions of the W3 fork: owner allowlist, event log and readiness probe.
//!
//! Kept in one module tree, apart from upstream's, so that rebasing onto a new upstream release
//! only touches the few call sites that hook into it.

pub(crate) mod artifact_routes;
pub(crate) mod artifacts;
pub(crate) mod audit;
mod auth;
mod config;
pub(crate) mod entities;
pub(crate) mod events;
pub(crate) mod health;
mod owners;
pub(crate) mod policies;
pub(crate) mod routes;
pub(crate) mod turbo;
pub(crate) mod turbo_auth;
pub(crate) mod turbo_routes;
pub(crate) mod turbo_store;
pub(crate) mod usage;

use std::sync::Arc;

pub(crate) use self::auth::{Rejection, TokenContext};
pub(crate) use self::config::W3Config;
pub(crate) use self::events::{EventKind, EventRecorder, NewEvent, RejectionLog};
pub(crate) use self::owners::Owners;
pub(crate) use self::policies::PolicyCache;
use crate::db::Db;
use crate::error::Result;

/// Everything the fork adds, shared by request handlers.
#[derive(Debug)]
pub(crate) struct W3 {
    pub(crate) owners: Owners,
    pub(crate) events: EventRecorder,
    /// Throttles the events of refused requests.
    pub(crate) rejections: RejectionLog,
    /// The cached answer of `/health/ready`.
    pub(crate) readiness: health::Readiness,
    /// The policies as restores see them, for `shareAcrossRepos`.
    pub(crate) policies: PolicyCache,
    /// See `LOOKUP_DEADLINE_MS`.
    pub(crate) lookup_deadline: Option<std::time::Duration>,
    /// The Turborepo remote cache.
    pub(crate) turbo: turbo::Turbo,
}

impl W3 {
    pub(crate) async fn new(config: &W3Config, db: &Db) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            owners: Owners::load(config, db).await?,
            events: EventRecorder::spawn(db.clone(), config.event_queue_capacity),
            rejections: RejectionLog::default(),
            readiness: health::Readiness::default(),
            policies: PolicyCache::default(),
            lookup_deadline: config.lookup_deadline,
            turbo: turbo::Turbo::new(config),
        }))
    }
}
