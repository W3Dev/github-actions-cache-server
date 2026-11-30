//! Self-hosted artifacts (GitHub Actions artifacts v4): what is stored, how it is scoped and when
//! it expires.
//!
//! An artifact belongs to the repository and workflow run that uploaded it, and its name is
//! unique within them; every lookup is by that triple, so a job can never name an artifact of
//! another run, repository or organization. The ids the artifact service speaks
//! (`workflow_run_backend_id`) are checked against the token before anything reaches this module.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sea_orm::ActiveValue::{NotSet, Set};
use sea_orm::{
    EntityTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _, TransactionTrait as _,
};
use sha2::{Digest as _, Sha256};

use super::entities::artifacts;
pub(crate) use super::entities::artifacts::Model as Artifact;
use crate::db::{Db, EntryIdentity, is_unique_violation, now_ms};
use crate::error::{Failure, Result};
use crate::storage::{FinishedUpload, Storage, delete_artifact_folder};

/// The only artifact version this server speaks.
pub(crate) const VERSION: i32 = 4;
/// Versions a `CreateArtifact` may announce: 4 (toolkit 2.x) and 7 (toolkit 6.x, `skipArchive`).
pub(crate) const SUPPORTED_REQUEST_VERSIONS: [i32; 2] = [4, 7];
/// Longest artifact name, in characters; the width of its column.
pub(crate) const MAX_NAME_CHARS: usize = 255;
/// Longest backend id, in characters.
pub(crate) const MAX_ID_CHARS: usize = 128;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// The scope uploads of artifacts reserve under; no git ref looks like it, so they never meet a
/// cache upload.
const UPLOAD_SCOPE: &str = "artifact";

/// SHA-256 of the repository, run and name: the artifact's unique key.
pub(crate) fn key_hash(repo_id: &str, run_backend_id: &str, name: &str) -> String {
    // Serializing an array of strings cannot fail.
    let json = serde_json::to_vec(&[repo_id, run_backend_id, name]).unwrap_or_default();
    format!("{:x}", Sha256::digest(json))
}

/// The reservation an artifact's upload holds, so that one upload per name and run is in flight
/// and the cache's block upload handlers can receive it.
pub(crate) fn upload_identity(
    owner_id: Option<&str>,
    repo_id: &str,
    run_backend_id: &str,
    name: &str,
) -> EntryIdentity {
    EntryIdentity {
        key: name.to_owned(),
        version: format!("artifact:{run_backend_id}"),
        scope: UPLOAD_SCOPE.to_owned(),
        repo_id: repo_id.to_owned(),
        owner_id: owner_id.map(str::to_owned),
        saved_from_default_branch: false,
    }
}

/// When an artifact expires: as it asked (`requested`, in milliseconds since the Unix epoch) but
/// at most `retention_days` after `now`, and after that long if it asked for nothing usable.
pub(crate) fn expires_at(requested: Option<i64>, now: i64, retention_days: i64) -> i64 {
    let cap = now.saturating_add(retention_days.saturating_mul(DAY_MS));
    requested
        .filter(|requested| *requested > now)
        .map_or(cap, |requested| requested.min(cap))
}

/// A random URL-safe secret.
fn download_id() -> Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| Failure::msg(format!("generating a download id: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// What a finalized upload becomes.
#[derive(Debug, Clone)]
pub(crate) struct NewArtifact {
    pub(crate) owner_id: Option<String>,
    pub(crate) repo_id: String,
    pub(crate) run_backend_id: String,
    pub(crate) job_backend_id: String,
    pub(crate) run_id: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) name: String,
    pub(crate) digest: Option<String>,
    pub(crate) expires_at: i64,
}

/// How [`commit`] ended.
#[derive(Debug)]
pub(crate) enum Committed {
    Created(Box<Artifact>),
    /// The run already has an artifact of this name.
    Duplicate,
}

/// Turns a finished upload into an artifact, atomically: the artifact row appears as the upload
/// row goes.
pub(crate) async fn commit(
    db: &Db,
    finished: &FinishedUpload,
    new: NewArtifact,
) -> Result<Committed> {
    let tx = db.pool.begin().await?;
    let inserted = artifacts::Entity::insert(artifacts::ActiveModel {
        id: NotSet,
        key_hash: Set(key_hash(&new.repo_id, &new.run_backend_id, &new.name)),
        owner_id: Set(new.owner_id),
        repo_id: Set(new.repo_id),
        run_backend_id: Set(new.run_backend_id),
        job_backend_id: Set(new.job_backend_id),
        run_id: Set(new.run_id),
        job_id: Set(new.job_id),
        name: Set(new.name),
        version: Set(VERSION),
        size_bytes: Set(finished.size_bytes),
        digest: Set(new.digest),
        folder_name: Set(finished.upload.folder_name.clone()),
        part_count: Set(finished.part_count),
        download_id: Set(download_id()?),
        created_at: Set(now_ms()),
        expires_at: Set(new.expires_at),
    })
    .exec_with_returning(&tx)
    .await;
    let artifact = match inserted {
        Ok(artifact) => artifact,
        Err(error) if is_unique_violation(&error) => return Ok(Committed::Duplicate),
        Err(error) => return Err(error.into()),
    };
    crate::db::uploads::Entity::delete_by_id(finished.upload.id)
        .exec(&tx)
        .await?;
    tx.commit().await?;
    Ok(Committed::Created(Box::new(artifact)))
}

/// The artifact `name` of a run of an owner's repository, expired or not. A repository has one
/// owner, so the owner is only a second lock on the same door.
pub(crate) async fn find(
    db: &Db,
    owner_id: &str,
    repo_id: &str,
    run_backend_id: &str,
    name: &str,
) -> Result<Option<Artifact>> {
    Ok(artifacts::Entity::find()
        .filter(
            artifacts::COLUMN
                .key_hash
                .eq(key_hash(repo_id, run_backend_id, name)),
        )
        .filter(artifacts::COLUMN.owner_id.eq(owner_id))
        .one(&db.pool)
        .await?)
}

/// The artifact a download URL names, unless it has expired.
pub(crate) async fn find_by_download_id(db: &Db, download_id: &str) -> Result<Option<Artifact>> {
    Ok(artifacts::Entity::find()
        .filter(artifacts::COLUMN.download_id.eq(download_id))
        .filter(artifacts::COLUMN.expires_at.gt(now_ms()))
        .one(&db.pool)
        .await?)
}

/// An artifact by id, unless it has expired.
pub(crate) async fn find_by_id(db: &Db, id: i64) -> Result<Option<Artifact>> {
    Ok(artifacts::Entity::find_by_id(id)
        .filter(artifacts::COLUMN.expires_at.gt(now_ms()))
        .one(&db.pool)
        .await?)
}

/// The unexpired artifacts of a run, oldest first, optionally by name or id.
pub(crate) async fn of_run(
    db: &Db,
    owner_id: &str,
    repo_id: &str,
    run_backend_id: &str,
    name: Option<&str>,
    id: Option<i64>,
) -> Result<Vec<Artifact>> {
    let mut query = artifacts::Entity::find()
        .filter(artifacts::COLUMN.owner_id.eq(owner_id))
        .filter(artifacts::COLUMN.repo_id.eq(repo_id))
        .filter(artifacts::COLUMN.run_backend_id.eq(run_backend_id))
        .filter(artifacts::COLUMN.expires_at.gt(now_ms()));
    if let Some(name) = name {
        query = query.filter(artifacts::COLUMN.name.eq(name));
    }
    if let Some(id) = id {
        query = query.filter(artifacts::COLUMN.id.eq(id));
    }
    Ok(query
        .order_by_asc(artifacts::COLUMN.id)
        .all(&db.pool)
        .await?)
}

/// Deletes an artifact and its data; false when someone else deleted it first.
pub(crate) async fn remove(storage: &Storage, artifact: &Artifact) -> Result<bool> {
    let deleted = artifacts::Entity::delete_by_id(artifact.id)
        .exec(&storage.db.pool)
        .await?
        .rows_affected;
    if deleted == 0 {
        return Ok(false);
    }
    delete_artifact_folder(storage, &artifact.folder_name).await;
    Ok(true)
}

/// What the expiry cleanup removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Expired {
    pub(crate) artifacts: u64,
    pub(crate) bytes: u64,
}

/// Deletes the artifacts that expired before `now`, a page at a time.
pub(crate) async fn expire(storage: &Storage, now: i64, page: u64) -> Result<Expired> {
    let mut expired = Expired::default();
    loop {
        let doomed = artifacts::Entity::find()
            .filter(artifacts::COLUMN.expires_at.lte(now))
            .order_by_asc(artifacts::COLUMN.id)
            .limit(page)
            .all(&storage.db.pool)
            .await?;
        for artifact in &doomed {
            if remove(storage, artifact).await? {
                expired.artifacts = expired.artifacts.saturating_add(1);
                expired.bytes = expired
                    .bytes
                    .saturating_add(u64::try_from(artifact.size_bytes).unwrap_or(0));
            }
        }
        if u64::try_from(doomed.len()).is_ok_and(|len| len < page) {
            return Ok(expired);
        }
    }
}

/// The storage folders of every artifact, which the orphaned storage cleanup must not delete.
pub(crate) async fn folders(db: &Db) -> Result<Vec<String>> {
    Ok(artifacts::Entity::find()
        .select_only()
        .column(artifacts::Column::FolderName)
        .into_tuple()
        .all(&db.pool)
        .await?)
}

/// The expiry of an upload-time `Timestamp`, an RFC 3339 string, in milliseconds.
pub(crate) fn parse_timestamp(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// A time in milliseconds as the RFC 3339 string a `Timestamp` has in JSON.
pub(crate) fn format_timestamp(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests;
