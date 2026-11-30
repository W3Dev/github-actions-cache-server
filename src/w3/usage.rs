//! Cache usage per owner, repository or scope, aggregated in SQL.

use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Func, SimpleExpr};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, QueryFilter as _, QuerySelect as _,
};

use super::entities::artifacts;
use crate::db::{cache_entries, storage_locations};
use crate::error::Result;

/// How [`usage`] groups entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupBy {
    Owner,
    Repo,
    Scope,
}

/// One group; `repo_id` and `scope` are set only when grouped that fine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Group {
    pub(crate) owner_id: Option<String>,
    pub(crate) repo_id: Option<String>,
    pub(crate) scope: Option<String>,
    pub(crate) entries: u64,
    pub(crate) bytes: u64,
    pub(crate) last_accessed_at: Option<i64>,
}

/// `SUM` returns a decimal on Postgres and MySQL; read it back as an integer.
fn integer_type(connection: &impl ConnectionTrait) -> &'static str {
    if connection.get_database_backend() == sea_orm::DbBackend::MySql {
        "SIGNED"
    } else {
        "BIGINT"
    }
}

/// Owner, repository, scope, entries, bytes, last access.
type Row = (
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
    Option<i64>,
);

fn clamp(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Entries and their recorded payload sizes, grouped. An entry without a recorded size counts
/// as 0 bytes. Entries sharing a storage location are each counted with its size. Largest
/// groups first. A group's last access is the latest download of its entries' data, else the
/// entry's last save.
pub(crate) async fn usage(
    connection: &impl ConnectionTrait,
    group_by: GroupBy,
    owner_id: Option<&str>,
    repo_id: Option<&str>,
) -> Result<Vec<Group>> {
    let mut group_columns = vec![cache_entries::Column::OwnerId];
    if matches!(group_by, GroupBy::Repo | GroupBy::Scope) {
        group_columns.push(cache_entries::Column::RepoId);
    }
    if group_by == GroupBy::Scope {
        group_columns.push(cache_entries::Column::Scope);
    }

    let size: SimpleExpr = Func::coalesce([
        storage_locations::Column::SizeBytes.into_expr(),
        Expr::val(0),
    ])
    .into();
    let accessed: SimpleExpr = Func::coalesce([
        storage_locations::Column::LastDownloadedAt.into_expr(),
        cache_entries::Column::UpdatedAt.into_expr(),
    ])
    .into();
    let sum = Func::cast_as(Func::sum(size), Alias::new(integer_type(connection)));

    let mut query = cache_entries::Entity::find()
        .select_only()
        .left_join(storage_locations::Entity);
    for &column in &group_columns {
        query = query.column(column).group_by(column);
    }
    if let Some(owner_id) = owner_id {
        query = query.filter(cache_entries::Column::OwnerId.eq(owner_id));
    }
    if let Some(repo_id) = repo_id {
        query = query.filter(cache_entries::Column::RepoId.eq(repo_id));
    }
    // Columns not grouped by are selected as NULL so the row shape stays fixed.
    for index in group_columns.len()..3 {
        query = query.column_as(
            Expr::value(Option::<String>::None),
            format!("unused{index}"),
        );
    }
    let rows: Vec<Row> = query
        .column_as(cache_entries::Column::Id.into_expr().count(), "entries")
        .column_as(SimpleExpr::from(sum), "bytes")
        .column_as(SimpleExpr::from(Func::max(accessed)), "lastAccessedAt")
        .into_tuple()
        .all(connection)
        .await?;

    let mut groups: Vec<Group> = rows
        .into_iter()
        .map(|row| Group {
            owner_id: row.0,
            repo_id: (group_by != GroupBy::Owner).then_some(row.1).flatten(),
            scope: (group_by == GroupBy::Scope).then_some(row.2).flatten(),
            entries: clamp(row.3),
            bytes: clamp(row.4.unwrap_or(0)),
            last_accessed_at: row.5,
        })
        .collect();
    groups.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.owner_id.cmp(&b.owner_id))
    });
    Ok(groups)
}

/// Entries and bytes matching `condition`, counted the way [`usage`] counts.
pub(crate) async fn matching(
    connection: &impl ConnectionTrait,
    condition: sea_orm::Condition,
) -> Result<(u64, u64)> {
    let sum = Func::cast_as(
        Func::sum(Func::coalesce([
            storage_locations::Column::SizeBytes.into_expr(),
            Expr::val(0),
        ])),
        Alias::new(integer_type(connection)),
    );
    let row: Option<(i64, Option<i64>)> = cache_entries::Entity::find()
        .select_only()
        .left_join(storage_locations::Entity)
        .filter(condition)
        .column_as(cache_entries::Column::Id.into_expr().count(), "entries")
        .column_as(SimpleExpr::from(sum), "bytes")
        .into_tuple()
        .one(connection)
        .await?;
    let (entries, bytes) = row.unwrap_or((0, None));
    Ok((clamp(entries), clamp(bytes.unwrap_or(0))))
}

/// Owner, repository, artifacts, bytes.
type ArtifactRow = (Option<String>, Option<String>, i64, Option<i64>);

/// The artifacts of one owner, or of one repository of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArtifactGroup {
    pub(crate) owner_id: Option<String>,
    /// Set only when grouped by repository.
    pub(crate) repo_id: Option<String>,
    pub(crate) artifacts: u64,
    pub(crate) bytes: u64,
}

/// Artifacts and their bytes per owner, or (grouped by `Repo`) per owner and repository. Expired
/// artifacts the cleanup has not removed yet still occupy storage, so they count.
pub(crate) async fn artifact_usage(
    connection: &impl ConnectionTrait,
    group_by: GroupBy,
    owner_id: Option<&str>,
    repo_id: Option<&str>,
) -> Result<Vec<ArtifactGroup>> {
    let by_repo = group_by == GroupBy::Repo;
    let sum = Func::cast_as(
        Func::sum(artifacts::Column::SizeBytes.into_expr()),
        Alias::new(integer_type(connection)),
    );
    let mut query = artifacts::Entity::find()
        .select_only()
        .column(artifacts::Column::OwnerId)
        .group_by(artifacts::Column::OwnerId);
    if by_repo {
        query = query
            .column(artifacts::Column::RepoId)
            .group_by(artifacts::Column::RepoId);
    } else {
        query = query.column_as(Expr::value(Option::<String>::None), "unusedRepo");
    }
    if let Some(owner_id) = owner_id {
        query = query.filter(artifacts::Column::OwnerId.eq(owner_id));
    }
    if let Some(repo_id) = repo_id {
        query = query.filter(artifacts::Column::RepoId.eq(repo_id));
    }
    let rows: Vec<ArtifactRow> = query
        .column_as(artifacts::Column::Id.into_expr().count(), "artifacts")
        .column_as(SimpleExpr::from(sum), "bytes")
        .into_tuple()
        .all(connection)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| ArtifactGroup {
            owner_id: row.0,
            repo_id: row.1,
            artifacts: clamp(row.2),
            bytes: clamp(row.3.unwrap_or(0)),
        })
        .collect())
}
