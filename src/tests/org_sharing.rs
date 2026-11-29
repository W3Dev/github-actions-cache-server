//! Cache reuse across the repositories of one organization.

use sea_orm::EntityTrait as _;
use serde_json::json;

use super::harness::{CacheClient, TestServer};
use crate::db::cache_entries;

const ORG: &str = "174719341";
const OTHER_ORG: &str = "999";
const REPO_A: &str = "1001";
const REPO_B: &str = "1002";
const MAIN: &str = "refs/heads/main";
const FEATURE: &str = "refs/heads/feature";
const PULL: &str = "refs/pull/7/merge";

fn server_vars() -> [(&'static str, &'static str); 1] {
    [("MANAGEMENT_API_KEY", "secret")]
}

/// A job of `repo` of `owner` with the grants of a run on `branch`: alone and writable on the
/// default branch, otherwise next to a read-only grant of it.
fn job(server: &TestServer, owner: Option<&str>, repo: &str, scope: &str) -> CacheClient {
    let grants: Vec<(&str, i64)> = if scope == MAIN {
        vec![(MAIN, 3)]
    } else {
        vec![(scope, 3), (MAIN, 1)]
    };
    let mut claims = json!({ "repository_id": repo, "run_id": "11", "job_id": "22" });
    if let Some(owner) = owner {
        claims["repository_owner_id"] = json!(owner);
    }
    CacheClient::with_claims(&server.url, &grants, &claims)
}

async fn put_policies(server: &TestServer, items: serde_json::Value) {
    let response = reqwest::Client::new()
        .put(format!("{}/management-api/policies", server.url))
        .header("x-api-key", "secret")
        .json(&json!({ "items": items }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "policies are accepted");
}

async fn share(server: &TestServer, mode: &str) {
    put_policies(server, json!([{ "shareAcrossRepos": mode }])).await;
}

async fn events(server: &TestServer, kind: &str) -> Vec<serde_json::Value> {
    let page: serde_json::Value = reqwest::Client::new()
        .get(format!("{}/management-api/events", server.url))
        .header("x-api-key", "secret")
        .query(&[("kind", kind)])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    page["items"].as_array().unwrap().clone()
}

async fn matched(client: &CacheClient, key: &str, restore_keys: &[&str]) -> Option<String> {
    client.restore(key, restore_keys).await.map(|(key, _)| key)
}

#[tokio::test]
async fn nothing_is_shared_without_a_policy_or_with_off() {
    let server = TestServer::with(&server_vars()).await;
    job(&server, Some(ORG), REPO_A, MAIN)
        .save("deps", b"from a", 6)
        .await;
    let b = job(&server, Some(ORG), REPO_B, MAIN);
    assert_eq!(matched(&b, "deps", &["de"]).await, None, "no policy");
    share(&server, "off").await;
    assert_eq!(matched(&b, "deps", &["de"]).await, None, "off");
    put_policies(
        &server,
        json!([{ "shareAcrossRepos": "all" }, { "ownerId": ORG, "shareAcrossRepos": "off" }]),
    )
    .await;
    assert_eq!(
        matched(&b, "deps", &[]).await,
        None,
        "the owner policy wins"
    );
}

#[tokio::test]
async fn all_shares_every_scope_of_the_organization_and_logs_where_it_came_from() {
    let server = TestServer::with(&server_vars()).await;
    share(&server, "all").await;
    job(&server, Some(ORG), REPO_A, PULL)
        .save("deps-pr", b"pull request data", 6)
        .await;
    let b = job(&server, Some(ORG), REPO_B, FEATURE);
    let (key, bytes) = b.restore("deps-pr", &[]).await.unwrap();
    assert_eq!(key, "deps-pr", "exact key");
    assert_eq!(bytes, b"pull request data", "the other repository's data");
    assert_eq!(
        matched(&b, "deps-other", &["deps-"]).await.as_deref(),
        Some("deps-pr"),
        "restore key prefix"
    );

    let hit = &events(&server, "restore_hit").await[0];
    assert_eq!(hit["orgShared"], true, "marked");
    assert_eq!(hit["sourceRepoId"], REPO_A, "source repository");
    assert_eq!(hit["repoId"], REPO_B, "requesting repository");
    assert_eq!(hit["scope"], PULL, "scope of the entry served");
    let partial = &events(&server, "restore_partial").await[0];
    assert_eq!(partial["orgShared"], true, "partials are marked too");
    assert_eq!(partial["sourceRepoId"], REPO_A);
    let save = &events(&server, "save").await[0];
    assert_eq!(save["orgShared"], false, "saves are not shared");
    assert_eq!(save["sourceRepoId"], json!(null));
    assert_eq!(matched(&b, "nothing", &[]).await, None);
    let miss = &events(&server, "restore_miss").await[0];
    assert_eq!(miss["orgShared"], false, "a miss is not shared");
    assert_eq!(miss["sourceRepoId"], json!(null));
}

#[tokio::test]
async fn default_branch_sharing_serves_only_entries_saved_from_it() {
    let server = TestServer::with(&server_vars()).await;
    share(&server, "default-branch").await;
    let a_main = job(&server, Some(ORG), REPO_A, MAIN);
    a_main.save("from-main", b"main", 4).await;
    job(&server, Some(ORG), REPO_A, FEATURE)
        .save("from-feature", b"feature", 4)
        .await;
    job(&server, Some(ORG), REPO_A, PULL)
        .save("from-pull", b"pull", 4)
        .await;

    let flags: Vec<(String, bool)> = cache_entries::Entity::find()
        .all(&server.db().pool)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| (entry.key, entry.saved_from_default_branch))
        .collect();
    for (key, expected) in [
        ("from-main", true),
        ("from-feature", false),
        ("from-pull", false),
    ] {
        assert!(
            flags.contains(&(key.to_owned(), expected)),
            "{key} is recorded as {expected}: {flags:?}"
        );
    }

    let b = job(&server, Some(ORG), REPO_B, MAIN);
    assert_eq!(
        matched(&b, "from-main", &[]).await.as_deref(),
        Some("from-main")
    );
    for key in ["from-feature", "from-pull"] {
        assert_eq!(
            matched(&b, key, &[]).await,
            None,
            "{key}: a branch of repository A is never served under default-branch"
        );
    }
    assert_eq!(
        matched(&b, "from-x", &["from-"]).await.as_deref(),
        Some("from-main"),
        "a prefix reaches only the default-branch entry"
    );

    share(&server, "all").await;
    assert_eq!(
        matched(&b, "from-pull", &[]).await.as_deref(),
        Some("from-pull"),
        "all serves every scope"
    );
}

#[tokio::test]
async fn a_resaved_entry_takes_the_default_branch_flag_of_its_latest_save() {
    let server = TestServer::with(&server_vars()).await;
    let flag = || async {
        cache_entries::Entity::find()
            .one(&server.db().pool)
            .await
            .unwrap()
            .unwrap()
            .saved_from_default_branch
    };
    let claims = json!({ "repository_id": REPO_A, "repository_owner_id": ORG });
    let alone = CacheClient::with_claims(&server.url, &[(FEATURE, 3)], &claims);
    alone.save("k", b"one", 4).await;
    assert!(flag().await, "a lone writable grant is the default branch");
    let beside = CacheClient::with_claims(&server.url, &[(FEATURE, 3), (MAIN, 1)], &claims);
    beside.save("k", b"two", 4).await;
    assert!(
        !flag().await,
        "saved again next to the default branch's grant"
    );
    alone.save("k", b"three", 4).await;
    assert!(flag().await, "and again alone");
}

#[tokio::test]
async fn another_organization_never_sees_anything() {
    let server = TestServer::with(&server_vars()).await;
    job(&server, Some(ORG), REPO_A, MAIN)
        .save("deps", b"secret", 6)
        .await;
    for mode in ["all", "default-branch"] {
        share(&server, mode).await;
        let outsider = job(&server, Some(OTHER_ORG), "5555", MAIN);
        assert_eq!(matched(&outsider, "deps", &["de"]).await, None, "{mode}");
        // Even when the policy is the outsider's own.
        put_policies(
            &server,
            json!([{ "ownerId": OTHER_ORG, "shareAcrossRepos": mode }]),
        )
        .await;
        assert_eq!(
            matched(&outsider, "deps", &["de"]).await,
            None,
            "{mode}, own policy"
        );
    }
}

#[tokio::test]
async fn an_owner_outside_the_allowlist_is_still_rejected() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("ALLOWED_OWNER_IDS", ORG),
        ("REQUIRE_OWNER_ALLOWLIST", "true"),
    ])
    .await;
    share(&server, "all").await;
    job(&server, Some(ORG), REPO_A, MAIN)
        .save("deps", b"data", 4)
        .await;
    let outsider = job(&server, Some(OTHER_ORG), "5555", MAIN);
    assert_eq!(outsider.restore_status("deps").await, 401, "restore");
    let allowed = job(&server, Some(ORG), REPO_B, MAIN);
    assert_eq!(
        matched(&allowed, "deps", &[]).await.as_deref(),
        Some("deps")
    );
}

#[tokio::test]
async fn entries_without_an_owner_are_never_shared() {
    let server = TestServer::with(&server_vars()).await;
    share(&server, "all").await;
    // Saved by a token that names no owner, as before owners were recorded.
    job(&server, None, REPO_A, MAIN)
        .save("legacy", b"data", 4)
        .await;
    let stored = cache_entries::Entity::find()
        .one(&server.db().pool)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.owner_id, None, "saved without an owner");
    let b = job(&server, Some(ORG), REPO_B, MAIN);
    assert_eq!(matched(&b, "legacy", &["leg"]).await, None, "not served");
    // A requester without an owner has no organization to share with.
    job(&server, Some(ORG), REPO_A, MAIN)
        .save("owned", b"data", 4)
        .await;
    let anonymous = job(&server, None, REPO_B, MAIN);
    assert_eq!(
        matched(&anonymous, "owned", &["ow"]).await,
        None,
        "no owner"
    );
}

#[tokio::test]
async fn the_own_repository_is_always_preferred_over_the_organization() {
    let server = TestServer::with(&server_vars()).await;
    share(&server, "all").await;
    let a = job(&server, Some(ORG), REPO_A, MAIN);
    let b = job(&server, Some(ORG), REPO_B, MAIN);
    b.save("deps-old", b"own", 4).await;
    a.save("deps", b"org", 4).await;
    // A's exact key is not B's: B's own prefix match comes before A's exact match.
    let (key, bytes) = b.restore("deps", &["deps-"]).await.unwrap();
    assert_eq!((key.as_str(), bytes.as_slice()), ("deps-old", &b"own"[..]));
    // The same key in both: B's own, though A's is newer.
    b.save("same", b"own", 4).await;
    a.save("same", b"org", 4).await;
    let same = b.restore("same", &[]).await.unwrap();
    assert_eq!((same.0.as_str(), same.1.as_slice()), ("same", &b"own"[..]));
    let hits = events(&server, "restore_hit").await;
    assert!(
        hits.iter().all(|hit| hit["orgShared"] == false),
        "an own match is not marked as shared"
    );
}

#[tokio::test]
async fn the_organization_is_searched_by_exact_key_before_prefix_and_newest_first() {
    let server = TestServer::with(&server_vars()).await;
    share(&server, "all").await;
    let a = job(&server, Some(ORG), REPO_A, MAIN);
    let c = job(&server, Some(ORG), "1003", MAIN);
    a.save("deps-1", b"older", 4).await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    c.save("deps-2", b"newer", 4).await;
    let b = job(&server, Some(ORG), REPO_B, MAIN);
    assert_eq!(
        b.restore("deps-", &[]).await.map(|(_, bytes)| bytes),
        Some(b"newer".to_vec()),
        "newest of the prefix matches"
    );
    assert_eq!(
        b.restore("deps-3", &["deps-1", "deps-"])
            .await
            .map(|(key, _)| key),
        Some("deps-1".to_owned()),
        "an exact restore key beats a newer prefix match"
    );
}

#[tokio::test]
async fn all_serves_a_default_branch_entry_before_a_newer_pull_request_entry() {
    let server = TestServer::with(&server_vars()).await;
    share(&server, "all").await;
    job(&server, Some(ORG), "1003", MAIN)
        .save("deps-main", b"default branch", 4)
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    job(&server, Some(ORG), REPO_A, PULL)
        .save("deps-pr", b"pull request", 4)
        .await;
    let b = job(&server, Some(ORG), REPO_B, FEATURE);
    assert_eq!(
        b.restore("deps-", &[]).await.map(|(_, bytes)| bytes),
        Some(b"default branch".to_vec()),
        "the default branch entry wins although the pull request entry is newer"
    );
}

#[tokio::test]
async fn sharing_never_crosses_versions() {
    let server = TestServer::with(&server_vars()).await;
    share(&server, "all").await;
    job(&server, Some(ORG), REPO_A, MAIN)
        .save("deps", b"data", 4)
        .await;
    let b = job(&server, Some(ORG), REPO_B, MAIN);
    let response = b
        .twirp(
            "GetCacheEntryDownloadURL",
            &json!({ "key": "deps", "version": "another-version" }),
        )
        .await;
    let body: serde_json::Value = response.json().await.unwrap();
    assert_ne!(body["ok"], true, "a different version is a miss");
}

#[tokio::test]
async fn the_policy_field_is_validated_stored_and_documented() {
    let server = TestServer::with(&server_vars()).await;
    let http = reqwest::Client::new();
    let put = |body: serde_json::Value| {
        http.put(format!("{}/management-api/policies", server.url))
            .header("x-api-key", "secret")
            .json(&body)
            .send()
    };
    let bad = put(json!({ "items": [{ "shareAcrossRepos": "everything" }] }))
        .await
        .unwrap();
    assert_eq!(bad.status(), 400, "an unknown mode is rejected");
    let stored = put(json!({ "items": [
        { "shareAcrossRepos": "default-branch" },
        { "ownerId": ORG, "shareAcrossRepos": null, "idleTtlDays": 3 },
    ]}))
    .await
    .unwrap();
    assert_eq!(stored.status(), 200);
    let body: serde_json::Value = stored.json().await.unwrap();
    let items = body["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["ownerId"] == json!(null)
                && item["shareAcrossRepos"] == "default-branch")
    );
    assert!(
        items
            .iter()
            .any(|item| item["ownerId"] == ORG && item["shareAcrossRepos"] == json!(null))
    );
    let docs: serde_json::Value = http
        .get(format!("{}/management-api/_docs/spec.json", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let schemas = &docs["components"]["schemas"];
    assert!(schemas["PolicyView"]["properties"]["shareAcrossRepos"].is_object());
    assert!(schemas["Event"]["properties"]["orgShared"].is_object());
    assert!(schemas["Event"]["properties"]["sourceRepoId"].is_object());
}
