//! The fork's tenancy: an owner on cache entries and uploads, the owner allowlist and the event
//! log. Rows saved before carry no owner (`NULL`) until their entry is saved again.

use sea_orm::DbBackend;
use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, big_integer_null, string_len_null};

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0001_tenancy"
    }
}

fn index(
    name: &'static str,
    table: &'static str,
    columns: &[&'static str],
) -> IndexCreateStatement {
    let mut index = Index::create();
    index.name(name).table(table);
    for &column in columns {
        index.col(column);
    }
    index.take()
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

        // Nullable: existing rows have no owner, and replicas still on the previous version
        // insert without one during a rollout.
        for table in ["cache_entries", "uploads"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(table)
                        .add_column(string_len_null("ownerId", 64))
                        .take(),
                )
                .await?;
        }
        manager
            .create_index(index(
                "idx_cache_entries_ownerId",
                "cache_entries",
                &["ownerId"],
            ))
            .await?;

        manager
            .create_table(
                Table::create()
                    .table("w3_allowed_owners")
                    .col(string("ownerId", 64).primary_key())
                    .col(big_integer("addedAt"))
                    .take(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table("w3_events")
                    .col(
                        ColumnDef::new("id")
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(big_integer("at"))
                    .col(string("kind", 32))
                    .col(nullable("key", 512))
                    .col(nullable("version", 255))
                    .col(nullable("scope", 255))
                    .col(nullable("ownerId", 64))
                    .col(nullable("repoId", 255))
                    .col(nullable("runId", 64))
                    .col(nullable("jobId", 64))
                    .col(nullable("runnerId", 64))
                    .col(big_integer_null("bytes"))
                    .col(big_integer_null("durationMs"))
                    .take(),
            )
            .await?;
        for statement in [
            index("idx_w3_events_at", "w3_events", &["at"]),
            index("idx_w3_events_repoId_at", "w3_events", &["repoId", "at"]),
            index(
                "idx_w3_events_runId_jobId",
                "w3_events",
                &["runId", "jobId"],
            ),
        ] {
            manager.create_index(statement).await?;
        }
        Ok(())
    }
}
