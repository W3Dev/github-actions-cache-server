//! The organizations allowed to use the cache.
//!
//! The set is the union of `ALLOWED_OWNER_IDS` and the ids stored through the management API.
//! It is read into memory at startup and on every change through this process, so a second
//! replica sharing the database sees changes only after a restart.

use std::collections::BTreeSet;
use std::sync::{PoisonError, RwLock};

use sea_orm::ActiveValue::Set;
use sea_orm::{EntityTrait as _, QueryOrder as _, TransactionTrait as _};

use super::config::W3Config;
use super::entities::allowed_owners;
use crate::db::{Db, now_ms};
use crate::error::Result;

#[derive(Debug)]
pub(crate) struct Owners {
    required: bool,
    from_env: BTreeSet<String>,
    stored: RwLock<BTreeSet<String>>,
}

async fn stored_ids(db: &Db) -> Result<BTreeSet<String>> {
    Ok(allowed_owners::Entity::find()
        .order_by_asc(allowed_owners::COLUMN.owner_id)
        .all(&db.pool)
        .await?
        .into_iter()
        .map(|owner| owner.owner_id)
        .collect())
}

impl Owners {
    pub(crate) async fn load(config: &W3Config, db: &Db) -> Result<Self> {
        Ok(Self {
            required: config.require_owner_allowlist,
            from_env: config.allowed_owner_ids.clone(),
            stored: RwLock::new(stored_ids(db).await?),
        })
    }

    pub(crate) const fn required(&self) -> bool {
        self.required
    }

    /// Whether a token of `owner_id` may use the cache. Without the allowlist everyone may; with
    /// it, a token that names no owner may not.
    pub(crate) fn permits(&self, owner_id: Option<&str>) -> bool {
        if !self.required {
            return true;
        }
        owner_id.is_some_and(|owner_id| {
            self.from_env.contains(owner_id)
                || self
                    .stored
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains(owner_id)
        })
    }

    pub(crate) fn env_ids(&self) -> Vec<String> {
        self.from_env.iter().cloned().collect()
    }

    pub(crate) fn stored(&self) -> Vec<String> {
        self.stored
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Replaces the stored ids, atomically in the database and then in memory.
    pub(crate) async fn replace(&self, db: &Db, owner_ids: BTreeSet<String>) -> Result<()> {
        let tx = db.pool.begin().await?;
        allowed_owners::Entity::delete_many().exec(&tx).await?;
        if !owner_ids.is_empty() {
            let added_at = now_ms();
            allowed_owners::Entity::insert_many(owner_ids.iter().map(|owner_id| {
                allowed_owners::ActiveModel {
                    owner_id: Set(owner_id.clone()),
                    added_at: Set(added_at),
                }
            }))
            .exec_without_returning(&tx)
            .await?;
        }
        tx.commit().await?;
        *self.stored.write().unwrap_or_else(PoisonError::into_inner) = owner_ids;
        Ok(())
    }
}
