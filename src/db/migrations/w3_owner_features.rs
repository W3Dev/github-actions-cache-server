//! Per-owner feature flags (cache and artifacts) and the artifact retention limit of policies.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::big_integer_null;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0005_owner_features"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Owners stored before this migration keep what they had: the cache, and no artifacts.
        manager
            .alter_table(
                Table::alter()
                    .table("w3_allowed_owners")
                    .add_column(ColumnDef::new("cache").boolean().not_null().default(true))
                    .take(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table("w3_allowed_owners")
                    .add_column(
                        ColumnDef::new("artifacts")
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .take(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table("w3_policies")
                    .add_column(big_integer_null("artifactRetentionDays"))
                    .take(),
            )
            .await
    }
}
