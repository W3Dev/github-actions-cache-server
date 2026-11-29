//! The usage report, bulk deletion filters with the empty-filter guard, the audit log and the
//! stable entry listing.

use serde_json::{Value, json};

use super::harness::{SCOPE, TestServer, entry, insert_entry, insert_location, unmerged_location};
use crate::db::{CacheEntry, StorageLocation, now_ms};

const OWNER_A: &str = "111";
const OWNER_B: &str = "222";

struct Api {
    http: reqwest::Client,
    base: String,
}

impl Api {
    fn new(server: &TestServer) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: format!("{}/management-api", server.url),
        }
    }

    async fn get(&self, path: &str) -> Value {
        self.http
            .get(format!("{}{path}", self.base))
            .header("x-api-key", "secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn delete(&self, query: &str, actor: Option<&str>) -> reqwest::Response {
        let mut request = self
            .http
            .delete(format!("{}/cache-entries{query}", self.base))
            .header("x-api-key", "secret");
        if let Some(actor) = actor {
            request = request.header("x-actor", actor);
        }
        request.send().await.unwrap()
    }
}

async fn seed(
    server: &TestServer,
    key: &str,
    owner: Option<&str>,
    repo: &str,
    scope: &str,
    size: i64,
    updated_at: i64,
) -> CacheEntry {
    let location = StorageLocation {
        size_bytes: Some(size),
        ..unmerged_location(&format!("usage-{key}-{repo}-{scope}"))
    };
    insert_location(server.db(), &location).await;
    let entry = CacheEntry {
        owner_id: owner.map(str::to_owned),
        saved_from_default_branch: false,
        repo_id: repo.to_owned(),
        scope: scope.to_owned(),
        ..entry(key, &location.id, updated_at)
    };
    insert_entry(server.db(), &entry).await;
    entry
}

fn secret() -> [(&'static str, &'static str); 1] {
    [("MANAGEMENT_API_KEY", "secret")]
}

#[tokio::test]
async fn usage_groups_by_owner_repo_and_scope() {
    let server = TestServer::with(&secret()).await;
    let api = Api::new(&server);
    seed(&server, "a1", Some(OWNER_A), "r1", SCOPE, 100, 1000).await;
    seed(
        &server,
        "a2",
        Some(OWNER_A),
        "r1",
        "refs/pull/1/merge",
        50,
        3000,
    )
    .await;
    seed(&server, "a3", Some(OWNER_A), "r2", SCOPE, 10, 2000).await;
    seed(&server, "b1", Some(OWNER_B), "r9", SCOPE, 1000, 500).await;
    seed(&server, "legacy", None, "r1", SCOPE, 1, 100).await;

    let by_owner = api.get("/usage").await;
    assert_eq!(by_owner["totalBytes"], 1161, "{by_owner}");
    let items_owner = by_owner["items"].as_array().unwrap();
    assert_eq!(
        items_owner.len(),
        3,
        "two owners and the unowned: {by_owner}"
    );
    assert_eq!(items_owner[0]["ownerId"], OWNER_B, "largest first");
    assert_eq!(items_owner[0]["bytes"], 1000);
    assert_eq!(items_owner[0]["entries"], 1);
    assert!(
        items_owner[0].get("repoId").is_none(),
        "owner grouping has no repo"
    );
    assert_eq!(items_owner[1]["ownerId"], OWNER_A);
    assert_eq!(items_owner[1]["entries"], 3);
    assert_eq!(items_owner[1]["bytes"], 160);
    assert_eq!(
        items_owner[1]["lastAccessedAt"], 3000,
        "latest save when never downloaded"
    );
    assert_eq!(
        items_owner[2]["ownerId"],
        Value::Null,
        "entries saved before owners"
    );

    let by_repo = api
        .get(&format!("/usage?groupBy=repo&ownerId={OWNER_A}"))
        .await;
    let items_repo = by_repo["items"].as_array().unwrap();
    assert_eq!(items_repo.len(), 2, "{by_repo}");
    assert_eq!(
        (
            items_repo[0]["repoId"].as_str(),
            items_repo[0]["bytes"].as_i64()
        ),
        (Some("r1"), Some(150))
    );
    assert_eq!(by_repo["totalBytes"], 160);

    let by_scope = api.get("/usage?groupBy=scope&repoId=r1").await;
    let items_scope = by_scope["items"].as_array().unwrap();
    assert_eq!(items_scope.len(), 3, "{by_scope}");
    assert!(items_scope.iter().all(|item| item["scope"].is_string()));
    assert!(items_scope.iter().all(|item| item["repoId"] == "r1"));

    let invalid = reqwest::Client::new()
        .get(format!("{}/usage?groupBy=nonsense", api.base))
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    let unauthorized = reqwest::get(format!("{}/usage", api.base)).await.unwrap();
    assert_eq!(unauthorized.status(), 401);
}

#[tokio::test]
async fn usage_uses_the_latest_download_as_last_access() {
    let server = TestServer::with(&secret()).await;
    let api = Api::new(&server);
    let location = StorageLocation {
        size_bytes: Some(5),
        last_downloaded_at: Some(9000),
        ..unmerged_location("downloaded")
    };
    insert_location(server.db(), &location).await;
    insert_entry(
        server.db(),
        &CacheEntry {
            owner_id: Some(OWNER_A.to_owned()),
            saved_from_default_branch: false,
            ..entry("k", &location.id, 1)
        },
    )
    .await;
    let report = api.get("/usage").await;
    assert_eq!(report["items"][0]["lastAccessedAt"], 9000, "{report}");
}

#[tokio::test]
async fn bulk_delete_refuses_an_empty_filter_set() {
    let server = TestServer::with(&secret()).await;
    let api = Api::new(&server);
    seed(&server, "k", Some(OWNER_A), "r1", SCOPE, 1, 1).await;

    for query in ["", "?key=", "?keyPrefix=&ownerId=", "?all=false"] {
        let response = api.delete(query, None).await;
        assert_eq!(response.status(), 400, "{query:?}");
    }
    assert_eq!(
        api.get("/cache-entries").await["total"],
        1,
        "nothing deleted"
    );
    assert_eq!(
        api.get("/audit").await["items"].as_array().unwrap().len(),
        0,
        "a refused request is not a deletion"
    );

    let response = api.delete("?all=true", Some("ops")).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body, json!({ "deletedEntries": 1, "deletedBytes": 1 }));
    assert_eq!(api.get("/cache-entries").await["total"], 0);
}

#[tokio::test]
async fn bulk_delete_filters_by_prefix_and_owner() {
    let server = TestServer::with(&secret()).await;
    let api = Api::new(&server);
    seed(&server, "npm-linux-1", Some(OWNER_A), "r1", SCOPE, 10, 1).await;
    seed(
        &server,
        "npm-linux-2",
        Some(OWNER_A),
        "r1",
        "refs/pull/2/merge",
        20,
        1,
    )
    .await;
    seed(&server, "npm-mac-1", Some(OWNER_A), "r1", SCOPE, 40, 1).await;
    seed(&server, "NPM-linux-3", Some(OWNER_A), "r1", SCOPE, 80, 1).await;
    seed(&server, "npm-linux-9", Some(OWNER_B), "r9", SCOPE, 160, 1).await;
    seed(&server, "100%_x", Some(OWNER_B), "r9", SCOPE, 320, 1).await;
    seed(&server, "100abx", Some(OWNER_B), "r9", SCOPE, 640, 1).await;

    let body1: Value = api
        .delete(
            &format!("?keyPrefix=npm-linux&ownerId={OWNER_A}"),
            Some("alice"),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        body1,
        json!({ "deletedEntries": 2, "deletedBytes": 30 }),
        "owner and prefix are ANDed"
    );
    assert_eq!(api.get("/cache-entries").await["total"], 5);

    let body2: Value = api
        .delete("?scopePrefix=refs/pull/", None)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body2["deletedEntries"], 0, "the pull scope is already gone");

    let body3: Value = api
        .delete("?keyPrefix=100%25_", None)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        body3["deletedEntries"], 1,
        "wildcards in a prefix are literal"
    );
    let remaining = api.get("/cache-entries?ownerId=222").await;
    assert_eq!(remaining["total"], 2, "{remaining}");

    let body4: Value = api
        .delete("?scopePrefix=refs/heads/&ownerId=999", None)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        body4["deletedEntries"], 0,
        "an unknown owner matches nothing"
    );

    let audit = api.get("/audit?limit=2").await;
    let items = audit["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "limit applies");
    assert_eq!(items[0]["actor"], "api", "default actor, newest first");
    assert_eq!(
        items[0]["filter"],
        json!({ "scopePrefix": "refs/heads/", "ownerId": "999" })
    );
    let all = api.get("/audit").await;
    let all_items = all["items"].as_array().unwrap();
    assert_eq!(all_items.len(), 4);
    let first = &all_items[3];
    assert_eq!(first["actor"], "alice");
    assert_eq!(first["action"], "delete_cache_entries");
    assert_eq!(first["deletedEntries"], 2);
    assert_eq!(first["deletedBytes"], 30);
    assert_eq!(
        first["filter"],
        json!({ "keyPrefix": "npm-linux", "ownerId": OWNER_A })
    );
    assert!(first["at"].as_i64().unwrap() > now_ms() - 60_000);
}

#[tokio::test]
async fn single_entry_deletion_is_audited() {
    let server = TestServer::with(&secret()).await;
    let api = Api::new(&server);
    let entry = seed(&server, "k", Some(OWNER_A), "r1", SCOPE, 7, 1).await;
    let response = api
        .http
        .delete(format!("{}/cache-entries/{}", api.base, entry.id))
        .header("x-api-key", "secret")
        .header("x-actor", "dashboard")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let audit = api.get("/audit").await;
    let row = &audit["items"][0];
    assert_eq!(row["actor"], "dashboard", "{audit}");
    assert_eq!(row["action"], "delete_cache_entry");
    assert_eq!(row["deletedEntries"], 1);
    assert_eq!(row["deletedBytes"], 7);
    assert_eq!(row["filter"], json!({ "id": entry.id }));
}

#[tokio::test]
async fn listing_is_ordered_and_filters_by_owner() {
    let server = TestServer::with(&secret()).await;
    let api = Api::new(&server);
    // Equal timestamps: only the id tiebreak keeps pages disjoint.
    let mut expected = Vec::new();
    for index in 0..7 {
        let owner = if index % 2 == 0 { OWNER_A } else { OWNER_B };
        let entry = seed(
            &server,
            &format!("k{index}"),
            Some(owner),
            "r1",
            SCOPE,
            1,
            1000 + i64::from(u8::from(index >= 3) + u8::from(index >= 6)),
        )
        .await;
        expected.push((entry.updated_at, entry.id));
    }
    expected.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = Vec::new();
    for page in 1..=3 {
        let body = api
            .get(&format!("/cache-entries?itemsPerPage=3&page={page}"))
            .await;
        assert_eq!(body["total"], 7);
        for item in body["items"].as_array().unwrap() {
            seen.push((
                item["updatedAt"].as_i64().unwrap(),
                item["id"].as_str().unwrap().to_owned(),
            ));
        }
    }
    assert_eq!(seen, expected, "pages follow updatedAt desc, id");

    let owned = api.get(&format!("/cache-entries?ownerId={OWNER_A}")).await;
    assert_eq!(owned["total"], 4);
    assert!(
        owned["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["ownerId"] == OWNER_A)
    );
}

#[tokio::test]
async fn new_endpoints_are_documented_and_need_the_key() {
    let server = TestServer::with(&secret()).await;
    let api = Api::new(&server);
    let spec: Value = reqwest::get(format!("{}/_docs/spec.json", api.base))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        spec["security"][0]["apiKeyHeader"],
        json!([]),
        "global key requirement"
    );
    for path in [
        "/usage",
        "/audit",
        "/events",
        "/policies",
        "/allowed-owners",
        "/cache-entries",
    ] {
        assert!(spec["paths"].get(path).is_some(), "{path} is documented");
        let response = reqwest::get(format!("{}{path}", api.base)).await.unwrap();
        assert_eq!(response.status(), 401, "{path} needs the key");
    }
    assert!(spec["paths"]["/cache-entries"]["delete"]["responses"]["400"].is_object());
}
