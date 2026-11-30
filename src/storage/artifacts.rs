//! Self-hosted artifacts reuse the cache's block uploads and its folders of Parts; the pieces
//! that differ from a cache entry are here. An artifact is never merged and never evicted for
//! capacity, so it has no storage location or lease: its row in `w3_artifacts` names the folder.

use std::io;

use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use sea_orm::{EntityTrait as _, QueryFilter as _};

use super::{ByteStream, EntryIdentity, Storage, part_object};
use crate::db::{Upload, uploads};
use crate::error::Result;

/// An upload whose Parts all arrived, ready to become an artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FinishedUpload {
    pub(crate) upload: Upload,
    pub(crate) part_count: i32,
    pub(crate) size_bytes: i64,
}

/// Checks the upload reserved under `identity` and reports its Parts; `None` when there is no
/// such upload. An incomplete upload is abandoned and reported as a failure. The upload row
/// stays until the caller commits the artifact.
pub(crate) async fn finish_upload(
    storage: &Storage,
    identity: &EntryIdentity,
) -> Result<Option<FinishedUpload>> {
    let upload = uploads::Entity::find()
        .filter(
            uploads::COLUMN
                .reservation_hash
                .eq(identity.reservation_hash()),
        )
        .one(&storage.db.reads)
        .await?;
    let Some(upload) = upload else {
        return Ok(None);
    };
    let (part_count, size_bytes) = storage.verified_parts(&upload).await?;
    Ok(Some(FinishedUpload {
        upload,
        part_count,
        size_bytes,
    }))
}

/// Discards an upload that cannot become an artifact, with its Parts.
pub(crate) async fn discard_upload(storage: &Storage, upload: &Upload, reason: &str) {
    drop(storage.abandon_upload(upload, reason.to_owned()).await);
}

/// The bytes of an artifact: its Parts in order.
pub(crate) fn artifact_stream(storage: &Storage, folder_name: &str, part_count: i32) -> ByteStream {
    let adapter = std::sync::Arc::clone(&storage.adapter);
    let folder = folder_name.to_owned();
    stream::iter(0..part_count)
        .then(move |index| {
            let adapter = std::sync::Arc::clone(&adapter);
            let name = part_object(&folder, index);
            async move {
                adapter
                    .download_stream(&name, None)
                    .await
                    .map(|download| download.stream)
                    .map_err(io::Error::other)
            }
        })
        .try_flatten()
        .boxed()
}

/// Deletes an artifact's folder. A failure leaves it to the orphaned storage cleanup.
pub(crate) async fn delete_artifact_folder(storage: &Storage, folder_name: &str) {
    if let Err(error) = storage.adapter.delete_folder(folder_name).await {
        tracing::warn!(%error, folder_name, "failed to delete an artifact's storage");
    }
}
