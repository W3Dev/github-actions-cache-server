//! The organizations the server serves, and which of its features each may use.
//!
//! The set is the union of `ALLOWED_OWNER_IDS` (the cache only) and the owners stored through the
//! management API, each with a flag per feature. It is read into memory at startup and on every
//! change through this process, so a second replica sharing the database sees changes only after
//! a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{PoisonError, RwLock};

use sea_orm::ActiveValue::Set;
use sea_orm::{EntityTrait as _, QueryOrder as _, TransactionTrait as _};

use super::config::W3Config;
use super::entities::allowed_owners;
use crate::db::{Db, now_ms};
use crate::error::Result;

/// What a listed owner may use here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OwnerFeatures {
    /// Its cache requests are served; `false` refuses them, even without the allowlist.
    pub(crate) cache: bool,
    /// Its artifact requests are served here; `false` hands them to GitHub.
    pub(crate) artifacts: bool,
}

impl OwnerFeatures {
    /// What `ALLOWED_OWNER_IDS` and the legacy `ownerIds` list grant.
    pub(crate) const CACHE_ONLY: Self = Self {
        cache: true,
        artifacts: false,
    };
}

#[derive(Debug)]
pub(crate) struct Owners {
    required: bool,
    from_env: BTreeSet<String>,
    stored: RwLock<BTreeMap<String, OwnerFeatures>>,
}

async fn stored_owners(db: &Db) -> Result<BTreeMap<String, OwnerFeatures>> {
    Ok(allowed_owners::Entity::find()
        .order_by_asc(allowed_owners::COLUMN.owner_id)
        .all(&db.pool)
        .await?
        .into_iter()
        .map(|owner| {
            (
                owner.owner_id,
                OwnerFeatures {
                    cache: owner.cache,
                    artifacts: owner.artifacts,
                },
            )
        })
        .collect())
}

impl Owners {
    pub(crate) async fn load(config: &W3Config, db: &Db) -> Result<Self> {
        Ok(Self {
            required: config.require_owner_allowlist,
            from_env: config.allowed_owner_ids.clone(),
            stored: RwLock::new(stored_owners(db).await?),
        })
    }

    pub(crate) const fn required(&self) -> bool {
        self.required
    }

    /// The features of a listed owner; `None` for one that is not listed. An owner listed both
    /// in the environment and in the database has what either grants.
    fn features(&self, owner_id: &str) -> Option<OwnerFeatures> {
        let stored = self
            .stored
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(owner_id)
            .copied();
        match (stored, self.from_env.contains(owner_id)) {
            (Some(stored), true) => Some(OwnerFeatures {
                cache: true,
                artifacts: stored.artifacts,
            }),
            (Some(stored), false) => Some(stored),
            (None, true) => Some(OwnerFeatures::CACHE_ONLY),
            (None, false) => None,
        }
    }

    /// Whether a token of `owner_id` may use the cache. A listed owner has its flag. Otherwise,
    /// without the allowlist everyone may; with it, no one else may, and neither may a token that
    /// names no owner.
    pub(crate) fn permits(&self, owner_id: Option<&str>) -> bool {
        owner_id
            .and_then(|owner_id| self.features(owner_id))
            .map_or(!self.required, |features| features.cache)
    }

    /// Whether the artifacts of `owner_id` are served here. Opt-in: only a listed owner with the
    /// flag, whether or not the allowlist is required, so that deploying this version never
    /// moves anyone's artifacts off GitHub.
    pub(crate) fn serves_artifacts(&self, owner_id: Option<&str>) -> bool {
        owner_id
            .and_then(|owner_id| self.features(owner_id))
            .is_some_and(|features| features.artifacts)
    }

    pub(crate) fn env_ids(&self) -> Vec<String> {
        self.from_env.iter().cloned().collect()
    }

    pub(crate) fn stored(&self) -> Vec<(String, OwnerFeatures)> {
        self.stored
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, features)| (id.clone(), *features))
            .collect()
    }

    /// Replaces the stored owners, atomically in the database and then in memory.
    pub(crate) async fn replace(
        &self,
        db: &Db,
        owners: BTreeMap<String, OwnerFeatures>,
    ) -> Result<()> {
        let tx = db.pool.begin().await?;
        allowed_owners::Entity::delete_many().exec(&tx).await?;
        if !owners.is_empty() {
            let added_at = now_ms();
            allowed_owners::Entity::insert_many(owners.iter().map(|(owner_id, features)| {
                allowed_owners::ActiveModel {
                    owner_id: Set(owner_id.clone()),
                    added_at: Set(added_at),
                    cache: Set(features.cache),
                    artifacts: Set(features.artifacts),
                }
            }))
            .exec_without_returning(&tx)
            .await?;
        }
        tx.commit().await?;
        *self.stored.write().unwrap_or_else(PoisonError::into_inner) = owners;
        Ok(())
    }
}
