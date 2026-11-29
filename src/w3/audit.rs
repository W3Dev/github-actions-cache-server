//! The audit log of management deletions.

use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait, EntityTrait as _, QueryOrder as _, QuerySelect as _};

use super::entities::audit;
use crate::db::{Db, now_ms};
use crate::error::Result;

/// The actor when `x-actor` is absent.
pub(crate) const DEFAULT_ACTOR: &str = "api";
const MAX_ACTOR_CHARS: usize = 200;
/// Room for every bulk-delete filter at its longest, with JSON escaping.
const MAX_FILTER_CHARS: usize = 32_768;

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

/// The filter as stored: always valid JSON. One too long to keep is replaced by a marker with
/// its beginning, rather than cut into text that no longer parses.
fn bounded(filter: &serde_json::Value) -> String {
    let text = filter.to_string();
    if text.chars().count() <= MAX_FILTER_CHARS {
        return text;
    }
    serde_json::json!({
        "truncated": true,
        "preview": text.chars().take(1000).collect::<String>(),
    })
    .to_string()
}

/// Writes the audit row, on `connection` so it can share the deletion's transaction.
pub(crate) async fn record(
    connection: &impl ConnectionTrait,
    actor: &str,
    action: &str,
    filter: &serde_json::Value,
    deleted: Deleted,
) -> Result<()> {
    let filter = bounded(filter);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_too_long_to_keep_stays_valid_json() {
        let short = serde_json::json!({ "key": "a" });
        assert_eq!(bounded(&short), short.to_string(), "kept as is");
        let long = serde_json::json!({ "key": "a".repeat(MAX_FILTER_CHARS) });
        let stored: serde_json::Value = serde_json::from_str(&bounded(&long)).unwrap();
        assert_eq!(stored["truncated"], true, "marked");
        assert!(stored["preview"].as_str().unwrap().starts_with("{\"key\""));
    }
}
