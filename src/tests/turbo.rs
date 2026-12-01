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
