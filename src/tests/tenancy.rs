//! Owner tenancy: the allowlist, its management API and owners on stored entries.

use sea_orm::EntityTrait as _;
use serde_json::json;

use super::harness::{TestServer, VERSION};
use crate::db::cache_entries;
use crate::w3::Owners;

const ALLOWED: &str = "174719341";
const OTHER: &str = "999";

async fn lookup(server: &TestServer, claims: &serde_json::Value) -> reqwest::Response {
    server
        .client_with(claims)
        .twirp(
            "GetCacheEntryDownloadURL",
            &json!({ "key": "k", "version": VERSION }),
        )
        .await
}

async fn allowed_owners(server: &TestServer) -> serde_json::Value {
    reqwest::Client::new()
        .get(format!("{}/management-api/allowed-owners", server.url))
        .header("x-api-key", "secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn put_owners(server: &TestServer, body: serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .put(format!("{}/management-api/allowed-owners", server.url))
        .header("x-api-key", "secret")
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn every_owner_is_accepted_unless_the_allowlist_is_required() {
    let open = TestServer::start().await;
    for claims in [json!({ "repository_owner_id": OTHER }), json!({})] {
        assert_eq!(lookup(&open, &claims).await.status(), 200, "no allowlist");
    }
    // Setting the list alone enforces nothing.
    let server = TestServer::with(&[("ALLOWED_OWNER_IDS", ALLOWED)]).await;
    assert_eq!(
        lookup(&server, &json!({ "repository_owner_id": OTHER }))
            .await
            .status(),
        200,
        "the list is not enforced without REQUIRE_OWNER_ALLOWLIST"
    );
}

#[tokio::test]
async fn a_required_allowlist_rejects_other_owners_with_401() {
    let server = TestServer::with(&[
        ("ALLOWED_OWNER_IDS", ALLOWED),
        ("REQUIRE_OWNER_ALLOWLIST", "true"),
    ])
    .await;
    // The runtime token's claim is a string, but a number must work too.
    for claims in [
        json!({ "repository_owner_id": ALLOWED }),
        json!({ "repository_owner_id": 174_719_341 }),
    ] {
        assert_eq!(
            lookup(&server, &claims).await.status(),
            200,
            "allowed owner"
        );
    }
    for claims in [json!({ "repository_owner_id": OTHER }), json!({})] {
        let response = lookup(&server, &claims).await;
        assert_eq!(response.status(), 401, "{claims} is not allowed");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            body,
            json!({ "code": "unauthenticated", "msg": "owner not allowed" }),
            "twirp error"
        );
    }
    // Saving is refused too, before anything is reserved.
    let refused = server
        .client_with(&json!({ "repository_owner_id": OTHER }))
        .twirp(
            "CreateCacheEntry",
            &json!({ "key": "k", "version": VERSION }),
        )
        .await;
    assert_eq!(refused.status(), 401, "create is refused");
}

#[tokio::test]
async fn the_runtime_allowlist_is_managed_through_the_api_and_persisted() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("ALLOWED_OWNER_IDS", ALLOWED),
        ("REQUIRE_OWNER_ALLOWLIST", "true"),
    ])
    .await;
    assert_eq!(
        lookup(&server, &json!({ "repository_owner_id": OTHER }))
            .await
            .status(),
        401,
        "not yet allowed"
    );

    let unauthorized = reqwest::get(format!("{}/management-api/allowed-owners", server.url))
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401, "the api key is required");
    for invalid in [
        json!({ "ownerIds": ["acme"] }),
        json!({ "ownerIds": [""] }),
        json!({}),
    ] {
        assert_eq!(
            put_owners(&server, invalid.clone()).await.status(),
            400,
            "{invalid} is rejected"
        );
    }

    let updated: serde_json::Value = put_owners(&server, json!({ "ownerIds": [OTHER, 7] }))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        updated,
        json!({ "ownerIds": ["7", OTHER], "envOwnerIds": [ALLOWED], "enforced": true }),
        "ids are normalized and sorted; the environment's stay separate"
    );
    assert_eq!(
        allowed_owners(&server).await,
        updated,
        "GET returns the same"
    );
    assert_eq!(
        lookup(&server, &json!({ "repository_owner_id": OTHER }))
            .await
            .status(),
        200,
        "allowed at once"
    );
    assert_eq!(
        lookup(&server, &json!({ "repository_owner_id": ALLOWED }))
            .await
            .status(),
        200,
        "the environment's owner is still allowed"
    );

    // A new process over the same database reads the stored ids back.
    let reloaded = Owners::load(&server.state.config.w3, server.db())
        .await
        .unwrap();
    assert!(reloaded.permits(Some(OTHER)), "stored ids persist");
    assert!(!reloaded.permits(Some("1")), "others are still refused");

    put_owners(&server, json!({ "ownerIds": [] })).await;
    assert_eq!(
        lookup(&server, &json!({ "repository_owner_id": OTHER }))
            .await
            .status(),
        401,
        "removed"
    );
}

#[tokio::test]
async fn saved_entries_record_their_owner() {
    let server = TestServer::start().await;
    let owned = server.client_with(&json!({ "repository_owner_id": ALLOWED }));
    owned.save("owned", b"payload", 4).await;
    server.client().save("anonymous", b"payload", 4).await;
    let entries = cache_entries::Entity::find()
        .all(&server.db().pool)
        .await
        .unwrap();
    let owner_of = |key: &str| {
        entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap()
            .owner_id
            .clone()
    };
    assert_eq!(
        owner_of("owned").as_deref(),
        Some(ALLOWED),
        "owner is stored"
    );
    assert_eq!(owner_of("anonymous"), None, "no claim, no owner");

    // Saving again fills a blank owner, and a token without one leaves it in place.
    owned.save("anonymous", b"payload", 4).await;
    server.client().save("owned", b"payload", 4).await;
    let resaved = cache_entries::Entity::find()
        .all(&server.db().pool)
        .await
        .unwrap();
    for key in ["owned", "anonymous"] {
        let entry = resaved.iter().find(|entry| entry.key == key).unwrap();
        assert_eq!(
            entry.owner_id.as_deref(),
            Some(ALLOWED),
            "{key} belongs to its owner"
        );
    }
}
