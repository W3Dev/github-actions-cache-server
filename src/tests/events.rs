//! The event log, its management endpoint and the readiness probe.

use std::time::Duration;

use sea_orm::ActiveValue::{NotSet, Set};
use sea_orm::EntityTrait as _;
use serde_json::json;

use super::harness::{SCOPE, TestServer, VERSION};
use crate::cleanup::Task;
use crate::db::now_ms;
use crate::w3::entities::events;
use crate::w3::{EventKind, EventRecorder, NewEvent};

const OWNER: &str = "174719341";

fn job(run: &str, job: &str) -> serde_json::Value {
    json!({
        "repository_owner_id": OWNER,
        "run_id": run,
        "job_id": job,
        "runner_id": 77,
    })
}

async fn events_of(server: &TestServer, query: &[(&str, &str)]) -> serde_json::Value {
    let response = reqwest::Client::new()
        .get(format!("{}/management-api/events", server.url))
        .header("x-api-key", "secret")
        .query(query)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "events are listed");
    response.json().await.unwrap()
}

fn kinds(page: &serde_json::Value) -> Vec<&str> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["kind"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn restores_and_saves_are_logged_with_the_jobs_identity() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    let client = server.client_with(&job("5001", "6001"));
    client.save("cache-main", b"0123456789", 4).await;
    assert!(client.restore("cache-main", &[]).await.is_some(), "hit");
    assert_eq!(
        client.restore("cache-new", &["cache-"]).await.unwrap().0,
        "cache-main",
        "a restore key matches by prefix"
    );
    assert!(client.restore("absent", &[]).await.is_none(), "miss");

    let page = events_of(&server, &[("runId", "5001")]).await;
    assert_eq!(
        kinds(&page),
        ["restore_miss", "restore_partial", "restore_hit", "save"],
        "newest first"
    );
    assert_eq!(page["nextCursor"], json!(null), "one page");
    let [miss, partial, hit, save] = &**page["items"].as_array().unwrap() else {
        panic!("four events");
    };
    for event in [miss, partial, hit, save] {
        assert_eq!(event["ownerId"], OWNER, "owner");
        assert_eq!(event["repoId"], "123", "repository");
        assert_eq!(event["runId"], "5001", "run");
        assert_eq!(event["jobId"], "6001", "job");
        assert_eq!(event["runnerId"], "77", "numeric claims become text");
        assert_eq!(event["version"], VERSION, "version");
        assert!(event["at"].as_i64().unwrap() > 0, "timestamp");
        assert!(event["durationMs"].as_i64().unwrap() >= 0, "duration");
    }
    assert_eq!(save["key"], "cache-main", "saved key");
    assert_eq!(save["bytes"], 10, "the size the server stored");
    assert_eq!(save["scope"], SCOPE, "saved scope");
    assert_eq!(hit["bytes"], 10, "restored size");
    assert_eq!(hit["key"], "cache-main", "restored key");
    assert_eq!(
        partial["key"], "cache-main",
        "a partial hit names the matched key"
    );
    assert_eq!(miss["key"], "absent", "a miss names the key asked for");
    assert_eq!(miss["bytes"], json!(null), "nothing restored");
}

#[tokio::test]
async fn refusals_are_logged() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("REQUIRE_OWNER_ALLOWLIST", "true"),
        ("ALLOWED_OWNER_IDS", OWNER),
    ])
    .await;
    let client = server.client_with(&job("1", "2"));
    client.save("taken", b"payload", 4).await;

    let reserved = client
        .twirp(
            "CreateCacheEntry",
            &json!({ "key": "taken", "version": VERSION }),
        )
        .await;
    assert_eq!(
        reserved.status(),
        200,
        "a re-save of a finalized entry is allowed"
    );
    let again = client
        .twirp(
            "CreateCacheEntry",
            &json!({ "key": "taken", "version": VERSION }),
        )
        .await;
    assert_eq!(again.status(), 409, "the open reservation conflicts");
    let unknown = client
        .twirp(
            "FinalizeCacheEntryUpload",
            &json!({ "key": "never-reserved", "version": VERSION, "size_bytes": "1" }),
        )
        .await;
    assert_eq!(unknown.status(), 404, "nothing to finalize");

    let outsider = server.client_with(&json!({
        "repository_owner_id": "42", "run_id": "9", "job_id": "10",
    }));
    assert_eq!(outsider.restore_status("k").await, 401, "owner refused");
    let garbage = server.client().with_token("not-a-token");
    assert_eq!(garbage.restore_status("k").await, 401, "garbage refused");

    let page = events_of(&server, &[("kind", "save_rejected")]).await;
    let rejected: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["key"].as_str().unwrap())
        .collect();
    assert_eq!(rejected, ["never-reserved", "taken"], "both refused saves");
    assert_eq!(
        page["items"][0]["scope"], SCOPE,
        "scope of the refused save"
    );

    let refusals = events_of(&server, &[("kind", "auth_rejected")]).await;
    let [owner] = &**refusals["items"].as_array().unwrap() else {
        panic!("one refusal: the anonymous one is not logged");
    };
    assert_eq!(owner["ownerId"], "42", "a verified token is attributed");
    assert_eq!(owner["runId"], "9", "to its run");
    assert_eq!(owner["repoId"], "123", "and repository");
}

#[tokio::test]
async fn events_filter_and_page() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    let first = server.client_with(&job("1", "10"));
    let second = server.client_with(&job("2", "20"));
    for index in 0..5 {
        first.restore(&format!("a{index}"), &[]).await;
    }
    second.restore("b", &[]).await;

    assert_eq!(
        events_of(&server, &[("runId", "2")]).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        events_of(&server, &[("jobId", "10")]).await["items"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        events_of(&server, &[("ownerId", "nobody")]).await["items"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "no such owner"
    );
    assert_eq!(
        events_of(&server, &[("repoId", "123"), ("kind", "restore_miss")]).await["items"]
            .as_array()
            .unwrap()
            .len(),
        6,
        "filters combine"
    );
    let future = (now_ms() + 60_000).to_string();
    assert!(
        events_of(&server, &[("since", future.as_str())]).await["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "since excludes older events"
    );

    // Pages of two, newest first, cover everything once.
    let mut keys = Vec::new();
    let mut cursor = None::<String>;
    loop {
        let mut query = vec![("limit", "2")];
        if let Some(cursor) = &cursor {
            query.push(("cursor", cursor.as_str()));
        }
        let page = events_of(&server, &query).await;
        keys.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["key"].as_str().unwrap().to_owned()),
        );
        cursor = page["nextCursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        keys,
        ["b", "a4", "a3", "a2", "a1", "a0"],
        "paging walks the log"
    );

    let capped = events_of(&server, &[("limit", "100000")]).await;
    assert_eq!(
        capped["items"].as_array().unwrap().len(),
        6,
        "an oversized limit is capped"
    );
    for bad in [
        ("kind", "nonsense"),
        ("cursor", "x"),
        ("since", "yesterday"),
    ] {
        let response = reqwest::Client::new()
            .get(format!("{}/management-api/events", server.url))
            .header("x-api-key", "secret")
            .query(&[bad])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{bad:?} is rejected");
    }
}

#[tokio::test]
async fn cleanup_prunes_events_past_their_retention() {
    let server = TestServer::with(&[("EVENTS_RETENTION_DAYS", "2")]).await;
    let day = 24 * 60 * 60 * 1000;
    let event = |at| events::ActiveModel {
        id: NotSet,
        at: Set(at),
        kind: Set("restore_miss".to_owned()),
        ..Default::default()
    };
    events::Entity::insert_many([
        event(now_ms() - 3 * day),
        event(now_ms() - day),
        event(now_ms()),
    ])
    .exec_without_returning(&server.db().pool)
    .await
    .unwrap();

    let summary = server
        .state
        .cleanup
        .run(Task::Events)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        summary.deleted_events, 1,
        "only the event past two days goes"
    );
    assert_eq!(
        events::Entity::find()
            .all(&server.db().pool)
            .await
            .unwrap()
            .len(),
        2,
        "the rest stays"
    );

    let forever = TestServer::with(&[("EVENTS_RETENTION_DAYS", "0")]).await;
    let skipped = forever
        .state
        .cleanup
        .run(Task::Events)
        .await
        .unwrap()
        .unwrap();
    assert!(skipped.skipped, "0 keeps events forever");
}

#[tokio::test]
async fn a_full_queue_drops_events_without_blocking() {
    // On the current-thread runtime the writer cannot run until the test yields, so exactly the
    // queue's capacity is accepted.
    let server = TestServer::start().await;
    let recorder = EventRecorder::spawn(server.db().clone(), 3);
    for _ in 0..50 {
        recorder.record(NewEvent::new(EventKind::RestoreMiss));
    }
    assert_eq!(recorder.dropped(), 47, "the overflow is counted");
    recorder.flush().await;
    assert_eq!(
        events::Entity::find()
            .all(&server.db().pool)
            .await
            .unwrap()
            .len(),
        3,
        "what was queued is written"
    );
}

#[tokio::test]
async fn events_are_written_in_the_background_within_the_flush_interval() {
    let server = TestServer::start().await;
    server
        .state
        .w3
        .events
        .record(NewEvent::new(EventKind::Save));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        events::Entity::find()
            .all(&server.db().pool)
            .await
            .unwrap()
            .len(),
        1,
        "written without a flush"
    );
}

#[tokio::test]
async fn is_ready_while_database_and_storage_work() {
    let server = TestServer::start().await;
    let ready = reqwest::get(format!("{}/health/ready", server.url))
        .await
        .unwrap();
    assert_eq!(ready.status(), 200, "ready");
    assert_eq!(ready.text().await.unwrap(), "ready", "body");
    let health = reqwest::get(format!("{}/health", server.url))
        .await
        .unwrap();
    assert_eq!(
        health.text().await.unwrap(),
        "healthy",
        "/health is unchanged"
    );
}

#[tokio::test]
async fn is_unready_when_storage_cannot_be_written() {
    if super::harness::storage_driver() != "filesystem" {
        return; // breaking object storage needs a service to take down
    }
    let server = TestServer::start().await;
    let root = std::path::PathBuf::from(server.var("STORAGE_FILESYSTEM_PATH").unwrap());
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::write(&root, b"not a directory").unwrap();
    let started = std::time::Instant::now();
    let response = reqwest::get(format!("{}/health/ready", server.url))
        .await
        .unwrap();
    assert_eq!(response.status(), 503, "storage is broken");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "answers within the deadline"
    );
    let health = reqwest::get(format!("{}/health", server.url))
        .await
        .unwrap();
    assert_eq!(health.status(), 200, "the process is still up");
}

#[tokio::test]
async fn readiness_is_probed_once_per_interval() {
    if super::harness::storage_driver() != "filesystem" {
        return; // breaking object storage needs a service to take down
    }
    let server = TestServer::start().await;
    let url = format!("{}/health/ready", server.url);
    assert_eq!(reqwest::get(&url).await.unwrap().status(), 200, "ready");
    let root = std::path::PathBuf::from(server.var("STORAGE_FILESYSTEM_PATH").unwrap());
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::write(&root, b"not a directory").unwrap();
    assert_eq!(
        reqwest::get(&url).await.unwrap().status(),
        200,
        "the answer just given is reused, not probed again"
    );
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert_eq!(
        reqwest::get(&url).await.unwrap().status(),
        503,
        "a later request probes again"
    );
}

#[tokio::test]
async fn repeated_refusals_of_a_job_are_logged_once() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("REQUIRE_OWNER_ALLOWLIST", "true"),
        ("ALLOWED_OWNER_IDS", OWNER),
    ])
    .await;
    let outsider = server.client_with(&json!({
        "repository_owner_id": "42", "run_id": "9", "job_id": "10",
    }));
    let anonymous = server.client().with_token("not-a-token");
    for _ in 0..5 {
        assert_eq!(outsider.restore_status("k").await, 401, "owner refused");
        assert_eq!(anonymous.restore_status("k").await, 401, "garbage refused");
    }
    server.state.w3.events.flush().await;
    let page = events_of(&server, &[("kind", "auth_rejected")]).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1, "one per job");
}

#[tokio::test]
async fn is_unready_when_the_database_is_gone() {
    let server = TestServer::start().await;
    server.db().reads.clone().close().await.unwrap();
    let response = reqwest::get(format!("{}/health/ready", server.url))
        .await
        .unwrap();
    assert_eq!(response.status(), 503, "the database does not answer");
}

#[tokio::test]
async fn pruning_in_chunks_deletes_every_old_event_and_only_those() {
    let server = TestServer::start().await;
    let rows = (0..25_i64).map(|index| events::ActiveModel {
        id: NotSet,
        at: Set(if index % 5 == 4 { 1_000 } else { index }),
        kind: Set("restore_miss".to_owned()),
        ..Default::default()
    });
    events::Entity::insert_many(rows)
        .exec_without_returning(&server.db().pool)
        .await
        .unwrap();
    // 20 of 25 rows are before the cutoff: seven statements of three rows or fewer.
    let deleted = crate::w3::events::prune_chunked(server.db(), 100, 3, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(deleted, 20, "every event before the cutoff");
    let left = events::Entity::find().all(&server.db().pool).await.unwrap();
    assert_eq!(left.len(), 5, "the recent ones stay");
    assert!(left.iter().all(|row| row.at == 1_000), "only those");
    let again = crate::w3::events::prune_chunked(server.db(), 100, 3, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(again, 0, "nothing is left to prune");
}
