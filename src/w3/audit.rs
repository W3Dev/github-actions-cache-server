//! The audit log of management deletions.

use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait, EntityTrait as _, QueryOrder as _, QuerySelect as _};

use super::entities::audit;
use crate::db::{Db, now_ms};
use crate::error::Result;

/// The actor when `x-actor` is absent.
pub(crate) const DEFAULT_ACTOR: &str = "api";
const MAX_ACTOR_CHARS: usize = 200;
const MAX_FILTER_CHARS: usize = 2000;

/// A caller-chosen label, trimmed and bounded; blank means the default.
pub(crate) fn actor(header: Option<&str>) -> String {
    let actor: String = header
        .map(str::trim)
        .filter(|actor| !actor.is_empty())
        .unwrap_or(DEFAULT_ACTOR)
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_ACTOR_CHARS)
        .collect();
    if actor.is_empty() {
        DEFAULT_ACTOR.to_owned()
    } else {
        actor
    }
}

/// What a deletion removed.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Deleted {
    pub(crate) entries: u64,
    pub(crate) bytes: u64,
}

/// Writes the audit row, on `connection` so it can share the deletion's transaction.
pub(crate) async fn record(
    connection: &impl ConnectionTrait,
    actor: &str,
    action: &str,
    filter: &serde_json::Value,
    deleted: Deleted,
) -> Result<()> {
    let mut filter = filter.to_string();
    if filter.chars().count() > MAX_FILTER_CHARS {
        filter = filter.chars().take(MAX_FILTER_CHARS).collect();
    }
    audit::Entity::insert(audit::ActiveModel {
        at: Set(now_ms()),
        actor: Set(actor.to_owned()),
        action: Set(action.to_owned()),
        filter: Set(filter),
        deleted_entries: Set(i64::try_from(deleted.entries).unwrap_or(i64::MAX)),
        deleted_bytes: Set(i64::try_from(deleted.bytes).unwrap_or(i64::MAX)),
        ..Default::default()
    })
    .exec_without_returning(connection)
    .await?;
    Ok(())
}

/// The newest rows first.
pub(crate) async fn list(db: &Db, limit: u64) -> Result<Vec<audit::Model>> {
    Ok(audit::Entity::find()
        .order_by_desc(audit::COLUMN.id)
        .limit(limit)
        .all(&db.pool)
        .await?)
}
