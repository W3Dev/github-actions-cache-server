//! The fork's audit log of management deletions.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::big_integer;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0003_audit"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let text = |column: &'static str, length: u32| {
            let mut definition = ColumnDef::new(column);
            if manager.get_database_backend() == sea_orm::DbBackend::MySql {
                definition.string_len(length);
            } else {
                definition.text();
            }
            definition.not_null().take()
        };
        manager
            .create_table(
                Table::create()
                    .table("w3_audit")
                    .col(
                        ColumnDef::new("id")
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(big_integer("at"))
                    .col(text("actor", 200))
                    .col(text("action", 64))
                    .col(text("filter", 2000))
                    .col(big_integer("deletedEntries"))
                    .col(big_integer("deletedBytes"))
                    .take(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_w3_audit_at")
                    .table("w3_audit")
                    .col("at")
                    .take(),
            )
            .await
    }
}
