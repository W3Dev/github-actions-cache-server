//! Turbo retention limits of policies: the owner's byte cap and the idle lifetimes.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::big_integer_null;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0009_turbo_policies"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in ["turboMaxBytes", "turboIdleTtlDays", "turboUntrustedTtlDays"] {
            manager
                .alter_table(
                    Table::alter()
                        .table("w3_policies")
                        .add_column(big_integer_null(column))
                        .take(),
                )
                .await?;
        }
        Ok(())
    }
}
