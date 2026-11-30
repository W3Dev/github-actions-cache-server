//! An index for the default order of the cache entry listing (`updatedAt`, newest first).

use sea_orm_migration::prelude::*;

pub(super) struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &'static str {
        "w3_m0007_entry_order"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        elided_lifetimes_in_paths,
        reason = "`async_trait` rejects the trait's elided lifetime spelled out"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Without a repository or owner filter the listing orders the whole table; this lets a page
        // read only its rows.
        manager
            .create_index(
                Index::create()
                    .name("idx_cache_entries_updatedAt")
                    .table("cache_entries")
                    .col("updatedAt")
                    .take(),
            )
            .await
    }
}
