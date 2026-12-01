//! The token epoch of an owner that was removed from the stored list, so that listing it again
//! cannot make tokens revoked earlier valid.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::big_integer;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0010_turbo_epochs"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut owner = ColumnDef::new("ownerId");
        if manager.get_database_backend() == sea_orm::DbBackend::MySql {
            owner.string_len(64);
        } else {
            owner.text();
        }
        manager
            .create_table(
                Table::create()
                    .table("w3_turbo_epochs")
                    .col(owner.not_null().primary_key())
                    .col(big_integer("turboEpoch"))
                    .take(),
            )
            .await
    }
}
