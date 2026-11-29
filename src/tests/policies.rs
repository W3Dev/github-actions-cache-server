//! Retention policies, the lookup deadline and disk accounting.

use std::time::Duration;

use sea_orm::EntityTrait as _;
use serde_json::json;

use super::harness::{
    REPO_ID, SCOPE, TestServer, VERSION, eventually, find_location, insert_entry, insert_location,
    put, unmerged_location,
};
use crate::cleanup::Task;
use crate::db::{
    CacheEntry, StorageLocation, cache_entries, merge_leases, now_ms, storage_locations,
    storage_reader_leases, uploads,
};

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;
const OWNER: &str = "174719341";

fn management() -> [(&'static str, &'static str); 1] {
    [("MANAGEMENT_API_KEY", "secret")]
}

async fn put_policies(server: &TestServer, body: &serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .put(format!("{}/management-api/policies", server.url))
        .header("x-api-key", "secret")
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn get_policies(server: &TestServer) -> serde_json::Value {
    reqwest::Client::new()
        .get(format!("{}/management-api/policies", server.url))
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

struct Seed<'a> {
    key: &'a str,
    repo: &'a str,
    scope: &'a str,
    size: i64,
    /// How long ago it was last used.
    age_ms: i64,
}

impl<'a> Seed<'a> {
    fn new(key: &'a str, size: i64, age_ms: i64) -> Self {
        Self {
            key,
            repo: REPO_ID,
            scope: SCOPE,
            size,
            age_ms,
        }
    }
}

/// An entry of `owner` with a stored folder; returns its location.
async fn seed(server: &TestServer, owner: Option<&str>, seed: &Seed<'_>) -> StorageLocation {
    let folder = uuid::Uuid::new_v4().to_string();
    put(server.adapter(), &format!("{folder}/parts/0"), b"x").await;
    let mut location = unmerged_location(&folder);
    location.size_bytes = Some(seed.size);
    insert_location(server.db(), &location).await;
    insert_entry(
        server.db(),
        &CacheEntry {
            id: uuid::Uuid::new_v4().to_string(),
            key: seed.key.to_owned(),
            version: VERSION.to_owned(),
            scope: seed.scope.to_owned(),
            repo_id: seed.repo.to_owned(),
            updated_at: now_ms().saturating_sub(seed.age_ms),
            location_id: location.id.clone(),
            owner_id: owner.map(str::to_owned),
            saved_from_default_branch: false,
        },
    )
    .await;
    location
}

async fn exists(server: &TestServer, location: &StorageLocation) -> bool {
    find_location(server.db(), &location.id).await.is_some()
}

async fn run_policies(server: &TestServer) -> crate::cleanup::CleanupSummary {
    server
        .state
        .cleanup
        .run(Task::Policies)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn policies_are_stored_and_validated() {
    let server = TestServer::with(&management()).await;
    assert_eq!(
        get_policies(&server).await,
        json!({ "items": [] }),
        "none yet"
    );

    let body = json!({ "items": [
        { "ownerId": null, "repoId": null, "idleTtlDays": 30 },
        { "ownerId": OWNER, "repoId": null, "maxBytes": 1000, "keepNewestPerVersion": 3 },
        { "ownerId": 174_719_341, "repoId": 55, "prScopeTtlHours": 24 },
    ]});
    let stored = put_policies(&server, &body).await;
    assert_eq!(stored.status(), 200, "accepted");
    let listed = get_policies(&server).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 3, "all stored");
    let pair = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["repoId"] == "55")
        .unwrap();
    assert_eq!(pair["ownerId"], OWNER, "numeric ids become text");
    assert_eq!(pair["prScopeTtlHours"], 24, "limit");
    assert_eq!(pair["maxBytes"], json!(null), "unset limits are null");

    let replaced = put_policies(&server, &json!({ "items": [{ "idleTtlDays": 5 }] })).await;
    assert_eq!(replaced.status(), 200, "replaces the list");
    assert_eq!(
        get_policies(&server).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "only the new list remains"
    );

    for (bad, why) in [
        (
            json!({ "items": [{ "idleTtlDays": 1 }, { "idleTtlDays": 2 }] }),
            "the same policy twice",
        ),
        (json!({ "items": [{ "maxBytes": 0 }] }), "zero limit"),
        (
            json!({ "items": [{ "ownerId": "abc" }] }),
            "non-numeric owner",
        ),
        (json!({ "items": [{ "repoId": "" }] }), "empty repo"),
        (json!({ "nope": [] }), "wrong shape"),
    ] {
        assert_eq!(put_policies(&server, &bad).await.status(), 400, "{why}");
    }
    assert_eq!(
        get_policies(&server).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "a refused update changes nothing"
    );
    let unauthenticated = reqwest::get(format!("{}/management-api/policies", server.url))
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), 401, "needs the management key");
}

#[tokio::test]
async fn age_and_count_policies_delete_through_the_storage_guards() {
    let server = TestServer::with(&management()).await;
    let stale = seed(&server, Some(OWNER), &Seed::new("stale", 10, 8 * DAY_MS)).await;
    let fresh = seed(&server, Some(OWNER), &Seed::new("fresh", 10, DAY_MS)).await;
    let pr_old = seed(
        &server,
        Some(OWNER),
        &Seed {
            scope: "refs/pull/9/merge",
            ..Seed::new("pr-old", 10, 30 * HOUR_MS)
        },
    )
    .await;
    let pr_new = seed(
        &server,
        Some(OWNER),
        &Seed {
            scope: "refs/pull/9/merge",
            ..Seed::new("pr-new", 10, HOUR_MS)
        },
    )
    .await;
    let other_repo = seed(
        &server,
        None,
        &Seed {
            repo: "999",
            ..Seed::new("legacy", 10, 20 * DAY_MS)
        },
    )
    .await;
    // Pinned by a reader.
    let pinned = seed(&server, Some(OWNER), &Seed::new("pinned", 10, 9 * DAY_MS)).await;
    storage_reader_leases::Entity::insert(storage_reader_leases::ActiveModel {
        id: sea_orm::ActiveValue::Set("lease".to_owned()),
        storage_location_id: sea_orm::ActiveValue::Set(pinned.id.clone()),
        scope: sea_orm::ActiveValue::Set(crate::db::ReaderLeaseScope::Storage),
        expires_at: sea_orm::ActiveValue::Set(now_ms() + HOUR_MS),
    })
    .exec_without_returning(&server.db().pool)
    .await
    .unwrap();

    assert_eq!(
        put_policies(
            &server,
            &json!({ "items": [
                { "idleTtlDays": 7, "prScopeTtlHours": 24 },
                { "repoId": "999", "idleTtlDays": 60 },
            ]}),
        )
        .await
        .status(),
        200
    );
    let summary = run_policies(&server).await;
    assert_eq!(
        summary.policy_deleted_entries, 2,
        "stale and the old PR entry"
    );
    assert_eq!(summary.failures, 0, "no failures");
    assert!(!exists(&server, &stale).await, "idle for over 7 days");
    assert!(!exists(&server, &pr_old).await, "PR scope past its TTL");
    assert!(exists(&server, &fresh).await, "recently used");
    assert!(exists(&server, &pr_new).await, "recent PR entry");
    assert!(
        exists(&server, &other_repo).await,
        "a repository policy overrides the global one"
    );
    assert!(
        exists(&server, &pinned).await,
        "a location with an active reader lease is skipped"
    );
    assert!(
        server
            .adapter()
            .list_folder(&format!("{}/parts", stale.folder_name))
            .await
            .unwrap()
            .is_empty(),
        "the data is deleted too"
    );
    assert_eq!(
        cache_entries::Entity::find()
            .all(&server.db().pool)
            .await
            .unwrap()
            .len(),
        4,
        "entries follow their locations"
    );

    storage_reader_leases::Entity::delete_many()
        .exec(&server.db().pool)
        .await
        .unwrap();
    run_policies(&server).await;
    assert!(
        !exists(&server, &pinned).await,
        "deleted by the next run once the reader is gone"
    );
}

#[tokio::test]
async fn keep_newest_and_size_caps_evict_least_recently_used() {
    let server = TestServer::with(&management()).await;
    let mut kept = Vec::new();
    for (index, key) in ["n-abcdef01", "n-abcdef02", "n-abcdef03", "n-abcdef04"]
        .into_iter()
        .enumerate()
    {
        let age = i64::try_from(index).unwrap().saturating_add(1) * HOUR_MS;
        kept.push(seed(&server, Some(OWNER), &Seed::new(key, 10, age)).await);
    }
    put_policies(
        &server,
        &json!({ "items": [{ "keepNewestPerVersion": 3 }] }),
    )
    .await;
    run_policies(&server).await;
    assert!(exists(&server, &kept[2]).await, "third newest stays");
    assert!(!exists(&server, &kept[3]).await, "the oldest beyond N goes");

    // Caps: repo 123 holds 3 x 10 now; cap 15 evicts down to 13 (90%), i.e. the two oldest.
    put_policies(
        &server,
        &json!({ "items": [{ "repoId": REPO_ID, "maxBytes": 15 }] }),
    )
    .await;
    run_policies(&server).await;
    assert!(exists(&server, &kept[0]).await, "most recently used stays");
    assert!(!exists(&server, &kept[1]).await, "evicted by the repo cap");
    assert!(!exists(&server, &kept[2]).await, "evicted by the repo cap");

    // Owner cap spans repositories.
    let a = seed(
        &server,
        Some("55"),
        &Seed {
            repo: "1",
            ..Seed::new("a", 40, 3 * HOUR_MS)
        },
    )
    .await;
    let b = seed(
        &server,
        Some("55"),
        &Seed {
            repo: "2",
            ..Seed::new("b", 40, HOUR_MS)
        },
    )
    .await;
    put_policies(
        &server,
        &json!({ "items": [{ "ownerId": "55", "maxBytes": 60 }] }),
    )
    .await;
    run_policies(&server).await;
    assert!(
        !exists(&server, &a).await,
        "owner over its cap loses its LRU"
    );
    assert!(exists(&server, &b).await, "and keeps the rest");
    assert!(
        exists(&server, &kept[0]).await,
        "other owners are untouched"
    );
}

#[tokio::test]
async fn policies_run_before_the_global_budget() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("CACHE_MAX_SIZE_BYTES", "100"),
    ])
    .await;
    let oldest = seed(&server, Some(OWNER), &Seed::new("o", 60, 8 * DAY_MS)).await;
    let middle = seed(&server, Some(OWNER), &Seed::new("m", 60, 2 * DAY_MS)).await;
    let newest = seed(&server, Some(OWNER), &Seed::new("n", 60, DAY_MS)).await;
    put_policies(&server, &json!({ "items": [{ "idleTtlDays": 7 }] })).await;
    let summary = run_policies(&server).await;
    assert_eq!(
        summary.policy_deleted_entries, 1,
        "the policy takes the idle one"
    );
    assert!(!exists(&server, &oldest).await, "policy");
    assert!(
        !exists(&server, &middle).await,
        "120 bytes exceed 100: budget eviction"
    );
    assert!(exists(&server, &newest).await, "the most recent survives");
}

#[tokio::test]
async fn disabled_cleanup_skips_policies() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("DISABLE_CLEANUP_JOBS", "true"),
    ])
    .await;
    let stale = seed(&server, None, &Seed::new("s", 1, 9 * DAY_MS)).await;
    put_policies(&server, &json!({ "items": [{ "idleTtlDays": 1 }] })).await;
    assert!(run_policies(&server).await.skipped, "skipped");
    assert!(exists(&server, &stale).await, "nothing deleted");
}

async fn table_counts(server: &TestServer) -> [usize; 5] {
    let db = &server.db().pool;
    [
        storage_reader_leases::Entity::find()
            .all(db)
            .await
            .unwrap()
            .len(),
        merge_leases::Entity::find().all(db).await.unwrap().len(),
        uploads::Entity::find().all(db).await.unwrap().len(),
        cache_entries::Entity::find().all(db).await.unwrap().len(),
        storage_locations::Entity::find()
            .all(db)
            .await
            .unwrap()
            .len(),
    ]
}

#[tokio::test]
async fn a_lookup_past_its_deadline_is_a_miss_that_leaves_no_state() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("LOOKUP_DEADLINE_MS", "300"),
    ])
    .await;
    let client =
        server.client_with(&json!({ "repository_owner_id": OWNER, "run_id": "1", "job_id": "2" }));
    client.save("slow", b"0123456789", 4).await;
    let location = storage_locations::Entity::find()
        .one(&server.db().pool)
        .await
        .unwrap()
        .unwrap();
    let before = table_counts(&server).await;

    *server.storage().lookup_delay.lock().unwrap() = Duration::from_secs(30);
    let started = std::time::Instant::now();
    assert!(
        client.restore("slow", &[]).await.is_none(),
        "answered as a miss"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "answered at the deadline, not after the lookup"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(
        table_counts(&server).await,
        before,
        "no lease, upload or row left behind"
    );
    let after = find_location(server.db(), &location.id).await.unwrap();
    assert_eq!(after, location, "the location is untouched");

    let page: serde_json::Value = reqwest::Client::new()
        .get(format!("{}/management-api/events", server.url))
        .header("x-api-key", "secret")
        .query(&[("kind", "lookup_timeout")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let [event] = &**page["items"].as_array().unwrap() else {
        panic!("one lookup_timeout event");
    };
    assert_eq!(event["key"], "slow", "key");
    assert_eq!(event["ownerId"], OWNER, "owner");
    assert_eq!(event["runId"], "1", "run");
    assert!(event["durationMs"].as_i64().unwrap() >= 250, "duration");

    *server.storage().lookup_delay.lock().unwrap() = Duration::ZERO;
    let (key, data) = client
        .restore("slow", &[])
        .await
        .expect("hit once fast again");
    assert_eq!(
        (key.as_str(), data.as_slice()),
        ("slow", &b"0123456789"[..]),
        "intact"
    );
}

#[tokio::test]
async fn lookups_within_the_deadline_and_without_one_are_unaffected() {
    let within = TestServer::with(&[("LOOKUP_DEADLINE_MS", "5000")]).await;
    let client = within.client();
    client.save("k", b"abc", 2).await;
    assert!(client.restore("k", &[]).await.is_some(), "fast lookup hits");

    let off = TestServer::start().await;
    assert!(off.state.w3.lookup_deadline.is_none(), "off by default");
    let off_client = off.client();
    off_client.save("k", b"abc", 2).await;
    *off.storage().lookup_delay.lock().unwrap() = Duration::from_millis(600);
    assert!(
        client.restore("k", &[]).await.is_some(),
        "slow lookup still hits"
    );
}

/// Bytes stored under a location's folder, parts and merged object together.
async fn physical_bytes(server: &TestServer, folder: &str) -> u64 {
    server
        .adapter()
        .list_storage_folders()
        .await
        .unwrap()
        .into_iter()
        .find(|stored| stored.folder_name == folder)
        .map_or(0, |stored| stored.bytes)
}

#[tokio::test]
async fn size_accounting_counts_the_payload_once_while_parts_linger() {
    let server = TestServer::start().await;
    let client = server.client();
    let payload = b"0123456789abcdefghijklmno";
    let payload_bytes = u64::try_from(payload.len()).unwrap();
    client.save("acct", payload, 10).await;
    let location = storage_locations::Entity::find()
        .one(&server.db().pool)
        .await
        .unwrap()
        .unwrap();
    let size = i64::try_from(payload.len()).unwrap();
    assert_eq!(
        location.size_bytes,
        Some(size),
        "recorded from the uploaded parts"
    );
    assert_eq!(location.part_count, 3, "three parts");
    assert_eq!(
        physical_bytes(&server, &location.folder_name).await,
        payload_bytes,
        "before a merge only the parts exist"
    );

    assert!(
        client.restore("acct", &[]).await.is_some(),
        "restore merges"
    );
    server.storage().wait_for_ongoing_merges().await;
    eventually(|| async {
        find_location(server.db(), &location.id)
            .await
            .unwrap()
            .merged_at
            .is_some()
    })
    .await;
    let merged = find_location(server.db(), &location.id).await.unwrap();
    assert_eq!(
        merged.size_bytes,
        Some(size),
        "a merge does not change the recorded size"
    );
    assert_eq!(
        server.db().stored_bytes().await.unwrap(),
        size,
        "accounted once although the parts and the merged object coexist"
    );
    assert_eq!(
        physical_bytes(&server, &location.folder_name).await,
        2 * payload_bytes,
        "on disk the payload is twice there until the parts are cleaned up"
    );

    eventually(|| async {
        server
            .state
            .cleanup
            .run(Task::Parts)
            .await
            .unwrap()
            .unwrap();
        physical_bytes(&server, &location.folder_name).await == payload_bytes
    })
    .await;
    let cleaned = find_location(server.db(), &location.id).await.unwrap();
    assert!(cleaned.parts_deleted_at.is_some(), "parts marked deleted");
    assert_eq!(
        cleaned.size_bytes,
        Some(size),
        "recorded size equals the bytes on disk"
    );
    assert_eq!(
        server.db().stored_bytes().await.unwrap(),
        size,
        "total unchanged"
    );
}

async fn audit_rows(server: &TestServer) -> Vec<serde_json::Value> {
    let page: serde_json::Value = reqwest::Client::new()
        .get(format!("{}/management-api/audit", server.url))
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    page["items"].as_array().unwrap().clone()
}

#[tokio::test]
async fn configuration_changes_and_policy_evictions_are_audited() {
    let server = TestServer::with(&management()).await;
    let http = reqwest::Client::new();
    let put = |path: &str, body: serde_json::Value| {
        http.put(format!("{}/management-api/{path}", server.url))
            .header("x-api-key", "secret")
            .header("x-actor", "dashboard")
            .json(&body)
            .send()
    };
    assert_eq!(
        put("allowed-owners", json!({ "ownerIds": [OWNER] }))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        put("policies", json!({ "items": [{ "idleTtlDays": 7 }] }))
            .await
            .unwrap()
            .status(),
        200
    );
    let old = seed(&server, Some(OWNER), &Seed::new("old", 10, 8 * DAY_MS)).await;
    let fresh = seed(&server, Some(OWNER), &Seed::new("fresh", 10, DAY_MS)).await;
    run_policies(&server).await;
    assert!(!exists(&server, &old).await, "evicted");
    assert!(exists(&server, &fresh).await, "kept");

    let rows = audit_rows(&server).await;
    let actions: Vec<_> = rows
        .iter()
        .map(|row| row["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        ["policy_eviction", "put_policies", "put_allowed_owners"],
        "newest first"
    );
    assert_eq!(rows[0]["actor"], "cleanup", "the eviction summary");
    assert_eq!(rows[0]["deletedEntries"], 1, "one entry");
    assert_eq!(rows[0]["deletedBytes"], 10, "its bytes");
    assert_eq!(rows[0]["filter"]["byReason"]["Idle"], 1, "and why");
    assert_eq!(rows[1]["actor"], "dashboard", "the caller is named");
    assert_eq!(rows[1]["filter"]["items"][0]["idleTtlDays"], 7, "new list");
    assert_eq!(rows[2]["filter"]["ownerIds"][0], OWNER, "new owners");
}

#[tokio::test]
async fn an_overlong_delete_filter_is_refused() {
    let server = TestServer::with(&management()).await;
    let response = reqwest::Client::new()
        .delete(format!("{}/management-api/cache-entries", server.url))
        .header("x-api-key", "secret")
        .json(&json!({ "keyPrefix": "k".repeat(513) }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "refused, not recorded cut short");
    assert!(audit_rows(&server).await.is_empty(), "nothing was deleted");
}
