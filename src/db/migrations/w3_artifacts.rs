//! Self-hosted artifacts: one row per finalized artifact.

use sea_orm::DbBackend;
use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, big_integer_null, integer};

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0006_artifacts"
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
        // The expiry an artifact's upload asked for, kept until the upload is finalized.
        manager
            .alter_table(
                Table::alter()
                    .table("uploads")
                    .add_column(big_integer_null("artifactExpiresAt"))
                    .take(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table("w3_artifacts")
                    .col(
                        ColumnDef::new("id")
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    // SHA-256 of the repository, run and name: unique where the columns
                    // themselves are too wide to index.
                    .col(string("keyHash", 64))
                    .col(nullable("ownerId", 64))
                    .col(string("repoId", 255))
                    // The ids the artifact service speaks, scoped by the token.
                    .col(string("runBackendId", 128))
                    .col(string("jobBackendId", 128))
                    // The numeric ids of the runtime token, as events and GitHub's UI know them.
                    .col(nullable("runId", 64))
                    .col(nullable("jobId", 64))
                    .col(string("name", 255))
                    .col(integer("version"))
                    .col(big_integer("sizeBytes"))
                    .col(nullable("digest", 128))
                    .col(string("folderName", 64))
                    .col(integer("partCount"))
                    .col(string("downloadId", 64))
                    .col(big_integer("createdAt"))
                    .col(big_integer("expiresAt"))
                    .take(),
            )
            .await?;
        for (name, table, columns, unique) in [
            (
                "uq_w3_artifacts_keyHash",
                "w3_artifacts",
                &["keyHash"][..],
                true,
            ),
            (
                "uq_w3_artifacts_downloadId",
                "w3_artifacts",
                &["downloadId"][..],
                true,
            ),
            (
                "idx_w3_artifacts_repoId_runId",
                "w3_artifacts",
                &["repoId", "runId"][..],
                false,
            ),
            (
                "idx_w3_artifacts_ownerId",
                "w3_artifacts",
                &["ownerId"][..],
                false,
            ),
            (
                "idx_w3_artifacts_expiresAt",
                "w3_artifacts",
                &["expiresAt"][..],
                false,
            ),
        ] {
            let mut index = Index::create();
            index.name(name).table(table);
            for &column in columns {
                index.col(column);
            }
            if unique {
                index.unique();
            }
            manager.create_index(index.take()).await?;
        }
        Ok(())
    }
}
