//! The fork's cross-repository sharing: the policy field that enables it, whether an entry was
//! saved from the default branch, and the event fields that attribute a shared restore.

use sea_orm::DbBackend;
use sea_orm_migration::prelude::*;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0004_org_sharing"
    }
}

fn text_null(backend: DbBackend, column: &'static str, length: u32) -> ColumnDef {
    let mut definition = ColumnDef::new(column);
    if backend == DbBackend::MySql {
        definition.string_len(length);
    } else {
        definition.text();
    }
    definition.null().take()
}

fn flag(column: &'static str) -> ColumnDef {
    ColumnDef::new(column)
        .boolean()
        .not_null()
        .default(false)
        .take()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        // Entries saved before this migration are not known to come from the default branch.
        manager
            .alter_table(
                Table::alter()
                    .table("cache_entries")
                    .add_column(flag("savedFromDefaultBranch"))
                    .take(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table("w3_policies")
                    .add_column(text_null(backend, "shareAcrossRepos", 16))
                    .take(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table("w3_events")
                    .add_column(text_null(backend, "sourceRepoId", 255))
                    .take(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table("w3_events")
                    .add_column(flag("orgShared"))
                    .take(),
            )
            .await?;
        // The org lookup filters by owner and version, newest first.
        manager
            .create_index(
                Index::create()
                    .name("idx_cache_entries_ownerId_version")
                    .table("cache_entries")
                    .col("ownerId")
                    .col("version")
                    .take(),
            )
            .await
    }
}
