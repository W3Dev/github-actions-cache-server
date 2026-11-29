//! Management API authentication, bulk deletion filters and reader-aware deletion.

use super::harness::{
    TestServer, entry, eventually, find_location, insert_entry, insert_location, merged_location,
    put, unmerged_location,
};
use crate::db::{CacheEntry, now_ms};

#[tokio::test]
async fn bulk_deletion_respects_every_filter() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    let stored = unmerged_location("shared");
    insert_location(server.db(), &stored).await;
    let kept = CacheEntry {
        repo_id: "other-repo".to_owned(),
        ..entry("same-key", &stored.id, now_ms())
    };
    insert_entry(server.db(), &kept).await;
    insert_entry(server.db(), &entry("same-key", &stored.id, now_ms())).await;
    let http = reqwest::Client::new();
    let entries = format!("{}/management-api/cache-entries", server.url);

    let unauthorized = http
        .delete(&entries)
        .query(&[("key", "same-key")])
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401, "the api key is required");

    let null_filter = http
        .delete(&entries)
        .header("x-api-key", "secret")
        .json(&serde_json::json!({ "key": null }))
        .send()
        .await
        .unwrap();
    assert!(
        null_filter.status().is_client_error(),
        "a null filter is rejected, not dropped"
    );

    // The original server read the filters from a JSON body only, whatever its Content-Type.
    let deleted = http
        .delete(&entries)
        .header("x-api-key", "secret")
        .body(r#"{ "key": "same-key", "repoId": "123" }"#)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200, "deleted");

    let remaining: serde_json::Value = http
        .get(&entries)
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        remaining["total"], 1,
        "the other repository's entry survives"
    );
    assert_eq!(remaining["items"][0]["id"], kept.id.as_str(), "kept entry");
}

#[tokio::test]
async fn is_unavailable_without_an_api_key() {
    let server = TestServer::start().await;
    let response = reqwest::get(format!("{}/management-api/cache-entries", server.url))
        .await
        .unwrap();
    assert_eq!(response.status(), 503, "disabled");
}

#[tokio::test]
async fn storage_location_deletion_waits_for_readers() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    // Merged, so reading it starts no background merge that could outlive the deletion.
    let location = merged_location(&uuid::Uuid::new_v4().to_string());
    put(
        server.adapter(),
        &format!("{}/merged", location.folder_name),
        b"payload",
    )
    .await;
    insert_location(server.db(), &location).await;
    insert_entry(server.db(), &entry("being-read", &location.id, now_ms())).await;
    let reading = server
        .storage()
        .download(&location.id, None)
        .await
        .unwrap()
        .unwrap();
    let url = format!(
        "{}/management-api/storage-locations/{}",
        server.url, location.id
    );
    let delete = || {
        reqwest::Client::new()
            .delete(&url)
            .header("x-api-key", "secret")
            .send()
    };

    assert_eq!(
        delete().await.unwrap().status(),
        409,
        "a download is reading it"
    );
    assert!(
        find_location(server.db(), &location.id).await.is_some(),
        "the row is kept"
    );

    drop(reading);
    eventually(|| async { delete().await.unwrap().status() == 200 }).await;
    assert!(
        find_location(server.db(), &location.id).await.is_none(),
        "the row is deleted"
    );
    assert!(
        server
            .adapter()
            .list_folder(&location.folder_name)
            .await
            .unwrap()
            .is_empty(),
        "and its data"
    );
}

#[tokio::test]
async fn guessing_the_api_key_locks_the_api_and_cors_is_not_opened() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    let http = reqwest::Client::new();
    let url = format!("{}/management-api/policies", server.url);

    let allowed = http
        .get(&url)
        .header("x-api-key", "secret")
        .header("origin", "https://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200, "the key works");
    assert!(
        allowed
            .headers()
            .get("access-control-allow-origin")
            .is_none(),
        "no cross-origin access"
    );

    for _ in 0..30 {
        let wrong = http
            .get(&url)
            .header("x-api-key", "guess")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), 401, "a wrong key");
    }
    let locked = http
        .get(&url)
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap();
    assert_eq!(locked.status(), 429, "locked, even for the right key");
    assert!(locked.headers().contains_key("retry-after"), "says when");
}

#[tokio::test]
async fn deleting_an_unknown_entry_is_a_404_without_an_audit_row() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    let stored = unmerged_location("kept");
    insert_location(server.db(), &stored).await;
    let known = entry("known", &stored.id, now_ms());
    insert_entry(server.db(), &known).await;
    let http = reqwest::Client::new();
    let url = |id: &str| format!("{}/management-api/cache-entries/{id}", server.url);
    let audit = || async {
        let page: serde_json::Value = http
            .get(format!("{}/management-api/audit", server.url))
            .header("x-api-key", "secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        page["items"].as_array().unwrap().len()
    };

    let unknown = http
        .delete(url("no-such-entry"))
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404, "an unknown id is not found");
    assert_eq!(
        audit().await,
        0,
        "nothing was deleted, so nothing is audited"
    );

    let deleted = http
        .delete(url(&known.id))
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200, "a known id is deleted");
    assert_eq!(audit().await, 1, "the deletion is audited");
    let again = http
        .delete(url(&known.id))
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 404, "deleting twice is not found");
    assert_eq!(audit().await, 1, "and adds no row");
}
