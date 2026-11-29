//! Readiness: can the server do its job right now, as opposed to merely be running.

use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use sea_orm::{ConnectionTrait as _, Statement};

use crate::error::{Failure, Result};
use crate::routes::AppState;
use crate::storage::{Adapter, UploadKind};

/// Everything the probe does must finish within this.
const DEADLINE: Duration = Duration::from_secs(1);
const PROBE: &[u8] = b"w3-ready";

/// Reads a row from the database, then writes an object to storage, reads it back and deletes
/// it. The database read goes through the read pool, so a SQLite writer queue behind uploads
/// does not by itself make the server unready; the storage probe exercises writing.
async fn probe(state: &AppState) -> Result<()> {
    let db = &state.storage.db.reads;
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT 1",
    ))
    .await?;
    probe_storage(&state.storage.adapter).await
}

async fn probe_storage(adapter: &Adapter) -> Result<()> {
    let folder = format!("w3-ready-{}", uuid::Uuid::new_v4());
    let name = format!("{folder}/probe");
    let outcome = async {
        let body = stream::once(std::future::ready(Ok(axum::body::Bytes::from_static(
            PROBE,
        ))))
        .boxed();
        adapter
            .upload_stream(
                &name,
                body,
                UploadKind::Part {
                    length: u64::try_from(PROBE.len()).ok(),
                },
            )
            .await?;
        let read = adapter
            .download_stream(&name, None)
            .await
            .map_err(|error| Failure::msg(error.to_string()))?
            .stream
            .map_ok(|chunk| chunk.to_vec())
            .try_concat()
            .await?;
        if read == PROBE {
            Ok(())
        } else {
            Err(Failure::msg(
                "storage returned different bytes than were written",
            ))
        }
    }
    .await;
    // Clean up even when the probe failed, but don't let that hide why it did.
    let deleted = adapter.delete_folder(&folder).await;
    outcome?;
    deleted.map(|_deleted| ())
}

/// `GET /health/ready`: 200 `ready` once the database answers and storage can write and read,
/// otherwise 503. `/health` only says the process is up.
pub(crate) async fn ready(State(state): State<AppState>) -> (StatusCode, &'static str) {
    match tokio::time::timeout(DEADLINE, probe(&state)).await {
        Ok(Ok(())) => (StatusCode::OK, "ready"),
        Ok(Err(error)) => {
            tracing::warn!(%error, "not ready");
            (StatusCode::SERVICE_UNAVAILABLE, "not ready")
        }
        Err(_elapsed) => {
            tracing::warn!("not ready: probe took over {DEADLINE:?}");
            (StatusCode::SERVICE_UNAVAILABLE, "not ready")
        }
    }
}
