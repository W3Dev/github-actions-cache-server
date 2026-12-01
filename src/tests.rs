//! Tests against live servers over the backend selected by `TEST_DB_DRIVER` (sqlite, postgres,
//! mysql) and `TEST_STORAGE_DRIVER` (filesystem, s3, gcs, azblob).

mod artifacts;
mod cache_protocol;
mod cleanup;
mod downloads;
mod events;
pub(crate) mod harness;
mod management;
mod org_sharing;
mod passthrough;
mod policies;
mod reservations;
mod storage_backends;
mod tenancy;
mod turbo;
mod usage;
