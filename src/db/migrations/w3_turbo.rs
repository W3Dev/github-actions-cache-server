//! Turborepo remote cache: the owner's `turbo` flag and token epoch, and one row per artifact.

use sea_orm::DbBackend;
use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::big_integer;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0008_turbo"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        // Indexed columns need a length on MySQL; elsewhere `text` is as cheap as `varchar`.
        let string = |column: &'static str, length: u32| {
            let mut definition = ColumnDef::new(column);
            if backend == DbBackend::MySql {
                definition.string_len(length);
            } else {
                definition.text();
            }
            definition.not_null().take()
        };
        let nullable = |column: &'static str, length: u32| {
            let mut definition = string(column, length);
            definition.null().take()
        };
        // Off for every owner stored so far: turbo can change build results, so it is opt-in.
        manager
            .alter_table(
                Table::alter()
                    .table("w3_allowed_owners")
                    .add_column(ColumnDef::new("turbo").boolean().not_null().default(false))
                    .take(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table("w3_allowed_owners")
                    .add_column(
                        ColumnDef::new("turboEpoch")
                            .big_integer()
                            .not_null()
                            .default(0),
                    )
                    .take(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table("w3_turbo_artifacts")
                    .col(string("ownerId", 64))
                    .col(string("hash", 128))
                    .col(big_integer("sizeBytes"))
                    .col(big_integer("durationMs"))
                    .col(nullable("tag", 255))
                    .col(nullable("sha", 255))
                    .col(nullable("dirtyHash", 255))
                    .col(string("contentSha256", 64))
                    .col(nullable("repoId", 255))
                    .col(
                        ColumnDef::new("trusted")
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(big_integer("createdAt"))
                    .col(big_integer("lastAccessedAt"))
                    .primary_key(Index::create().col("ownerId").col("hash"))
                    .take(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_w3_turbo_artifacts_lastAccessedAt")
                    .table("w3_turbo_artifacts")
                    .col("lastAccessedAt")
                    .take(),
            )
            .await
    }
}
