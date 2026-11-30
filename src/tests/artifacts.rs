//! Self-hosted artifacts (artifacts v4): the Twirp service, uploads and downloads, scoping to the
//! token's run, passthrough for owners without the feature, retention and the management API.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, Method, Uri};
use base64::Engine as _;
use sea_orm::{EntityTrait as _, QueryFilter as _};
use serde_json::json;

use super::harness::TestServer;
use crate::cleanup::{CleanupSummary, Task, reconcile_orphaned_storage};
use crate::db::now_ms;
use crate::w3::entities::artifacts;

const OWNER: &str = "174719341";
const OTHER_OWNER: &str = "999";
const REPO: &str = "123";
const RUN: &str = "run-backend-1";
const JOB: &str = "job-backend-1";
const SERVICE: &str = "twirp/github.actions.results.api.v1.ArtifactService";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const HALF_DAY_MS: i64 = 12 * 60 * 60 * 1000;

/// What a job of a workflow run holds: a runtime token and the ids it may speak for.
struct Runner {
    http: reqwest::Client,
    base: String,
    token: String,
    run: String,
    job: String,
}

fn token(claims: &serde_json::Value) -> String {
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        claims,
        &jsonwebtoken::EncodingKey::from_secret(b"mock-secret-key"),
    )
    .unwrap()
}

impl Runner {
    fn new(server: &TestServer, owner: &str, repo: &str, run: &str, job: &str) -> Self {
        let claims = json!({
            "repository_owner_id": owner,
            "repository_id": repo,
            "run_id": "5001",
            "job_id": "6001",
            "scp": format!("Actions.Results:{run}:{job}"),
        });
        Self {
            http: reqwest::Client::new(),
            base: server.url.clone(),
            token: token(&claims),
            run: run.to_owned(),
            job: job.to_owned(),
        }
    }

    /// The default job of the default owner, repository and run.
    fn default(server: &TestServer) -> Self {
        Self::new(server, OWNER, REPO, RUN, JOB)
    }

    async fn call_with(&self, method: &str, body: &serde_json::Value) -> reqwest::Response {
        self.http
            .post(format!("{}/{SERVICE}/{method}", self.base))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .unwrap()
    }

    fn ids(&self) -> serde_json::Value {
        json!({
            "workflow_run_backend_id": self.run,
            "workflow_job_run_backend_id": self.job,
        })
    }

    async fn call(&self, method: &str, extra: serde_json::Value) -> reqwest::Response {
        let mut body = self.ids();
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.call_with(method, &body).await
    }

    async fn create(&self, name: &str) -> reqwest::Response {
        self.call("CreateArtifact", json!({ "name": name, "version": 4 }))
            .await
    }

    async fn upload(&self, url: &str, data: &[u8], chunk: usize) {
        let prefix = uuid::Uuid::new_v4();
        for (index, block) in data.chunks(chunk).enumerate() {
            let block_id =
                base64::engine::general_purpose::STANDARD.encode(format!("{prefix}{index:012}"));
            let response = self
                .http
                .put(url)
                .query(&[("comp", "block"), ("blockid", block_id.as_str())])
                .body(block.to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 201, "block {index}");
        }
        let response = self
            .http
            .put(url)
            .query(&[("comp", "blocklist")])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "block list");
    }

    /// Creates, uploads and finalizes an artifact; returns its id.
    async fn save(&self, name: &str, data: &[u8], chunk: usize) -> String {
        let created = self.create(name).await;
        assert_eq!(created.status(), 200, "created");
        let created: serde_json::Value = created.json().await.unwrap();
        assert_eq!(created["ok"], true);
        self.upload(created["signed_upload_url"].as_str().unwrap(), data, chunk)
            .await;
        let finalized = self
            .call(
                "FinalizeArtifact",
                json!({
                    "name": name,
                    "size": data.len().to_string(),
                    "hash": "sha256:abc123",
                }),
            )
            .await;
        assert_eq!(finalized.status(), 200, "finalized");
        let finalized: serde_json::Value = finalized.json().await.unwrap();
        assert_eq!(finalized["ok"], true);
        finalized["artifact_id"].as_str().unwrap().to_owned()
    }

    async fn list(&self) -> Vec<serde_json::Value> {
        let response = self.call("ListArtifacts", json!({})).await;
        assert_eq!(response.status(), 200, "listed");
        let body: serde_json::Value = response.json().await.unwrap();
        body["artifacts"].as_array().unwrap().clone()
    }

    /// The bytes of the artifact `name`, or the failing status.
    /// Downloads like `@actions/artifact`: list, then ask for the URL with the ids the list gave
    /// (the uploading job's, not this job's).
    async fn fetch(&self, name: &str) -> Result<Vec<u8>, u16> {
        let listed = self
            .call("ListArtifacts", json!({ "name_filter": name }))
            .await
            .json::<serde_json::Value>()
            .await
            .unwrap();
        let mut request = self.ids();
        if let Some(first) = listed["artifacts"].get(0) {
            request["workflow_run_backend_id"] = first["workflow_run_backend_id"].clone();
            request["workflow_job_run_backend_id"] = first["workflow_job_run_backend_id"].clone();
        }
        request["name"] = json!(name);
        let response = self.call_with("GetSignedArtifactURL", &request).await;
        if response.status() != 200 {
            return Err(response.status().as_u16());
        }
        let body: serde_json::Value = response.json().await.unwrap();
        let download = self
            .http
            .get(body["signed_url"].as_str().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(download.status(), 200, "download");
        Ok(download.bytes().await.unwrap().to_vec())
    }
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

async fn manage_json(server: &TestServer, path: &str) -> serde_json::Value {
    let response = manage(server, Method::GET, path, None).await;
    assert_eq!(response.status(), 200, "{path}");
    response.json().await.unwrap()
}

async fn server_with_owners(owners: &serde_json::Value) -> TestServer {
    let server = TestServer::with(&[("MANAGEMENT_API_KEY", "secret")]).await;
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

/// A server where `OWNER` has artifacts and `OTHER_OWNER` is open too.
async fn server() -> TestServer {
    server_with_owners(&json!([
        { "id": OWNER, "artifacts": true },
        { "id": OTHER_OWNER, "artifacts": true },
    ]))
    .await
}

#[tokio::test]
async fn an_artifact_is_uploaded_listed_and_downloaded_unchanged() {
    let server = server().await;
    let job = Runner::default(&server);
    let data: Vec<u8> = (0..70_000_u32)
        .map(|n| u8::try_from(n % 251).unwrap())
        .collect();
    let id = job.save("build-output", &data, 16_384).await;

    let listed = job.list().await;
    assert_eq!(listed.len(), 1);
    let item = &listed[0];
    assert_eq!(item["database_id"], id);
    assert_eq!(item["name"], "build-output");
    assert_eq!(item["size"], "70000", "int64 as a string");
    assert_eq!(item["workflow_run_backend_id"], RUN);
    assert_eq!(item["workflow_job_run_backend_id"], JOB);
    assert_eq!(item["digest"], "sha256:abc123", "the uploader's digest");
    assert!(
        item["created_at"].as_str().unwrap().ends_with('Z'),
        "a timestamp: {item}"
    );

    assert_eq!(
        job.fetch("build-output").await.unwrap(),
        data,
        "zip as uploaded"
    );
    // Filters.
    let by_name = job
        .call("ListArtifacts", json!({ "name_filter": "other" }))
        .await;
    assert_eq!(
        by_name.json::<serde_json::Value>().await.unwrap(),
        json!({ "artifacts": [] })
    );
    let by_id = job.call("ListArtifacts", json!({ "id_filter": id })).await;
    assert_eq!(
        by_id.json::<serde_json::Value>().await.unwrap()["artifacts"][0]["name"],
        "build-output"
    );
    // camelCase is accepted too.
    let camel = job
        .call_with(
            "ListArtifacts",
            &json!({
                "workflowRunBackendId": RUN,
                "workflowJobRunBackendId": JOB,
                "nameFilter": "build-output",
            }),
        )
        .await;
    assert_eq!(
        camel.json::<serde_json::Value>().await.unwrap()["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn another_job_of_the_run_sees_the_artifact_but_another_run_repository_or_owner_does_not() {
    let server = server().await;
    let uploader = Runner::default(&server);
    uploader.save("shared", b"payload", 1024).await;

    let sibling = Runner::new(&server, OWNER, REPO, RUN, "job-backend-2");
    assert_eq!(
        sibling.list().await.len(),
        1,
        "a later job of the run lists it"
    );
    assert_eq!(sibling.fetch("shared").await.unwrap(), b"payload");

    for (label, stranger) in [
        (
            "another run",
            Runner::new(&server, OWNER, REPO, "run-backend-2", JOB),
        ),
        (
            "another repository",
            Runner::new(&server, OWNER, "456", RUN, JOB),
        ),
        (
            "another owner",
            Runner::new(&server, OTHER_OWNER, REPO, RUN, JOB),
        ),
    ] {
        assert!(stranger.list().await.is_empty(), "{label} lists nothing");
        assert_eq!(
            stranger.fetch("shared").await,
            Err(404),
            "{label} cannot download"
        );
        assert_eq!(
            stranger
                .call("DeleteArtifact", json!({ "name": "shared" }))
                .await
                .status(),
            404,
            "{label} cannot delete"
        );
        // The same name is free there; for another owner of the same repository, which GitHub
        // does not have, only the lookups above are meaningful.
        if label == "another owner" {
            continue;
        }
        stranger.save("shared", b"mine", 1024).await;
        assert_eq!(
            stranger.fetch("shared").await.unwrap(),
            b"mine",
            "{label} has its own"
        );
    }
    assert_eq!(
        uploader.fetch("shared").await.unwrap(),
        b"payload",
        "untouched"
    );
}

#[tokio::test]
async fn a_request_must_name_the_run_and_job_of_the_token() {
    let server = server().await;
    let job = Runner::default(&server);
    job.save("mine", b"x", 1024).await;
    for (label, ids) in [
        (
            "other run",
            json!({
                "workflow_run_backend_id": "run-backend-9",
                "workflow_job_run_backend_id": JOB,
            }),
        ),
        (
            "swapped",
            json!({ "workflow_run_backend_id": JOB, "workflow_job_run_backend_id": RUN }),
        ),
    ] {
        for (method, extra) in [
            ("CreateArtifact", json!({ "name": "evil", "version": 4 })),
            ("FinalizeArtifact", json!({ "name": "mine", "size": "1" })),
            ("ListArtifacts", json!({})),
            ("GetSignedArtifactURL", json!({ "name": "mine" })),
            ("DeleteArtifact", json!({ "name": "mine" })),
        ] {
            let mut body = ids.clone();
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let response = job.call_with(method, &body).await;
            assert_eq!(response.status(), 403, "{method} with {label}");
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap()["code"],
                "permission_denied"
            );
        }
    }
    // Creating and finalizing speak for the token's own job; the run-scoped calls accept the job
    // that uploaded the artifact, which is how the real client addresses it from another job.
    let foreign_job = json!({
        "workflow_run_backend_id": RUN,
        "workflow_job_run_backend_id": "job-backend-9",
    });
    for (method, extra) in [
        ("CreateArtifact", json!({ "name": "evil", "version": 4 })),
        ("FinalizeArtifact", json!({ "name": "mine", "size": "1" })),
    ] {
        let mut body = foreign_job.clone();
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let response = job.call_with(method, &body).await;
        assert_eq!(response.status(), 403, "{method} with another job");
    }
    for method in ["ListArtifacts", "GetSignedArtifactURL"] {
        let mut body = foreign_job.clone();
        body["name"] = json!("mine");
        let response = job.call_with(method, &body).await;
        assert_eq!(response.status(), 200, "{method} with the uploader's job");
    }
    let empty = job.call_with("ListArtifacts", &json!({})).await;
    assert_eq!(empty.status(), 400, "ids are required");
    assert_eq!(job.list().await.len(), 1, "nothing was created or deleted");

    // A token without an Actions.Results scope speaks for no run.
    let claims = json!({ "repository_owner_id": OWNER, "repository_id": REPO, "scp": "Actions.GenericRead:x:y" });
    let bare = Runner {
        token: token(&claims),
        ..Runner::default(&server)
    };
    assert_eq!(bare.call("ListArtifacts", json!({})).await.status(), 403);
}

#[tokio::test]
async fn a_name_is_unique_within_a_run_and_overwrite_deletes_first() {
    let server = server().await;
    let job = Runner::default(&server);
    job.save("dist", b"one", 1024).await;
    let again = job.create("dist").await;
    assert_eq!(again.status(), 409);
    assert_eq!(
        again.json::<serde_json::Value>().await.unwrap()["code"],
        "already_exists"
    );

    // Two uploads of one name in flight are refused as well.
    let first = job.create("pending").await;
    assert_eq!(first.status(), 200);
    assert_eq!(job.create("pending").await.status(), 409);

    // `overwrite: true` of upload-artifact: delete, then create.
    let deleted = job.call("DeleteArtifact", json!({ "name": "dist" })).await;
    assert_eq!(deleted.status(), 200);
    assert_eq!(
        deleted.json::<serde_json::Value>().await.unwrap()["ok"],
        true
    );
    assert_eq!(job.fetch("dist").await, Err(404));
    job.save("dist", b"two", 1024).await;
    assert_eq!(job.fetch("dist").await.unwrap(), b"two");
}

#[tokio::test]
async fn finalizing_is_idempotent_and_needs_an_upload() {
    let server = server().await;
    let job = Runner::default(&server);
    job.save("once", b"abc", 1024).await;
    let retry = job
        .call("FinalizeArtifact", json!({ "name": "once", "size": "3" }))
        .await;
    assert_eq!(retry.status(), 200, "a retry is answered as the first was");
    let unknown = job
        .call(
            "FinalizeArtifact",
            json!({ "name": "never-created", "size": "3" }),
        )
        .await;
    assert_eq!(unknown.status(), 404);
    // Created, but nothing uploaded.
    assert_eq!(job.create("empty").await.status(), 200);
    let empty = job
        .call("FinalizeArtifact", json!({ "name": "empty", "size": "0" }))
        .await;
    assert_eq!(empty.status(), 500, "no parts have been uploaded");
    assert_eq!(
        job.create("empty").await.status(),
        200,
        "the failed upload is gone"
    );
}

#[tokio::test]
async fn bad_requests_are_refused_with_twirp_errors() {
    let server = server().await;
    let job = Runner::default(&server);
    let wrong_version = job
        .call("CreateArtifact", json!({ "name": "a", "version": 3 }))
        .await;
    assert_eq!(wrong_version.status(), 400);
    // toolkit 6.x announces version 7; it is accepted and stored as v4.
    let v7 = job
        .call("CreateArtifact", json!({ "name": "v7", "version": 7 }))
        .await;
    assert_eq!(v7.status(), 200);
    for name in ["", "a\nb"] {
        let response = job
            .call("CreateArtifact", json!({ "name": name, "version": 4 }))
            .await;
        assert_eq!(response.status(), 400, "{name:?}");
    }
    let long = "n".repeat(300);
    assert_eq!(job.create(&long).await.status(), 400);
    assert_eq!(job.call("Frobnicate", json!({})).await.status(), 404);
    let protobuf = job
        .http
        .post(format!("{}/{SERVICE}/ListArtifacts", server.url))
        .bearer_auth(&job.token)
        .header("content-type", "application/protobuf")
        .body(vec![1_u8])
        .send()
        .await
        .unwrap();
    assert_eq!(protobuf.status(), 400);
    let garbage = job
        .http
        .post(format!("{}/{SERVICE}/ListArtifacts", server.url))
        .bearer_auth(&job.token)
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(garbage.status(), 400);
    assert_eq!(
        reqwest::get(format!("{}/artifact-download/nope", server.url))
            .await
            .unwrap()
            .status(),
        404
    );
}

type Captured = Arc<Mutex<Vec<(Method, Uri, HeaderMap, String)>>>;

async fn fake_origin() -> (String, Captured) {
    let captured: Captured = Arc::default();
    let sink = Arc::clone(&captured);
    let origin = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push((method, uri, headers, body));
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"ok":true,"signed_upload_url":"https://github.example/blob"}"#,
                )
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(tokio::spawn(
        async move { axum::serve(listener, origin).await },
    ));
    (url, captured)
}

#[tokio::test]
async fn owners_without_artifacts_are_passed_through_to_github() {
    let (origin, captured) = fake_origin().await;
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("DEFAULT_ACTIONS_RESULTS_URL", &origin),
        ("REQUIRE_OWNER_ALLOWLIST", "true"),
    ])
    .await;
    manage(
        &server,
        Method::PUT,
        "/allowed-owners",
        Some(json!({ "owners": [
            { "id": OWNER, "artifacts": true },
            { "id": OTHER_OWNER, "cache": true, "artifacts": false },
        ] })),
    )
    .await;

    // An owner with the feature is served here: nothing reaches GitHub.
    let ours = Runner::default(&server);
    ours.save("kept", b"data", 1024).await;
    assert!(captured.lock().unwrap().is_empty(), "served locally");

    // Everyone else is GitHub's, whatever the reason: the flag is off, the owner is unknown, the
    // token does not verify or is absent.
    let unknown_owner = "4242";
    let mut strangers = vec![
        (
            "flag off",
            Runner::new(&server, OTHER_OWNER, REPO, RUN, JOB),
        ),
        (
            "unlisted",
            Runner::new(&server, unknown_owner, REPO, RUN, JOB),
        ),
    ];
    let invalid = Runner {
        token: "not-a-jwt".to_owned(),
        ..Runner::default(&server)
    };
    strangers.push(("invalid token", invalid));
    for (label, stranger) in &strangers {
        let response = stranger.create("kept").await;
        assert_eq!(response.status(), 200, "{label}: GitHub's answer");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["signed_upload_url"],
            "https://github.example/blob",
            "{label}: the origin's body"
        );
    }
    let anonymous = reqwest::Client::new()
        .post(format!("{}/{SERVICE}/ListArtifacts", server.url))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 200, "no token: GitHub's answer");
    let seen = captured.lock().unwrap().clone();
    assert_eq!(seen.len(), 4, "every request was forwarded once");
    assert!(seen.iter().all(|(method, uri, ..)| {
        method == Method::POST
            && uri
                .path()
                .starts_with("/twirp/github.actions.results.api.v1.ArtifactService/")
    }));
    assert!(
        seen[0].2["authorization"]
            .to_str()
            .unwrap()
            .starts_with("Bearer "),
        "headers are forwarded"
    );
    assert!(seen[0].3.contains("\"name\":\"kept\""), "body is forwarded");
    // And what GitHub holds never became ours.
    assert_eq!(ours.list().await.len(), 1);
}

#[tokio::test]
async fn without_a_flag_nothing_is_served_even_when_the_allowlist_is_off() {
    let (origin, captured) = fake_origin().await;
    let server = TestServer::with(&[("DEFAULT_ACTIONS_RESULTS_URL", &origin)]).await;
    let job = Runner::default(&server);
    assert_eq!(job.create("a").await.status(), 200);
    assert_eq!(captured.lock().unwrap().len(), 1, "forwarded, not served");
}

#[tokio::test]
async fn cache_requests_of_an_owner_with_the_cache_off_are_refused_while_artifacts_work() {
    let server = server_with_owners(&json!([
        { "id": OWNER, "cache": false, "artifacts": true },
    ]))
    .await;
    let client = server.client_with(&json!({ "repository_owner_id": OWNER }));
    let response = client
        .twirp(
            "GetCacheEntryDownloadURL",
            &json!({ "key": "k", "version": "v1" }),
        )
        .await;
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["msg"],
        "owner not allowed"
    );
    Runner::default(&server).save("art", b"1", 16).await;
}

#[tokio::test]
async fn artifact_events_carry_the_jobs_run_and_job_ids() {
    let server = server().await;
    let job = Runner::default(&server);
    job.save("logs", b"0123456789", 4).await;
    job.fetch("logs").await.unwrap();
    let page = manage_json(&server, "/events?runId=5001").await;
    let events = page["items"].as_array().unwrap();
    let kinds: Vec<_> = events
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["artifact_download", "artifact_upload"], "{page}");
    let upload = &events[1];
    assert_eq!(upload["key"], "logs");
    assert_eq!(upload["bytes"], 10);
    assert_eq!(upload["ownerId"], OWNER);
    assert_eq!(upload["repoId"], REPO);
    assert_eq!(upload["runId"], "5001");
    assert_eq!(upload["jobId"], "6001");
    assert_eq!(
        manage_json(&server, "/events?kind=artifact_upload").await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn retention_caps_the_requested_expiry_by_the_policy() {
    let server = server().await;
    let job = Runner::default(&server);
    let day = |days: i64| {
        chrono::DateTime::from_timestamp_millis(now_ms() + days * DAY_MS)
            .unwrap()
            .to_rfc3339()
    };
    let save_expiring = |name: &'static str, requested: Option<String>| {
        let job = &job;
        async move {
            let mut body = json!({ "name": name, "version": 4 });
            if let Some(requested) = requested {
                body["expires_at"] = requested.into();
            }
            let created = job.call("CreateArtifact", body).await;
            let created: serde_json::Value = created.json().await.unwrap();
            job.upload(created["signed_upload_url"].as_str().unwrap(), b"x", 8)
                .await;
            job.call("FinalizeArtifact", json!({ "name": name, "size": "1" }))
                .await;
        }
    };
    save_expiring("default", None).await;
    save_expiring("short", Some(day(3))).await;
    save_expiring("long", Some(day(90))).await;
    // Whether the artifact expires in `days`, give or take half a day.
    let expires_in = |name: &str, page: &serde_json::Value, days: i64| {
        let item = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == name)
            .unwrap();
        let left = item["expiresAt"].as_i64().unwrap() - item["createdAt"].as_i64().unwrap();
        (left - days * DAY_MS).abs() < HALF_DAY_MS
    };
    let page = manage_json(&server, "/artifacts").await;
    assert!(expires_in("default", &page, 30), "no request: the default");
    assert!(expires_in("short", &page, 3), "sooner is kept");
    assert!(expires_in("long", &page, 30), "later is capped");

    let policies = manage(
        &server,
        Method::PUT,
        "/policies",
        Some(json!({ "items": [
            { "ownerId": OWNER, "artifactRetentionDays": 7 },
            { "ownerId": OWNER, "repoId": "456", "artifactRetentionDays": 1 },
        ] })),
    )
    .await;
    assert_eq!(policies.status(), 200);
    assert_eq!(
        policies.json::<serde_json::Value>().await.unwrap()["items"][1]["artifactRetentionDays"],
        1,
        "stored as given, the owner's before its repository's"
    );
    let other_repo = Runner::new(&server, OWNER, "456", RUN, JOB);
    other_repo.save("a", b"x", 8).await;
    job.call("DeleteArtifact", json!({ "name": "long" })).await;
    save_expiring("long", Some(day(90))).await;
    let capped = manage_json(&server, "/artifacts").await;
    assert!(expires_in("long", &capped, 7), "the owner's policy");
    let repo_page = manage_json(&server, "/artifacts?repoId=456").await;
    assert!(
        expires_in("a", &repo_page, 1),
        "the repository's policy wins"
    );
    let invalid = manage(
        &server,
        Method::PUT,
        "/policies",
        Some(json!({ "items": [{ "artifactRetentionDays": 0 }] })),
    )
    .await;
    assert_eq!(invalid.status(), 400);
}

#[tokio::test]
async fn expired_artifacts_vanish_and_the_cleanup_deletes_their_data() {
    let server = server().await;
    let job = Runner::default(&server);
    job.save("old", b"stale", 8).await;
    job.save("fresh", b"keep", 8).await;
    let row = artifacts::Entity::find()
        .filter(artifacts::COLUMN.name.eq("old"))
        .one(&server.db().pool)
        .await
        .unwrap()
        .unwrap();
    let parts = |folder: &str| format!("{folder}/parts");
    assert!(
        !server
            .adapter()
            .list_folder(&parts(&row.folder_name))
            .await
            .unwrap()
            .is_empty(),
        "stored"
    );
    artifacts::Entity::update_many()
        .col_expr(
            artifacts::Column::ExpiresAt,
            sea_orm::sea_query::Expr::value(now_ms() - 1),
        )
        .filter(artifacts::COLUMN.id.eq(row.id))
        .exec(&server.db().pool)
        .await
        .unwrap();

    assert_eq!(job.fetch("old").await, Err(404), "expired is gone at once");
    assert_eq!(job.list().await.len(), 1);
    assert_eq!(
        manage_json(&server, "/artifacts").await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        manage(
            &server,
            Method::GET,
            &format!("/artifacts/{}/download", row.id),
            None
        )
        .await
        .status(),
        404
    );

    let summary: CleanupSummary = server
        .state
        .cleanup
        .run(Task::Artifacts)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.deleted_artifacts, 1);
    assert!(
        server
            .adapter()
            .list_folder(&parts(&row.folder_name))
            .await
            .unwrap()
            .is_empty(),
        "the data is deleted"
    );
    assert_eq!(job.fetch("fresh").await.unwrap(), b"keep");
    // The name is free again.
    job.save("old", b"new", 8).await;
}

#[tokio::test]
async fn an_expired_artifact_does_not_hold_its_name() {
    let server = server().await;
    let job = Runner::default(&server);
    job.save("name", b"1", 8).await;
    artifacts::Entity::update_many()
        .col_expr(
            artifacts::Column::ExpiresAt,
            sea_orm::sea_query::Expr::value(now_ms() - 1),
        )
        .exec(&server.db().pool)
        .await
        .unwrap();
    job.save("name", b"2", 8).await;
    assert_eq!(job.fetch("name").await.unwrap(), b"2");
}

#[tokio::test]
async fn the_orphaned_storage_cleanup_leaves_artifacts_alone() {
    let server = server().await;
    let job = Runner::default(&server);
    job.save("precious", b"bytes", 8).await;
    let (mut summary, mut failures) = (CleanupSummary::default(), Vec::new());
    reconcile_orphaned_storage(
        server.storage(),
        Duration::ZERO,
        now_ms() + DAY_MS,
        &mut summary,
        &mut failures,
    )
    .await
    .unwrap();
    assert_eq!(summary.deleted_folders, 0, "{summary:?}");
    assert_eq!(job.fetch("precious").await.unwrap(), b"bytes");
}

#[tokio::test]
async fn the_management_api_lists_downloads_and_deletes_artifacts() {
    let server = server().await;
    let job = Runner::default(&server);
    let data = b"zip-bytes-0123456789".to_vec();
    let id: i64 = job.save("report", &data, 8).await.parse().unwrap();
    let other_run = Runner::new(&server, OWNER, REPO, "run-backend-2", JOB);
    other_run.save("report", b"other", 8).await;
    let elsewhere = Runner::new(&server, OTHER_OWNER, "456", RUN, JOB);
    elsewhere.save("other-owner", b"o", 8).await;

    let unauthorized = reqwest::get(format!("{}/management-api/artifacts", server.url))
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);

    let all = manage_json(&server, "/artifacts").await;
    assert_eq!(all["items"].as_array().unwrap().len(), 3, "{all}");
    assert_eq!(all["items"][0]["name"], "other-owner", "newest first");
    let item = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"].as_i64() == Some(id))
        .unwrap();
    assert_eq!(item["ownerId"], OWNER);
    assert_eq!(item["repoId"], REPO);
    assert_eq!(item["runId"], "5001", "the numeric run id of the token");
    assert_eq!(item["jobId"], "6001");
    assert_eq!(item["runBackendId"], RUN);
    assert_eq!(item["jobBackendId"], JOB);
    assert_eq!(item["sizeBytes"], 20);
    assert_eq!(item["digest"], "sha256:abc123");
    assert_eq!(item["version"], 4);
    assert!(item["expiresAt"].as_i64().unwrap() > item["createdAt"].as_i64().unwrap());
    assert!(
        item.get("downloadId").is_none(),
        "the download secret is never listed"
    );

    let by_run = manage_json(
        &server,
        &format!("/artifacts?ownerId={OWNER}&repoId={REPO}&runBackendId={RUN}"),
    )
    .await;
    assert_eq!(by_run["items"].as_array().unwrap().len(), 1);
    let by_owner = manage_json(&server, &format!("/artifacts?ownerId={OTHER_OWNER}")).await;
    assert_eq!(by_owner["items"][0]["name"], "other-owner");
    let paged = manage_json(&server, "/artifacts?limit=2").await;
    assert_eq!(paged["items"].as_array().unwrap().len(), 2);
    let next = paged["nextCursor"].as_str().unwrap();
    let rest = manage_json(&server, &format!("/artifacts?limit=2&cursor={next}")).await;
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert!(rest["nextCursor"].is_null());
    assert_eq!(
        manage(&server, Method::GET, "/artifacts?cursor=x", None)
            .await
            .status(),
        400
    );

    let download = manage(
        &server,
        Method::GET,
        &format!("/artifacts/{id}/download"),
        None,
    )
    .await;
    assert_eq!(download.status(), 200);
    assert_eq!(download.headers()["content-type"], "application/zip");
    assert_eq!(download.headers()["content-length"], "20");
    assert_eq!(
        download.headers()["content-disposition"],
        "attachment; filename=\"report.zip\""
    );
    assert_eq!(download.bytes().await.unwrap().to_vec(), data);
    assert_eq!(
        manage(&server, Method::GET, "/artifacts/999999/download", None)
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn the_management_api_deletes_an_artifact_and_audits_it() {
    let server = server().await;
    let job = Runner::default(&server);
    let id: i64 = job
        .save("report", b"zip-bytes-0123456789", 8)
        .await
        .parse()
        .unwrap();
    let other_run = Runner::new(&server, OWNER, REPO, "run-backend-2", JOB);
    other_run.save("report", b"other", 8).await;

    let deleted = manage(&server, Method::DELETE, &format!("/artifacts/{id}"), None).await;
    assert_eq!(deleted.status(), 200);
    assert_eq!(
        deleted.json::<serde_json::Value>().await.unwrap(),
        json!({ "id": id, "deletedBytes": 20 })
    );
    assert_eq!(job.fetch("report").await, Err(404), "gone for the job too");
    assert_eq!(
        manage(&server, Method::DELETE, &format!("/artifacts/{id}"), None)
            .await
            .status(),
        404
    );
    assert_eq!(
        other_run.fetch("report").await.unwrap(),
        b"other",
        "other runs are untouched"
    );

    let audit = manage_json(&server, "/audit?limit=5").await;
    let row = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["action"] == "delete_artifact")
        .unwrap();
    assert_eq!(row["deletedEntries"], 1);
    assert_eq!(row["deletedBytes"], 20);
    assert_eq!(row["filter"]["name"], "report");
    assert_eq!(row["filter"]["repoId"], REPO);
    assert_eq!(row["actor"], "api");
}

#[tokio::test]
async fn usage_counts_artifact_bytes_apart_from_the_cache() {
    let server = server().await;
    Runner::default(&server).save("a", &[0_u8; 100], 64).await;
    Runner::new(&server, OWNER, "456", RUN, JOB)
        .save("b", &[0_u8; 50], 64)
        .await;
    // A cache entry of the same owner.
    server
        .client_with(&json!({ "repository_owner_id": OWNER }))
        .save("cache-key", &[0_u8; 7], 64)
        .await;
    let by_owner = manage_json(&server, "/usage").await;
    assert_eq!(by_owner["totalBytes"], 7, "the cache alone");
    assert_eq!(by_owner["totalArtifactBytes"], 150);
    assert_eq!(by_owner["items"][0]["ownerId"], OWNER);
    assert_eq!(by_owner["items"][0]["bytes"], 7);
    assert_eq!(by_owner["items"][0]["artifacts"], 2);
    assert_eq!(by_owner["items"][0]["artifactBytes"], 150);
    let by_repo = manage_json(&server, "/usage?groupBy=repo").await;
    let artifact_only = by_repo["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["repoId"] == "456")
        .unwrap();
    assert_eq!(
        artifact_only["entries"], 0,
        "a repository with artifacts and no cache"
    );
    assert_eq!(artifact_only["artifactBytes"], 50);
    let by_scope = manage_json(&server, "/usage?groupBy=scope").await;
    assert!(
        by_scope["items"][0].get("artifactBytes").is_none(),
        "scopes have no artifacts"
    );
    assert_eq!(by_scope["totalArtifactBytes"], 0);
    let one = manage_json(&server, &format!("/usage?ownerId={OWNER}&repoId=456")).await;
    assert_eq!(one["totalArtifactBytes"], 50);
}

#[tokio::test]
async fn artifacts_are_refused_once_their_bytes_reach_the_storage_budget() {
    let server = TestServer::with(&[
        ("MANAGEMENT_API_KEY", "secret"),
        ("CACHE_MAX_SIZE_BYTES", "10"),
    ])
    .await;
    let response = manage(
        &server,
        Method::PUT,
        "/allowed-owners",
        Some(json!({ "owners": [{ "id": OWNER, "artifacts": true }] })),
    )
    .await;
    assert_eq!(response.status(), 200);
    let job = Runner::default(&server);
    job.save("first", &[7_u8; 12], 12).await;
    let refused = job.create("second").await;
    assert_eq!(refused.status(), 429);
    assert_eq!(
        refused.json::<serde_json::Value>().await.unwrap()["code"],
        "resource_exhausted"
    );
    job.call("DeleteArtifact", json!({ "name": "first" })).await;
    assert_eq!(job.create("second").await.status(), 200, "room again");
}
