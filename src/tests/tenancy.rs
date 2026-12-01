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
        json!({
            "ownerIds": ["7", OTHER],
            "owners": [
                { "id": "7", "cache": true, "artifacts": false, "turbo": false, "turboEpoch": 0 },
                { "id": OTHER, "cache": true, "artifacts": false, "turbo": false, "turboEpoch": 0 },
            ],
            "envOwnerIds": [ALLOWED],
            "enforced": true,
        }),
        "ids are normalized and sorted, and cache only; the environment's stay separate"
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

#[tokio::test]
async fn owners_carry_a_flag_per_feature() {
    let server = TestServer::with(&[
        ("REQUIRE_OWNER_ALLOWLIST", "true"),
        ("MANAGEMENT_API_KEY", "secret"),
    ])
    .await;
    let updated: serde_json::Value = put_owners(
        &server,
        json!({
            "ownerIds": [OTHER],
            "owners": [
                { "id": ALLOWED, "artifacts": true },
                { "id": 7, "cache": false, "artifacts": true },
                { "id": OTHER, "cache": false },
            ],
        }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(
        updated["owners"],
        json!([
            { "id": ALLOWED, "cache": true, "artifacts": true, "turbo": false, "turboEpoch": 0 },
            { "id": "7", "cache": false, "artifacts": true, "turbo": false, "turboEpoch": 0 },
            { "id": OTHER, "cache": false, "artifacts": false, "turbo": false, "turboEpoch": 0 },
        ]),
        "`owners` wins over `ownerIds`; cache defaults on, artifacts off"
    );
    for (owner, status) in [(ALLOWED, 200), ("7", 401), (OTHER, 401), ("1", 401)] {
        assert_eq!(
            lookup(&server, &json!({ "repository_owner_id": owner }))
                .await
                .status(),
            status,
            "cache of {owner}"
        );
    }
    let owners = &server.state.w3.owners;
    assert!(owners.serves_artifacts(Some(ALLOWED)));
    assert!(
        owners.serves_artifacts(Some("7")),
        "independent of the cache flag"
    );
    assert!(!owners.serves_artifacts(Some(OTHER)));
    assert!(!owners.serves_artifacts(Some("1")), "unlisted");
    assert!(!owners.serves_artifacts(None), "no owner");

    assert_eq!(
        put_owners(&server, json!({ "owners": [{ "id": "acme" }] }))
            .await
            .status(),
        400,
        "ids are numeric"
    );
    assert_eq!(
        put_owners(
            &server,
            json!({ "owners": [{ "id": ALLOWED, "cache": "yes" }] })
        )
        .await
        .status(),
        400,
        "flags are booleans"
    );
}

#[tokio::test]
async fn a_cache_flag_off_refuses_even_without_the_allowlist_and_artifacts_stay_opt_in() {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
    put_owners(
        &server,
        json!({ "owners": [{ "id": OTHER, "cache": false, "artifacts": true }] }),
    )
    .await;
    assert_eq!(
        lookup(&server, &json!({ "repository_owner_id": OTHER }))
            .await
            .status(),
        401,
        "explicitly off"
    );
    assert_eq!(
        lookup(&server, &json!({ "repository_owner_id": ALLOWED }))
            .await
            .status(),
        200,
        "unlisted owners are open without the allowlist"
    );
    let owners = &server.state.w3.owners;
    assert!(owners.serves_artifacts(Some(OTHER)));
    assert!(
        !owners.serves_artifacts(Some(ALLOWED)),
        "an open allowlist does not opt anyone into artifacts"
    );
}
