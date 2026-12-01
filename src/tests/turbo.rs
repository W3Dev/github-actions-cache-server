//! The Turborepo remote cache: protocol, tenancy, read-only tokens, revocation and switches.

use axum::http::Method;
use jsonwebtoken::{EncodingKey, Header};
use serde_json::json;

use super::harness::TestServer;

const OWNER: &str = "174719341";
const OTHER_OWNER: &str = "999";
const SECRET: &str = "0123456789abcdef0123456789abcdef-current";
const PREVIOUS: &str = "fedcba9876543210fedcba9876543210-previous";

fn token_with(secret: &str, owner: &str, mode: &str, epoch: i64, exp_in: i64) -> String {
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let exp = now.saturating_add(exp_in);
    jsonwebtoken::encode(
        &Header::default(),
        &json!({
            "iss": "zr-dashboard",
            "aud": "zr-turbo",
            "own": owner,
            "mode": mode,
            "ep": epoch,
            "exp": exp,
            "repo": "42",
        }),
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap()
}

fn token(owner: &str, mode: &str) -> String {
    token_with(SECRET, owner, mode, 0, 3600)
}

async fn manage(
    server: &TestServer,
    method: Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .request(method, format!("{}/management-api{path}", server.url))
        .header("x-api-key", "secret");
    if let Some(body) = body {
        request = request.json(&body);
    }
    request.send().await.unwrap()
}

async fn start(extra: &[(&str, &str)], owners: &serde_json::Value) -> TestServer {
    let mut vars = vec![
        ("MANAGEMENT_API_KEY", "secret"),
        ("TURBO_ENABLED", "true"),
        ("TURBO_TOKEN_SECRET", SECRET),
        ("TURBO_TOKEN_SECRET_PREVIOUS", PREVIOUS),
    ];
    vars.extend_from_slice(extra);
    let server = TestServer::with(&vars).await;
    let response = manage(
        &server,
        Method::PUT,
        "/allowed-owners",
        Some(json!({ "owners": owners })),
    )
    .await;
    assert_eq!(response.status(), 200, "owners are stored");
    server
}

async fn server() -> TestServer {
    start(
        &[],
        &json!([
            { "id": OWNER, "turbo": true },
            { "id": OTHER_OWNER, "turbo": true },
        ]),
    )
    .await
}

fn url(server: &TestServer, path: &str) -> String {
    format!("{}/v8{path}", server.url)
}

async fn put(server: &TestServer, token: &str, hash: &str, body: Vec<u8>) -> reqwest::Response {
    reqwest::Client::new()
        .put(url(server, &format!("/artifacts/{hash}")))
        .bearer_auth(token)
        .header("x-artifact-duration", "1234")
        .header("x-artifact-tag", "tag-1")
        .header("x-artifact-sha", "sha-1")
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn get(server: &TestServer, token: &str, hash: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(url(server, &format!("/artifacts/{hash}")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn an_artifact_is_stored_and_served_with_its_metadata() {
    let server = server().await;
    let rw = token(OWNER, "rw");
    let data: Vec<u8> = (0..100_000_u32)
        .map(|n| u8::try_from(n % 251).unwrap())
        .collect();
    assert_eq!(get(&server, &rw, "abc123").await.status(), 404, "miss");
    assert_eq!(
        put(&server, &rw, "abc123", data.clone()).await.status(),
        200
    );

    let response = get(&server, &rw, "abc123").await;
    assert_eq!(response.status(), 200, "hit");
    assert_eq!(response.headers()["x-artifact-duration"], "1234");
    assert_eq!(response.headers()["x-artifact-tag"], "tag-1");
    assert_eq!(response.bytes().await.unwrap().to_vec(), data, "same bytes");

    let hit = reqwest::Client::new()
        .head(url(&server, "/artifacts/abc123"))
        .bearer_auth(&rw)
        .send()
        .await
        .unwrap();
    assert_eq!(hit.status(), 200, "HEAD hit");
    assert_eq!(hit.headers()["content-length"], "100000");
    let miss = reqwest::Client::new()
        .head(url(&server, "/artifacts/nope"))
        .bearer_auth(&rw)
        .send()
        .await
        .unwrap();
    assert_eq!(miss.status(), 404, "HEAD miss");
}

#[tokio::test]
async fn a_read_only_token_reads_but_gets_403_on_put() {
    let server = server().await;
    assert_eq!(
        put(&server, &token(OWNER, "rw"), "h1", b"data".to_vec())
            .await
            .status(),
        200
    );
    let ro = token(OWNER, "ro");
    assert_eq!(get(&server, &ro, "h1").await.status(), 200, "ro reads");
    let refused = put(&server, &ro, "h2", b"x".to_vec()).await;
    assert_eq!(refused.status(), 403, "ro writes are refused");
    let body: serde_json::Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "forbidden", "a plain 403");
    assert_eq!(
        get(&server, &ro, "h2").await.status(),
        404,
        "nothing stored"
    );
}

#[tokio::test]
async fn owners_never_see_each_others_artifacts() {
    let server = server().await;
    assert_eq!(
        put(&server, &token(OWNER, "rw"), "shared", b"mine".to_vec())
            .await
            .status(),
        200
    );
    let other = token(OTHER_OWNER, "rw");
    assert_eq!(get(&server, &other, "shared").await.status(), 404, "miss");
    assert_eq!(
        put(&server, &other, "shared", b"theirs".to_vec())
            .await
            .status(),
        200
    );
    let mine = get(&server, &token(OWNER, "rw"), "shared").await;
    assert_eq!(mine.bytes().await.unwrap().as_ref(), b"mine", "unchanged");
    let theirs = get(&server, &other, "shared").await;
    assert_eq!(theirs.bytes().await.unwrap().as_ref(), b"theirs");
}

#[tokio::test]
async fn bad_tokens_are_401_and_a_disabled_owner_is_403_disabled() {
    let server = server().await;
    let client = reqwest::Client::new();
    let none = client
        .get(url(&server, "/artifacts/h"))
        .send()
        .await
        .unwrap();
    assert_eq!(none.status(), 401, "no token");
    for (name, bad) in [
        (
            "wrong key",
            token_with("x".repeat(40).as_str(), OWNER, "rw", 0, 3600),
        ),
        ("expired", token_with(SECRET, OWNER, "rw", 0, -3600)),
        ("garbage", "nonsense".to_owned()),
    ] {
        assert_eq!(get(&server, &bad, "h").await.status(), 401, "{name}");
    }
    // An owner that is not listed, and one listed with turbo off, both get the stop signal.
    let unlisted = get(&server, &token("12345", "rw"), "h").await;
    assert_eq!(unlisted.status(), 403, "unlisted");
    let body: serde_json::Value = unlisted.json().await.unwrap();
    assert_eq!(body["error"]["code"], "remote_caching_disabled");

    let off = start(&[], &json!([{ "id": OWNER, "cache": true }])).await;
    let response = put(&off, &token(OWNER, "rw"), "h", b"x".to_vec()).await;
    assert_eq!(response.status(), 403, "turbo flag off");
    let flag_off: serde_json::Value = response.json().await.unwrap();
    assert_eq!(flag_off["error"]["code"], "remote_caching_disabled");
}

#[tokio::test]
async fn the_previous_secret_verifies_until_it_is_removed() {
    let server = server().await;
    let old = token_with(PREVIOUS, OWNER, "rw", 0, 3600);
    assert_eq!(put(&server, &old, "h", b"x".to_vec()).await.status(), 200);
    assert_eq!(get(&server, &old, "h").await.status(), 200);
}

#[tokio::test]
async fn bumping_the_epoch_revokes_older_tokens() {
    let server = server().await;
    let before = token(OWNER, "rw");
    assert_eq!(
        put(&server, &before, "h", b"x".to_vec()).await.status(),
        200
    );
    let revoked = manage(
        &server,
        Method::POST,
        "/turbo/revoke",
        Some(json!({ "ownerId": OWNER })),
    )
    .await;
    assert_eq!(revoked.status(), 200);
    let body: serde_json::Value = revoked.json().await.unwrap();
    assert_eq!(body["turboEpoch"], 1);
    assert_eq!(get(&server, &before, "h").await.status(), 403, "old epoch");
    let after = token_with(SECRET, OWNER, "rw", 1, 3600);
    assert_eq!(get(&server, &after, "h").await.status(), 200, "new epoch");
    assert_eq!(
        get(&server, &token(OTHER_OWNER, "rw"), "h").await.status(),
        404,
        "other owners are untouched"
    );

    // Replacing the owners keeps the epoch, so it cannot un-revoke.
    let replaced = manage(
        &server,
        Method::PUT,
        "/allowed-owners",
        Some(json!({ "owners": [{ "id": OWNER, "turbo": true }] })),
    )
    .await;
    assert_eq!(replaced.status(), 200);
    let listed: serde_json::Value = replaced.json().await.unwrap();
    assert_eq!(listed["owners"][0]["turboEpoch"], 1);
    assert_eq!(
        get(&server, &before, "h").await.status(),
        403,
        "still revoked"
    );

    let unknown = manage(
        &server,
        Method::POST,
        "/turbo/revoke",
        Some(json!({ "ownerId": "31337" })),
    )
    .await;
    assert_eq!(unknown.status(), 404, "owner not stored");
}

#[tokio::test]
async fn batch_query_status_and_events_work() {
    let server = server().await;
    let rw = token(OWNER, "rw");
    assert_eq!(put(&server, &rw, "aaa", b"1".to_vec()).await.status(), 200);
    let client = reqwest::Client::new();

    let answer: serde_json::Value = client
        .post(url(&server, "/artifacts"))
        .bearer_auth(&rw)
        .json(&json!({ "hashes": ["aaa", "bbb", "../x"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answer["aaa"]["taskDurationMs"], 1234);
    assert_eq!(answer["aaa"]["sha"], "sha-1");
    assert!(answer["bbb"].is_null(), "miss is null");
    assert!(answer["../x"].is_null(), "invalid hash is a miss");
    let other: serde_json::Value = client
        .post(url(&server, "/artifacts"))
        .bearer_auth(token(OTHER_OWNER, "ro"))
        .json(&json!({ "hashes": ["aaa"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(other["aaa"].is_null(), "another owner's artifact is a miss");

    let status = client
        .get(url(&server, "/artifacts/status"))
        .bearer_auth(&rw)
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), 200);
    let body: serde_json::Value = status.json().await.unwrap();
    assert_eq!(body["status"], "enabled");

    let events = client
        .post(url(&server, "/artifacts/events"))
        .bearer_auth(&rw)
        .json(&json!([{ "sessionId": "s", "source": "REMOTE", "event": "HIT", "hash": "aaa" }]))
        .send()
        .await
        .unwrap();
    assert_eq!(events.status(), 200, "events are accepted");
    let anonymous = client
        .post(url(&server, "/artifacts/events"))
        .json(&json!([]))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
}

#[tokio::test]
async fn paths_that_are_not_hashes_never_touch_storage() {
    let server = server().await;
    let rw = token(OWNER, "rw");
    for hash in ["..%2Fother", "a.b", "a%2Fb"] {
        let response = put(&server, &rw, hash, b"x".to_vec()).await;
        assert_eq!(response.status(), 400, "{hash}");
        assert_eq!(get(&server, &rw, hash).await.status(), 404, "{hash}");
    }
}

#[tokio::test]
async fn an_artifact_over_the_limit_is_413_and_not_stored() {
    let server = start(
        &[("TURBO_MAX_ARTIFACT_BYTES", "1000")],
        &json!([{ "id": OWNER, "turbo": true }]),
    )
    .await;
    let rw = token(OWNER, "rw");
    assert_eq!(put(&server, &rw, "ok", vec![1; 1000]).await.status(), 200);
    assert_eq!(put(&server, &rw, "big", vec![1; 1001]).await.status(), 413);
    assert_eq!(get(&server, &rw, "big").await.status(), 404, "not stored");

    // Without a Content-Length the stream itself is counted.
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> = vec![Ok(vec![1; 600]), Ok(vec![1; 600])];
    let streamed = reqwest::Client::new()
        .put(url(&server, "/artifacts/chunked"))
        .bearer_auth(&rw)
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
            chunks,
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(streamed.status(), 413, "chunked body over the limit");
    assert_eq!(get(&server, &rw, "chunked").await.status(), 404);
}

#[tokio::test]
async fn the_surface_is_404_unless_turbo_is_enabled() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    let response = reqwest::Client::new()
        .get(url(&server, "/artifacts/status"))
        .bearer_auth(token(OWNER, "rw"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404, "off by default");
    let put = reqwest::Client::new()
        .put(url(&server, "/artifacts/h"))
        .bearer_auth(token(OWNER, "rw"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 404);
}

#[tokio::test]
async fn the_owner_turbo_flag_defaults_off_and_is_listed() {
    let server = start(
        &[],
        &json!([{ "id": OWNER }, { "id": OTHER_OWNER, "turbo": true }]),
    )
    .await;
    let response = manage(&server, Method::GET, "/allowed-owners", None).await;
    let body: serde_json::Value = response.json().await.unwrap();
    let owners = body["owners"].as_array().unwrap();
    let flag = |id: &str| {
        owners
            .iter()
            .find(|owner| owner["id"] == id)
            .map(|owner| owner["turbo"].clone())
    };
    assert_eq!(flag(OWNER), Some(json!(false)), "off unless asked for");
    assert_eq!(flag(OTHER_OWNER), Some(json!(true)));
    // The env allowlist grants the cache only.
    assert_eq!(
        get(&server, &token(OWNER, "rw"), "h").await.status(),
        403,
        "no turbo without the flag"
    );
}

#[tokio::test]
async fn orphan_cleanup_keeps_turbo_artifacts() {
    use crate::cleanup::{CleanupSummary, reconcile_orphaned_storage};
    let server = server().await;
    let rw = token(OWNER, "rw");
    assert_eq!(
        put(&server, &rw, "keep", b"data".to_vec()).await.status(),
        200
    );
    let mut summary = CleanupSummary::default();
    let mut failures = Vec::new();
    reconcile_orphaned_storage(
        server.storage(),
        std::time::Duration::ZERO,
        crate::db::now_ms() + 1000,
        &mut summary,
        &mut failures,
    )
    .await
    .unwrap();
    assert!(failures.is_empty());
    assert_eq!(get(&server, &rw, "keep").await.status(), 200, "still there");
}

// Quota, eviction, lifetimes, events, usage, purge and metrics.

use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use crate::w3::entities::turbo_artifacts as table;
use crate::w3::{policies, turbo_store};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

async fn set_policies(server: &TestServer, items: &serde_json::Value) {
    let response = manage(
        server,
        Method::PUT,
        "/policies",
        Some(json!({ "items": items })),
    )
    .await;
    assert_eq!(response.status(), 200, "policies are stored");
}

async fn exists(server: &TestServer, owner: &str, hash: &str) -> bool {
    get(server, &token(owner, "ro"), hash).await.status() == 200
}

async fn json_of(response: reqwest::Response) -> serde_json::Value {
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn bytes(length: usize) -> Vec<u8> {
    vec![7; length]
}

async fn pause() {
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
}

#[tokio::test]
async fn the_least_recently_used_artifacts_are_evicted_past_the_owner_cap() {
    let server = server().await;
    set_policies(
        &server,
        &json!([{ "ownerId": OWNER, "turboMaxBytes": 250 }]),
    )
    .await;
    let rw = token(OWNER, "rw");
    for hash in ["a1", "b2", "c3"] {
        assert_eq!(put(&server, &rw, hash, bytes(100)).await.status(), 200);
        pause().await;
    }
    assert!(!exists(&server, OWNER, "a1").await, "the oldest is evicted");
    assert!(exists(&server, OWNER, "b2").await);
    assert!(exists(&server, OWNER, "c3").await, "the new one stays");
    let left = table::Entity::find().all(&server.db().pool).await.unwrap();
    assert_eq!(left.len(), 2, "its row went with it");
}

#[tokio::test]
async fn one_owners_cap_never_evicts_another_owners_artifacts() {
    let server = server().await;
    set_policies(
        &server,
        &json!([{ "ownerId": OWNER, "turboMaxBytes": 150 }]),
    )
    .await;
    let other = token(OTHER_OWNER, "rw");
    assert_eq!(put(&server, &other, "o1", bytes(100)).await.status(), 200);
    pause().await;
    let rw = token(OWNER, "rw");
    for hash in ["a1", "b2"] {
        assert_eq!(put(&server, &rw, hash, bytes(100)).await.status(), 200);
        pause().await;
    }
    assert!(!exists(&server, OWNER, "a1").await, "over its own cap");
    assert!(exists(&server, OTHER_OWNER, "o1").await, "untouched");
}

#[tokio::test]
async fn the_global_budget_evicts_across_owners_oldest_first() {
    let server = start(
        &[("TURBO_MAX_BYTES", "250")],
        &json!([
            { "id": OWNER, "turbo": true },
            { "id": OTHER_OWNER, "turbo": true },
        ]),
    )
    .await;
    assert_eq!(
        put(&server, &token(OWNER, "rw"), "a1", bytes(100))
            .await
            .status(),
        200
    );
    pause().await;
    assert_eq!(
        put(&server, &token(OTHER_OWNER, "rw"), "o1", bytes(100))
            .await
            .status(),
        200
    );
    pause().await;
    assert_eq!(
        put(&server, &token(OTHER_OWNER, "rw"), "o2", bytes(100))
            .await
            .status(),
        200
    );
    assert!(!exists(&server, OWNER, "a1").await, "the oldest of all");
    assert!(exists(&server, OTHER_OWNER, "o1").await);
    assert!(exists(&server, OTHER_OWNER, "o2").await);
    let total = turbo_store::stored_bytes(server.db(), None).await.unwrap();
    assert_eq!(total, 200);
}

#[tokio::test]
async fn an_artifact_that_cannot_fit_is_403_over_limit_and_not_stored() {
    let server = server().await;
    set_policies(&server, &json!([{ "ownerId": OWNER, "turboMaxBytes": 50 }])).await;
    let rw = token(OWNER, "rw");
    // Announced by Content-Length.
    let response = put(&server, &rw, "big1", bytes(100)).await;
    assert_eq!(response.status(), 403);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "remote_caching_over_limit");
    // Streamed without a length.
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> = vec![Ok(bytes(40)), Ok(bytes(40))];
    let streamed = reqwest::Client::new()
        .put(url(&server, "/artifacts/big2"))
        .bearer_auth(&rw)
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
            chunks,
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(streamed.status(), 403, "also without a length");
    assert!(!exists(&server, OWNER, "big1").await);
    assert!(!exists(&server, OWNER, "big2").await);
    // Reading still works for an owner over its limit.
    assert_eq!(put(&server, &rw, "small", bytes(30)).await.status(), 200);
    assert!(exists(&server, OWNER, "small").await);
}

#[tokio::test]
async fn unread_artifacts_expire_sooner_when_untrusted() {
    let server = server().await;
    let trusted = token(OWNER, "rw");
    let untrusted = jwt_untrusted(OWNER);
    assert_eq!(put(&server, &trusted, "t1", bytes(10)).await.status(), 200);
    assert_eq!(
        put(&server, &untrusted, "u1", bytes(10)).await.status(),
        200
    );
    let rows = table::Entity::find().all(&server.db().pool).await.unwrap();
    for row in &rows {
        assert_eq!(row.trusted, row.hash == "t1", "the trust bit is recorded");
    }
    let age = |hash: &'static str, days: i64| {
        let pool = &server.db().pool;
        async move {
            table::Entity::update_many()
                .col_expr(
                    table::Column::LastAccessedAt,
                    (crate::db::now_ms() - days * DAY_MS).into(),
                )
                .filter(table::Column::Hash.eq(hash))
                .exec(pool)
                .await
                .unwrap();
        }
    };
    // Four days unread: past the untrusted lifetime of 3, within the trusted one of 14.
    age("t1", 4).await;
    age("u1", 4).await;
    let rules = policies::load(server.db()).await.unwrap();
    let removed = turbo_store::sweep(server.storage(), &rules, u64::MAX)
        .await
        .unwrap();
    assert_eq!(removed.artifacts, 1);
    assert!(exists(&server, OWNER, "t1").await);
    assert!(!exists(&server, OWNER, "u1").await, "untrusted expired");
    // Fifteen days unread: past the default lifetime.
    age("t1", 15).await;
    let second = turbo_store::sweep(server.storage(), &rules, u64::MAX)
        .await
        .unwrap();
    assert_eq!(second.artifacts, 1);
    assert!(!exists(&server, OWNER, "t1").await, "idle for too long");

    // The policy changes the lifetime.
    set_policies(
        &server,
        &json!([{ "ownerId": OWNER, "turboIdleTtlDays": 30 }]),
    )
    .await;
    assert_eq!(put(&server, &trusted, "t2", bytes(10)).await.status(), 200);
    age("t2", 20).await;
    let longer = policies::load(server.db()).await.unwrap();
    turbo_store::sweep(server.storage(), &longer, u64::MAX)
        .await
        .unwrap();
    assert!(exists(&server, OWNER, "t2").await, "kept for 30 days");
}

fn jwt_untrusted(owner: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    jsonwebtoken::encode(
        &Header::default(),
        &json!({
            "iss": "zr-dashboard", "aud": "zr-turbo", "own": owner, "mode": "rw",
            "ep": 0, "exp": now.saturating_add(3600), "trusted": false,
        }),
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

#[tokio::test]
async fn requests_are_logged_as_events_and_counted() {
    let server = server().await;
    let rw = token(OWNER, "rw");
    assert_eq!(get(&server, &rw, "e1").await.status(), 404);
    assert_eq!(put(&server, &rw, "e1", bytes(10)).await.status(), 200);
    assert_eq!(get(&server, &rw, "e1").await.status(), 200);
    assert_eq!(
        put(&server, &token(OWNER, "ro"), "e2", bytes(10))
            .await
            .status(),
        403
    );
    // The batch query counts a hit and a miss.
    let batch = reqwest::Client::new()
        .post(url(&server, "/artifacts"))
        .bearer_auth(&rw)
        .json(&json!({ "hashes": ["e1", "nope"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(batch.status(), 200);
    let bad = reqwest::Client::new()
        .get(url(&server, "/artifacts/e1"))
        .bearer_auth("garbage")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);

    let kind = |kind: &'static str| {
        let server = &server;
        async move {
            let page =
                json_of(manage(server, Method::GET, &format!("/events?kind={kind}"), None).await)
                    .await;
            page["items"].as_array().unwrap().clone()
        }
    };
    let hits = kind("turbo_hit").await;
    assert_eq!(hits.len(), 2, "GET and batch");
    assert!(
        hits.iter()
            .all(|event| event["key"] == "e1" && event["bytes"] == 10)
    );
    assert_eq!(hits[0]["ownerId"], OWNER);
    assert_eq!(hits[0]["repoId"], "42", "from the token");
    assert_eq!(kind("turbo_miss").await.len(), 2, "GET and batch");
    let puts = kind("turbo_put").await;
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0]["durationMs"], 1234, "x-artifact-duration");
    let rejected = kind("turbo_rejected").await;
    let reasons: Vec<&str> = rejected
        .iter()
        .map(|event| event["scope"].as_str().unwrap())
        .collect();
    assert!(reasons.contains(&"read_only"), "{reasons:?}");
    assert!(reasons.contains(&"bad_token"), "{reasons:?}");
    assert!(
        rejected
            .iter()
            .all(|event| !event.to_string().contains("garbage")),
        "no token text in the log"
    );

    let metrics = reqwest::get(format!("{}/metrics", server.url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for series in [
        "turbo_requests_total{result=\"hit\"} 2",
        "turbo_requests_total{result=\"miss\"} 2",
        "turbo_requests_total{result=\"put\"} 1",
        "turbo_requests_total{result=\"rejected\"} 2",
        "turbo_put_bytes_total 10",
        "turbo_auth_failures_total 1",
        "turbo_stored_bytes 10",
    ] {
        assert!(metrics.contains(series), "{series} in\n{metrics}");
    }
}

#[tokio::test]
async fn usage_lists_owners_with_caps_and_the_last_day() {
    let server = server().await;
    set_policies(
        &server,
        &json!([{ "ownerId": OWNER, "turboMaxBytes": 1000 }]),
    )
    .await;
    let rw = token(OWNER, "rw");
    assert_eq!(put(&server, &rw, "u1", bytes(30)).await.status(), 200);
    assert_eq!(
        put(&server, &jwt_untrusted(OWNER), "u2", bytes(20))
            .await
            .status(),
        200
    );
    assert_eq!(get(&server, &rw, "u1").await.status(), 200);
    assert_eq!(get(&server, &rw, "zz").await.status(), 404);
    assert_eq!(
        put(&server, &token(OTHER_OWNER, "rw"), "o1", bytes(5))
            .await
            .status(),
        200
    );

    let usage = json_of(manage(&server, Method::GET, "/turbo/usage?top=1", None).await).await;
    let items = usage["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(usage["totalBytes"], 55);
    assert_eq!(usage["budgetBytes"], 40_u64 * 1024 * 1024 * 1024);
    let first = &items[0];
    assert_eq!(first["ownerId"], OWNER, "largest first");
    assert_eq!(first["artifacts"], 2);
    assert_eq!(first["bytes"], 50);
    assert_eq!(first["untrustedArtifacts"], 1);
    assert_eq!(first["untrustedBytes"], 20);
    assert_eq!(first["maxBytes"], 1000);
    assert_eq!(first["last24h"]["puts"], 2);
    assert_eq!(first["last24h"]["hits"], 1);
    assert_eq!(first["last24h"]["misses"], 1);
    assert_eq!(first["top"][0]["hash"], "u1", "the largest artifact");

    let one = json_of(
        manage(
            &server,
            Method::GET,
            &format!("/turbo/usage?ownerId={OTHER_OWNER}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(one["items"].as_array().unwrap().len(), 1, "one owner only");
    assert_eq!(one["items"][0]["bytes"], 5);
    assert_eq!(one["items"][0]["maxBytes"], 30_u64 * 1024 * 1024 * 1024);
    let bad = manage(&server, Method::GET, "/turbo/usage?ownerId=abc", None).await;
    assert_eq!(bad.status(), 400);
}

#[tokio::test]
async fn purge_counts_first_deletes_one_owner_and_is_audited() {
    let server = server().await;
    let rw = token(OWNER, "rw");
    assert_eq!(put(&server, &rw, "p1", bytes(30)).await.status(), 200);
    assert_eq!(put(&server, &rw, "p2", bytes(20)).await.status(), 200);
    assert_eq!(
        put(&server, &token(OTHER_OWNER, "rw"), "o1", bytes(5))
            .await
            .status(),
        200
    );
    table::Entity::update_many()
        .col_expr(
            table::Column::LastAccessedAt,
            (crate::db::now_ms() - 10 * DAY_MS).into(),
        )
        .filter(table::Column::Hash.eq("p1"))
        .exec(&server.db().pool)
        .await
        .unwrap();

    let path = |query: &str| format!("/turbo/artifacts?ownerId={OWNER}&{query}");
    let refused = manage(&server, Method::DELETE, &path(""), None).await;
    assert_eq!(refused.status(), 400, "no filter and no all");
    let dry = json_of(manage(&server, Method::DELETE, &path("olderThanDays=5"), None).await).await;
    assert_eq!(dry["dryRun"], true, "dry run unless told otherwise");
    assert_eq!(
        (dry["artifacts"].as_u64(), dry["bytes"].as_u64()),
        (Some(1), Some(30))
    );
    assert_eq!(
        table::Entity::find()
            .all(&server.db().pool)
            .await
            .unwrap()
            .len(),
        3,
        "a dry run deletes nothing"
    );

    let done = json_of(
        manage(
            &server,
            Method::DELETE,
            &path("olderThanDays=5&dryRun=false"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(done["dryRun"], false);
    assert_eq!(done["artifacts"], 1);
    assert!(!exists(&server, OWNER, "p1").await);
    assert!(exists(&server, OWNER, "p2").await, "newer is kept");

    let all = json_of(
        manage(
            &server,
            Method::DELETE,
            &path("all=true&dryRun=false"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(all["artifacts"], 1);
    assert!(!exists(&server, OWNER, "p2").await);
    assert!(
        exists(&server, OTHER_OWNER, "o1").await,
        "another owner is never touched"
    );

    let audit = json_of(manage(&server, Method::GET, "/audit", None).await).await;
    let purges: Vec<_> = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["action"] == "purge_turbo_artifacts")
        .collect();
    assert_eq!(purges.len(), 2, "only real purges");
    assert_eq!(purges[0]["deletedEntries"], 1);
}

#[tokio::test]
async fn turbo_policy_limits_are_validated_and_listed() {
    let server = server().await;
    let bad = manage(
        &server,
        Method::PUT,
        "/policies",
        Some(json!({ "items": [{ "ownerId": OWNER, "turboMaxBytes": 0 }] })),
    )
    .await;
    assert_eq!(bad.status(), 400);
    set_policies(
        &server,
        &json!([{ "ownerId": OWNER, "turboMaxBytes": 5, "turboIdleTtlDays": 9, "turboUntrustedTtlDays": 2 }]),
    )
    .await;
    let listed = json_of(manage(&server, Method::GET, "/policies", None).await).await;
    let item = &listed["items"][0];
    assert_eq!(item["turboMaxBytes"], 5);
    assert_eq!(item["turboIdleTtlDays"], 9);
    assert_eq!(item["turboUntrustedTtlDays"], 2);
}

async fn put_owners(server: &TestServer, owners: &serde_json::Value) -> serde_json::Value {
    let response = manage(
        server,
        Method::PUT,
        "/allowed-owners",
        Some(json!({ "owners": owners })),
    )
    .await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn an_epoch_from_the_dashboard_raises_the_servers_and_never_lowers_it() {
    let server = server().await;
    let old = token(OWNER, "rw");
    assert_eq!(put(&server, &old, "h", b"x".to_vec()).await.status(), 200);

    let listed = put_owners(
        &server,
        &json!([{ "id": OWNER, "turbo": true, "turboEpoch": 3 }]),
    )
    .await;
    assert_eq!(listed["owners"][0]["turboEpoch"], 3);
    assert_eq!(get(&server, &old, "h").await.status(), 403, "ep 0 revoked");
    let current = token_with(SECRET, OWNER, "rw", 3, 3600);
    assert_eq!(get(&server, &current, "h").await.status(), 200);
    // A token minted for a later epoch than the server knows is accepted: it is signed by the
    // dashboard, which only ever raises the epoch.
    let ahead = token_with(SECRET, OWNER, "rw", 4, 3600);
    assert_eq!(get(&server, &ahead, "h").await.status(), 200, "ahead");

    // A lower or missing epoch in a later update does not lower it.
    let lower = put_owners(
        &server,
        &json!([{ "id": OWNER, "turbo": true, "turboEpoch": 1 }]),
    )
    .await;
    assert_eq!(lower["owners"][0]["turboEpoch"], 3);
    let missing = put_owners(&server, &json!([{ "id": OWNER, "turbo": true }])).await;
    assert_eq!(missing["owners"][0]["turboEpoch"], 3);
}

#[tokio::test]
async fn an_owner_removed_and_listed_again_keeps_its_epoch() {
    let server = server().await;
    let before = token(OWNER, "rw");
    let revoked = manage(
        &server,
        Method::POST,
        "/turbo/revoke",
        Some(json!({ "ownerId": OWNER })),
    )
    .await;
    assert_eq!(revoked.status(), 200);

    put_owners(&server, &json!([{ "id": OTHER_OWNER, "turbo": true }])).await;
    let readded = put_owners(
        &server,
        &json!([{ "id": OWNER, "turbo": true }, { "id": OTHER_OWNER, "turbo": true }]),
    )
    .await;
    let epoch = readded["owners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|owner| owner["id"] == OWNER)
        .unwrap()["turboEpoch"]
        .clone();
    assert_eq!(epoch, 1, "the epoch survived the removal");
    assert_eq!(
        get(&server, &before, "h").await.status(),
        403,
        "still revoked"
    );
}

#[tokio::test]
async fn the_length_sent_is_that_of_the_stored_bytes() {
    let server = server().await;
    let rw = token(OWNER, "rw");
    assert_eq!(put(&server, &rw, "h", vec![1; 10]).await.status(), 200);
    assert_eq!(put(&server, &rw, "h", vec![2; 25]).await.status(), 200);
    let response = get(&server, &rw, "h").await;
    assert_eq!(response.headers()["content-length"], "25");
    assert_eq!(response.bytes().await.unwrap().to_vec(), vec![2; 25]);
}
