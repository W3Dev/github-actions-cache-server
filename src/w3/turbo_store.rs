//! What the turbo artifacts may occupy: per-owner and global byte caps, idle lifetimes, and the
//! least-recently-used eviction that enforces them.
//!
//! Eviction runs after each upload, and the scheduled policy cleanup sweeps expired and
//! over-cap artifacts too. Both go through [`delete`], which removes the row first and the bytes
//! after, and skips a row that was read since it was selected.

use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _,
};

use super::entities::turbo_artifacts as table;
use super::policies::Policy;
use crate::db::{Db, now_ms};
use crate::error::Result;
use crate::storage::Storage;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Rows an eviction or expiry statement looks at.
const PAGE: u64 = 200;

/// An owner's byte cap when no policy says otherwise.
pub(crate) const DEFAULT_OWNER_BYTES: u64 = 30 * 1024 * 1024 * 1024;
/// Days an artifact may go unread when no policy says otherwise.
pub(crate) const DEFAULT_IDLE_TTL_DAYS: i64 = 14;
/// Days an artifact written by an untrusted token may go unread when no policy says otherwise.
pub(crate) const DEFAULT_UNTRUSTED_TTL_DAYS: i64 = 3;

/// The limits of one owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) max_bytes: u64,
    pub(crate) idle_ttl_days: i64,
    pub(crate) untrusted_ttl_days: i64,
}

/// The turbo limits of `owner`, each from the owner's policy, else the global policy, else the
/// default. Policies that name a repository do not apply to turbo.
pub(crate) fn limits(policies: &[Policy], owner: &str) -> Limits {
    let applicable = |policy: &&Policy| {
        policy.repo_id.is_none() && policy.owner_id.as_deref().is_none_or(|id| id == owner)
    };
    // The owner's own row first, then the global one.
    let mut rows: Vec<&Policy> = policies.iter().filter(applicable).collect();
    rows.sort_by_key(|policy| policy.owner_id.is_none());
    let pick = |value: fn(&Policy) -> Option<i64>| rows.iter().find_map(|policy| value(policy));
    Limits {
        max_bytes: pick(|policy| policy.turbo_max_bytes)
            .and_then(|bytes| u64::try_from(bytes).ok())
            .unwrap_or(DEFAULT_OWNER_BYTES),
        idle_ttl_days: pick(|policy| policy.turbo_idle_ttl_days).unwrap_or(DEFAULT_IDLE_TTL_DAYS),
        untrusted_ttl_days: pick(|policy| policy.turbo_untrusted_ttl_days)
            .unwrap_or(DEFAULT_UNTRUSTED_TTL_DAYS),
    }
}

impl Limits {
    /// The time before which an unread trusted artifact has expired, as of `now`.
    pub(crate) const fn trusted_cutoff(&self, now: i64) -> i64 {
        now.saturating_sub(self.idle_ttl_days.saturating_mul(DAY_MS))
    }

    /// The same for an untrusted one, which never outlives a trusted one.
    pub(crate) fn untrusted_cutoff(&self, now: i64) -> i64 {
        let days = self.untrusted_ttl_days.min(self.idle_ttl_days);
        now.saturating_sub(days.saturating_mul(DAY_MS))
    }
}

/// What a pass removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Removed {
    pub(crate) artifacts: u64,
    pub(crate) bytes: u64,
}

impl Removed {
    const fn add(&mut self, other: Self) {
        self.artifacts = self.artifacts.saturating_add(other.artifacts);
        self.bytes = self.bytes.saturating_add(other.bytes);
    }
}

fn clamp(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Bytes stored, of one owner or of all.
pub(crate) async fn stored_bytes(db: &Db, owner: Option<&str>) -> Result<u64> {
    let mut query = table::Entity::find()
        .select_only()
        .expr(db.dialect.sum_bigint(table::Column::SizeBytes));
    if let Some(owner) = owner {
        query = query.filter(table::Column::OwnerId.eq(owner));
    }
    let total: Option<i64> = query.into_tuple().one(&db.pool).await?;
    Ok(clamp(total.unwrap_or(0)))
}

/// Deletes an artifact's row and then its bytes. With `unread_since`, only if it has not been
/// read since; returns whether the row was deleted.
pub(crate) async fn delete(
    storage: &Storage,
    owner: &str,
    hash: &str,
    unread_since: Option<i64>,
) -> Result<bool> {
    let mut statement = table::Entity::delete_many()
        .filter(table::Column::OwnerId.eq(owner))
        .filter(table::Column::Hash.eq(hash));
    if let Some(at) = unread_since {
        statement = statement.filter(table::Column::LastAccessedAt.eq(at));
    }
    if statement.exec(&storage.db.pool).await?.rows_affected == 0 {
        return Ok(false);
    }
    let folder = format!("{}/{owner}/{hash}", super::turbo::STORAGE_ROOT);
    if let Err(error) = storage.adapter.delete_folder(&folder).await {
        tracing::warn!(%error, owner, hash, "turbo artifact bytes were not deleted");
    }
    Ok(true)
}

type Selected = (String, String, i64, i64);

/// Deletes the least recently read artifacts of `owner` (every owner when `None`) until at
/// least `excess` bytes are gone, never `protect`.
pub(crate) async fn evict_oldest(
    storage: &Storage,
    owner: Option<&str>,
    mut excess: u64,
    protect: Option<(&str, &str)>,
) -> Result<Removed> {
    let mut removed = Removed::default();
    while excess > 0 {
        let mut query = table::Entity::find()
            .select_only()
            .columns([table::Column::OwnerId, table::Column::Hash])
            .column(table::Column::SizeBytes)
            .column(table::Column::LastAccessedAt);
        if let Some(owner) = owner {
            query = query.filter(table::Column::OwnerId.eq(owner));
        }
        if let Some((protected_owner, protected_hash)) = protect {
            query = query.filter(
                Condition::any()
                    .add(table::Column::OwnerId.ne(protected_owner))
                    .add(table::Column::Hash.ne(protected_hash)),
            );
        }
        let rows: Vec<Selected> = query
            .order_by_asc(table::Column::LastAccessedAt)
            .order_by_asc(table::Column::OwnerId)
            .order_by_asc(table::Column::Hash)
            .limit(PAGE)
            .into_tuple()
            .all(&storage.db.pool)
            .await?;
        if rows.is_empty() {
            break;
        }
        for (row_owner, hash, size, accessed) in rows {
            if excess == 0 {
                break;
            }
            if delete(storage, &row_owner, &hash, Some(accessed)).await? {
                let size = clamp(size);
                excess = excess.saturating_sub(size);
                removed.add(Removed {
                    artifacts: 1,
                    bytes: size,
                });
            }
        }
    }
    Ok(removed)
}

/// Brings `owner` under its cap and then the whole store under `global`, evicting least
/// recently read artifacts first and never `protect`.
pub(crate) async fn enforce(
    storage: &Storage,
    owner: &str,
    limits: &Limits,
    global: u64,
    protect: Option<(&str, &str)>,
) -> Result<Removed> {
    let mut removed = Removed::default();
    let used = stored_bytes(&storage.db, Some(owner)).await?;
    if used > limits.max_bytes {
        removed.add(
            evict_oldest(
                storage,
                Some(owner),
                used.saturating_sub(limits.max_bytes),
                protect,
            )
            .await?,
        );
    }
    let total = stored_bytes(&storage.db, None).await?;
    if total > global {
        removed.add(evict_oldest(storage, None, total.saturating_sub(global), protect).await?);
    }
    Ok(removed)
}

/// The scheduled pass: expires what has gone unread past its owner's lifetime, then enforces
/// every owner's cap and the global one.
pub(crate) async fn sweep(storage: &Storage, policies: &[Policy], global: u64) -> Result<Removed> {
    let now = now_ms();
    let mut removed = Removed::default();
    let owners: Vec<String> = table::Entity::find()
        .select_only()
        .column(table::Column::OwnerId)
        .distinct()
        .into_tuple()
        .all(&storage.db.pool)
        .await?;
    for owner in &owners {
        let owner_limits = limits(policies, owner);
        loop {
            let expired: Vec<Selected> = table::Entity::find()
                .select_only()
                .columns([table::Column::OwnerId, table::Column::Hash])
                .column(table::Column::SizeBytes)
                .column(table::Column::LastAccessedAt)
                .filter(table::Column::OwnerId.eq(owner.as_str()))
                .filter(
                    Condition::any()
                        .add(Condition::all().add(table::Column::Trusted.eq(true)).add(
                            table::Column::LastAccessedAt.lt(owner_limits.trusted_cutoff(now)),
                        ))
                        .add(Condition::all().add(table::Column::Trusted.eq(false)).add(
                            table::Column::LastAccessedAt.lt(owner_limits.untrusted_cutoff(now)),
                        )),
                )
                .limit(PAGE)
                .into_tuple()
                .all(&storage.db.pool)
                .await?;
            if expired.is_empty() {
                break;
            }
            let mut progressed = false;
            for (row_owner, hash, size, accessed) in expired {
                if delete(storage, &row_owner, &hash, Some(accessed)).await? {
                    progressed = true;
                    removed.add(Removed {
                        artifacts: 1,
                        bytes: clamp(size),
                    });
                }
            }
            if !progressed {
                break;
            }
        }
        removed.add(enforce(storage, owner, &owner_limits, global, None).await?);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
