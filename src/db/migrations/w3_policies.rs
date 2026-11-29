//! The fork's retention policies, one row per owner/repository they apply to.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, big_integer_null};

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0002_policies"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // `policyKey` is derived from the owner and repository (empty for the global default),
        // because a unique index over nullable columns would admit duplicates.
        let text = |column: &'static str, length: u32| {
            let mut definition = ColumnDef::new(column);
            if manager.get_database_backend() == sea_orm::DbBackend::MySql {
                definition.string_len(length);
            } else {
                definition.text();
            }
            definition
        };
        manager
            .create_table(
                Table::create()
                    .table("w3_policies")
                    .col(text("policyKey", 300).not_null().primary_key())
                    .col(text("ownerId", 64).null())
                    .col(text("repoId", 200).null())
                    .col(big_integer_null("maxBytes"))
                    .col(big_integer_null("keepNewestPerVersion"))
                    .col(big_integer_null("prScopeTtlHours"))
                    .col(big_integer_null("idleTtlDays"))
                    .col(big_integer("updatedAt"))
                    .take(),
            )
            .await
    }
}
