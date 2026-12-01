//! The event log: what happened to each cache request, for diagnosing a job after the fact.
//!
//! Handlers never wait for the database. [`EventRecorder::record`] puts the event on a bounded
//! channel without blocking, and one writer task drains it in batches: up to
//! [`BATCH_ROWS`] rows or [`FLUSH_INTERVAL`], whichever comes first, in one `INSERT`. A cache
//! request therefore pays a few hundred nanoseconds, and a busy server one statement per batch
//! instead of one per request, which matters most on SQLite's single writer. When the database
//! cannot keep up, the queue fills and further events are dropped and counted rather than
//! slowing requests or growing memory; losing a log line is preferable to either. The cost is
//! that a crash loses up to one batch interval of events.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sea_orm::ActiveValue::{NotSet, Set};
use sea_orm::{EntityTrait as _, QueryFilter as _};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use utoipa::ToSchema;

use super::entities::events;
use crate::db::{Db, now_ms};

const BATCH_ROWS: usize = 200;
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
/// How long [`EventRecorder::flush`] waits for the writer.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EventKind {
    /// A restore found the exact primary key.
    RestoreHit,
    /// A restore found an entry under a restore key (a prefix match).
    RestorePartial,
    RestoreMiss,
    /// An upload was finalized into a cache entry.
    Save,
    /// A save was refused: no write scope, the entry is already reserved, or it is unknown.
    SaveRejected,
    /// A lookup exceeded its deadline and was answered as a miss.
    LookupTimeout,
    /// A request was refused for its token or its owner.
    AuthRejected,
    /// An artifact upload was finalized.
    ArtifactUpload,
    /// A download URL for an artifact was issued to a job.
    ArtifactDownload,
    /// A turbo artifact was served (`key` is its hash).
    TurboHit,
    TurboMiss,
    /// A turbo artifact was stored.
    TurboPut,
    /// A turbo request was refused; `scope` holds the reason: `bad_token`, `flag_off`, `epoch`,
    /// `read_only`, `over_limit` or `too_large`.
    TurboRejected,
}

impl EventKind {
    pub(crate) const ALL: [Self; 13] = [
        Self::RestoreHit,
        Self::RestorePartial,
        Self::RestoreMiss,
        Self::Save,
        Self::SaveRejected,
        Self::LookupTimeout,
        Self::AuthRejected,
        Self::ArtifactUpload,
        Self::ArtifactDownload,
        Self::TurboHit,
        Self::TurboMiss,
        Self::TurboPut,
        Self::TurboRejected,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::RestoreHit => "restore_hit",
            Self::RestorePartial => "restore_partial",
            Self::RestoreMiss => "restore_miss",
            Self::Save => "save",
            Self::SaveRejected => "save_rejected",
            Self::LookupTimeout => "lookup_timeout",
            Self::AuthRejected => "auth_rejected",
            Self::ArtifactUpload => "artifact_upload",
            Self::ArtifactDownload => "artifact_download",
            Self::TurboHit => "turbo_hit",
            Self::TurboMiss => "turbo_miss",
            Self::TurboPut => "turbo_put",
            Self::TurboRejected => "turbo_rejected",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

/// An event waiting to be written; `at` is taken when it is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewEvent {
    pub(crate) kind: EventKind,
    pub(crate) key: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) scope: Option<String>,
    pub(crate) owner_id: Option<String>,
    pub(crate) repo_id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) runner_id: Option<String>,
    pub(crate) bytes: Option<i64>,
    pub(crate) duration_ms: Option<i64>,
    /// The repository whose entry a cross-repository restore served.
    pub(crate) source_repo_id: Option<String>,
    /// The restore was served from another repository of the organization.
    pub(crate) org_shared: bool,
}

impl NewEvent {
    pub(crate) const fn new(kind: EventKind) -> Self {
        Self {
            kind,
            key: None,
            version: None,
            scope: None,
            owner_id: None,
            repo_id: None,
            run_id: None,
            job_id: None,
            runner_id: None,
            bytes: None,
            duration_ms: None,
            source_repo_id: None,
            org_shared: false,
        }
    }
}

/// `text` cut to at most `max` bytes at a character boundary, for the width of its column.
fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        text.truncate(end);
    }
    text
}

fn row(event: NewEvent, at: i64) -> events::ActiveModel {
    events::ActiveModel {
        id: NotSet,
        at: Set(at),
        kind: Set(event.kind.as_str().to_owned()),
        key: Set(event.key.map(|key| clip(key, 512))),
        version: Set(event.version.map(|version| clip(version, 255))),
        scope: Set(event.scope.map(|scope| clip(scope, 255))),
        owner_id: Set(event.owner_id),
        repo_id: Set(event.repo_id),
        run_id: Set(event.run_id),
        job_id: Set(event.job_id),
        runner_id: Set(event.runner_id),
        bytes: Set(event.bytes),
        duration_ms: Set(event.duration_ms),
        source_repo_id: Set(event.source_repo_id),
        org_shared: Set(event.org_shared),
    }
}

#[derive(Debug)]
enum Command {
    Event(Box<events::ActiveModel>),
    /// Writes everything queued before it, then answers.
    Flush(oneshot::Sender<()>),
}

/// Queues events for the writer task.
#[derive(Debug)]
pub(crate) struct EventRecorder {
    queue: mpsc::Sender<Command>,
    dropped: Arc<AtomicU64>,
}

impl EventRecorder {
    /// Starts the writer; it ends once the recorder is dropped, after writing what is queued.
    pub(crate) fn spawn(db: Db, capacity: usize) -> Self {
        let (queue, commands) = mpsc::channel(capacity);
        drop(tokio::spawn(write_batches(db, commands)));
        Self {
            queue,
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Queues an event; never waits and never fails. A full queue drops it.
    pub(crate) fn record(&self, event: NewEvent) {
        let queued = self
            .queue
            .try_send(Command::Event(Box::new(row(event, now_ms()))));
        if queued.is_err() {
            // Warn on the first drop and then once per thousand, not on every request.
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed);
            if dropped.is_multiple_of(1000) {
                tracing::warn!(
                    dropped = dropped.saturating_add(1),
                    "event queue is full; dropping events"
                );
            }
        }
    }

    /// Events dropped since startup because the queue was full.
    #[cfg(test)]
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Waits until everything recorded so far is written, or gives up after a few seconds.
    pub(crate) async fn flush(&self) {
        let (done, written) = oneshot::channel();
        let wait = async {
            if self.queue.send(Command::Flush(done)).await.is_ok() {
                drop(written.await);
            }
        };
        if tokio::time::timeout(FLUSH_TIMEOUT, wait).await.is_err() {
            tracing::warn!("timed out waiting for the event writer");
        }
    }
}

async fn write_batches(db: Db, mut commands: mpsc::Receiver<Command>) {
    let mut batch: Vec<events::ActiveModel> = Vec::with_capacity(BATCH_ROWS);
    let mut flush_at: Option<Instant> = None;
    loop {
        let received = match flush_at {
            Some(at) => match tokio::time::timeout_at(at, commands.recv()).await {
                Ok(received) => received,
                Err(_elapsed) => {
                    write(&db, &mut batch).await;
                    flush_at = None;
                    continue;
                }
            },
            None => commands.recv().await,
        };
        match received {
            None => {
                write(&db, &mut batch).await;
                return;
            }
            Some(Command::Event(event)) => {
                batch.push(*event);
                if batch.len() >= BATCH_ROWS {
                    write(&db, &mut batch).await;
                    flush_at = None;
                } else if flush_at.is_none() {
                    flush_at = Some(
                        Instant::now()
                            .checked_add(FLUSH_INTERVAL)
                            .unwrap_or_else(Instant::now),
                    );
                }
            }
            Some(Command::Flush(done)) => {
                write(&db, &mut batch).await;
                flush_at = None;
                done.send(()).unwrap_or_default();
            }
        }
    }
}

/// Writes and empties `batch`. A failed batch is dropped: events are best effort.
async fn write(db: &Db, batch: &mut Vec<events::ActiveModel>) {
    if batch.is_empty() {
        return;
    }
    let rows = std::mem::take(batch);
    let count = rows.len();
    if let Err(error) = events::Entity::insert_many(rows)
        .exec_without_returning(&db.pool)
        .await
    {
        tracing::warn!(%error, count, "dropping events the database refused");
    }
}

/// Rows one prune statement deletes; a backlog of millions would otherwise hold SQLite's single
/// writer (and a transaction's locks elsewhere) for the whole delete.
const PRUNE_CHUNK_ROWS: u64 = 5000;
/// Pause between prune statements, so the event writer and requests get the database.
const PRUNE_PAUSE: Duration = Duration::from_millis(20);

/// Deletes events recorded before `cutoff`, returning how many.
pub(crate) async fn prune(db: &Db, cutoff: i64) -> crate::error::Result<u64> {
    prune_chunked(db, cutoff, PRUNE_CHUNK_ROWS, PRUNE_PAUSE).await
}

/// [`prune`] with `chunk` rows per statement and `pause` between statements.
pub(crate) async fn prune_chunked(
    db: &Db,
    cutoff: i64,
    chunk: u64,
    pause: Duration,
) -> crate::error::Result<u64> {
    use sea_orm::{QueryOrder as _, QuerySelect as _};
    let mut deleted = 0_u64;
    loop {
        // The newest id of the oldest `chunk` ids: everything up to it is deleted in one go.
        let ids: Vec<i64> = events::Entity::find()
            .select_only()
            .column(events::Column::Id)
            .filter(events::COLUMN.at.lt(cutoff))
            .order_by_asc(events::COLUMN.id)
            .limit(chunk)
            .into_tuple()
            .all(&db.pool)
            .await?;
        let Some(&last) = ids.last() else {
            return Ok(deleted);
        };
        deleted = deleted.saturating_add(
            events::Entity::delete_many()
                .filter(events::COLUMN.at.lt(cutoff))
                .filter(events::COLUMN.id.lte(last))
                .exec(&db.pool)
                .await?
                .rows_affected,
        );
        if u64::try_from(ids.len()).is_ok_and(|len| len < chunk) {
            return Ok(deleted);
        }
        tokio::time::sleep(pause).await;
    }
}

/// Logs refusals of verified tokens at most once per job and minute, so a job retrying a
/// refused request in a loop cannot fill the table.
#[derive(Debug, Default)]
pub(crate) struct RejectionLog {
    seen: std::sync::Mutex<std::collections::HashMap<[Option<String>; 4], Instant>>,
}

const REJECTION_INTERVAL: Duration = Duration::from_secs(60);
/// Past this many distinct jobs within an interval, the memory is reset rather than grown.
const REJECTION_JOBS: usize = 10_000;

impl RejectionLog {
    pub(crate) fn record(&self, recorder: &EventRecorder, event: NewEvent) {
        let identity = [
            event.owner_id.clone(),
            event.repo_id.clone(),
            event.run_id.clone(),
            event.job_id.clone(),
        ];
        let now = Instant::now();
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.len() >= REJECTION_JOBS {
            seen.retain(|_, at| now.duration_since(*at) < REJECTION_INTERVAL);
            if seen.len() >= REJECTION_JOBS {
                return;
            }
        }
        if let Some(at) = seen.get(&identity)
            && now.duration_since(*at) < REJECTION_INTERVAL
        {
            return;
        }
        seen.insert(identity, now);
        drop(seen);
        recorder.record(event);
    }
}

#[cfg(test)]
mod tests;
