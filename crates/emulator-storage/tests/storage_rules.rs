#![allow(unused_crate_dependencies)]

use std::collections::BTreeMap;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use common::{Documents, MULTIPART, Reply, get, multipart, put, router, send};
use emulator_rules::Value as RulesValue;
use googletest::prelude::*;
use rstest::rstest;
use serde_json::{Value, json};

mod common;

async fn set_rules(router: &Router, files: Value) -> Reply {
    let body = json!({ "rules": { "files": files } }).to_string();
    // The SDK sends no credentials here.
    common::send_with_auth(router, None, Method::PUT, "/internal/setRules", &[], body).await
}

/// Loads rules version 2 with these statements inside `match /b/{bucket}/o`.
async fn load(router: &Router, statements: &str) {
    let reply = set_rules(
        router,
        json!([{ "name": "storage.rules", "content": rules(statements) }]),
    );
    let reply = reply.await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
}

fn rules(statements: &str) -> String {
    format!(
        "rules_version = '2'; service firebase.storage {{ match /b/{{bucket}}/o {{ {statements} \
         }} }}"
    )
}

/// The header of a user, with the token that `@firebase/rules-unit-testing` makes.
fn user(claims: &Value) -> String {
    let mut payload = json!({ "sub": "alice", "aud": "demo", "iat": 0, "exp": 3600 });
    for (name, value) in claims.as_object().unwrap() {
        payload[name] = value.clone();
    }
    let encode = |json: &Value| BASE64_URL_SAFE_NO_PAD.encode(json.to_string());
    let header = json!({ "alg": "none", "type": "JWT" });
    format!("Firebase {}.{}.", encode(&header), encode(&payload))
}

/// Sends a request as `auth`, or signed out when that is empty.
async fn send_as(router: &Router, auth: &str, method: Method, uri: &str, body: &str) -> Reply {
    let auth = Some(auth).filter(|auth| !auth.is_empty());
    let (headers, body) = match method {
        Method::POST => (&MULTIPART[..], multipart(&json!({}), body)),
        _ => (&[][..], body.to_owned()),
    };
    common::send_with_auth(router, auth, method, uri, headers, body).await
}

const OBJECT: &str = "/v0/b/bucket/o/x";
const UPLOAD: &str = "/v0/b/bucket/o?name=x";

#[gtest]
#[tokio::test]
async fn without_rules_only_the_owner_has_access() {
    let router = router();
    put(&router, "x", "data").await;
    for auth in ["", &user(&json!({}))] {
        for (method, uri) in [
            (Method::GET, OBJECT),
            (Method::GET, "/v0/b/bucket/o?delimiter=/"),
            (Method::POST, UPLOAD),
            (Method::PATCH, OBJECT),
            (Method::DELETE, OBJECT),
        ] {
            let reply = send_as(&router, auth, method, uri, "").await;
            expect_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}");
            let message = reply.json()["error"]["message"].to_string();
            expect_that!(message, contains_substring("/internal/setRules"));
        }
    }
    let reply = send_as(&router, "Bearer owner", Method::GET, OBJECT, "").await;
    expect_eq!(reply.status, StatusCode::OK);
}

#[rstest]
#[case::no_scheme("owner")]
#[case::other_scheme("Basic owner")]
#[case::empty("Firebase ")]
#[case::not_a_token("Firebase abc")]
#[case::not_base64("Firebase a.*.")]
#[case::not_json("Firebase e30.YWJj.")]
#[case::no_subject("Firebase e30.e30.")]
#[case::four_parts("Firebase e30.eyJzdWIiOiJhIn0.a.b")]
#[tokio::test]
async fn undecodable_credentials_are_not_signed_out(#[case] auth: &str) {
    let router = router();
    load(&router, "match /{all=**} { allow read, write; }").await;
    put(&router, "x", "data").await;
    for (method, uri) in [
        (Method::GET, OBJECT),
        (Method::GET, "/v0/b/bucket/o?delimiter=/"),
        (Method::POST, UPLOAD),
        (Method::PATCH, OBJECT),
        (Method::DELETE, OBJECT),
    ] {
        let reply = send_as(&router, auth, method, uri, "").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}");
    }
}

#[gtest]
#[tokio::test]
async fn every_operation_has_its_own_method() {
    let router = router();
    for method in ["get", "list", "create", "update", "delete"] {
        send(&router, Method::POST, "/internal/reset", &[], "").await;
        put(&router, "x", "data").await;
        load(&router, &format!("match /{{all=**}} {{ allow {method}; }}")).await;
        let allowed = |granted: bool, status| match granted {
            true => status,
            false => StatusCode::FORBIDDEN,
        };
        for (operation, http_method, uri, ok) in [
            ("get", Method::GET, OBJECT, StatusCode::OK),
            (
                "get",
                Method::GET,
                "/v0/b/bucket/o/x?alt=media",
                StatusCode::OK,
            ),
            (
                "get",
                Method::GET,
                "/v0/b/bucket/o/none",
                StatusCode::NOT_FOUND,
            ),
            (
                "list",
                Method::GET,
                "/v0/b/bucket/o?delimiter=/",
                StatusCode::OK,
            ),
            (
                "create",
                Method::POST,
                "/v0/b/bucket/o?name=new",
                StatusCode::OK,
            ),
            // An overwrite needs both `create` and `update`.
            ("none", Method::POST, UPLOAD, StatusCode::OK),
            ("update", Method::PATCH, OBJECT, StatusCode::OK),
            (
                "update",
                Method::PATCH,
                "/v0/b/bucket/o/none",
                StatusCode::NOT_FOUND,
            ),
            (
                "delete",
                Method::DELETE,
                "/v0/b/bucket/o/none",
                StatusCode::NOT_FOUND,
            ),
            ("delete", Method::DELETE, OBJECT, StatusCode::NO_CONTENT),
        ] {
            let reply = send_as(&router, "", http_method.clone(), uri, "").await;
            let expected = allowed(operation == method, ok);
            expect_eq!(reply.status, expected, "'{method}' for {http_method} {uri}");
        }
    }
    send(&router, Method::POST, "/internal/reset", &[], "").await;
    load(&router, "match /x { allow create, update; }").await;
    for _ in 0..2 {
        let reply = send_as(&router, "", Method::POST, UPLOAD, "data").await;
        expect_eq!(reply.status, StatusCode::OK);
    }
}

#[gtest]
#[tokio::test]
async fn denied_changes_change_nothing() {
    let router = router();
    let before = put(&router, "x", "data").await.json();
    load(&router, "match /x { allow get; }").await;
    let patch = json!({ "contentType": "a/b" }).to_string();
    for (method, uri, body) in [
        (Method::POST, UPLOAD, "other"),
        (Method::PATCH, OBJECT, &patch),
        (Method::DELETE, OBJECT, ""),
    ] {
        let reply = send_as(&router, "", method, uri, body).await;
        expect_eq!(reply.status, StatusCode::FORBIDDEN);
    }
    expect_eq!(get(&router, OBJECT).await.json(), before);
}

/// Conditions for an upload of `data` by alice over an existing object with the same data.
#[rstest]
#[case("request.auth.uid == 'alice' && request.auth.token.role == 'editor'")]
#[case("request.auth.token.sub == request.auth.uid")]
#[case("request.path == /b/bucket/o/dir/x")]
#[case("request.method in ['create', 'update']")]
#[case("request.params.name == 'dir/x'")]
#[case("resource.name == 'dir/x' && resource.bucket == bucket")]
#[case("resource.size == 4 && resource.size is int")]
#[case("resource.contentType.matches('text/.*')")]
#[case("resource.metadata.size() == 0")]
#[case("!('contentLanguage' in resource)")]
#[case("resource.metageneration == 1 && resource.generation is int")]
#[case("resource.timeCreated <= request.time && resource.updated == resource.timeCreated")]
#[case("resource.timeCreated > request.time - duration.value(1, 'm')")]
#[case("resource.md5Hash == request.resource.md5Hash")]
#[case("resource.crc32c == request.resource.crc32c")]
#[case("resource.etag is string && resource.etag != request.resource.etag")]
#[case("request.resource.generation > resource.generation")]
#[case("request.resource.size == 4 && request.resource.contentType == 'text/plain'")]
#[tokio::test]
async fn conditions_see_the_request_and_both_resources(#[case] condition: &str) {
    let router = router();
    put(&router, "dir/x", "data").await;
    let auth = user(&json!({ "role": "editor" }));
    let uri = "/v0/b/bucket/o?name=dir%2Fx";
    for (condition, status) in [
        (condition.to_owned(), StatusCode::OK),
        (format!("!({condition})"), StatusCode::FORBIDDEN),
    ] {
        load(
            &router,
            &format!("match /dir/{{name}} {{ allow write: if {condition}; }}"),
        )
        .await;
        let reply = send_as(&router, &auth, Method::POST, uri, "data").await;
        assert_eq!(reply.status, status, "{condition}: {:?}", reply.body);
    }
}

#[gtest]
#[tokio::test]
async fn a_metadata_update_keeps_the_generation_and_the_data() {
    let router = router();
    put(&router, "x", "data").await;
    load(
        &router,
        "match /x { allow update: if request.resource.generation == resource.generation
           && request.resource.md5Hash == resource.md5Hash
           && request.resource.metadata.color == 'red' && !('color' in resource.metadata); }",
    )
    .await;
    let red = json!({ "metadata": { "color": "red" } }).to_string();
    let reply = send_as(&router, "", Method::PATCH, OBJECT, &red).await;
    expect_eq!(reply.status, StatusCode::OK);
    let reply = send_as(&router, "", Method::PATCH, OBJECT, &red).await;
    expect_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[gtest]
#[tokio::test]
async fn a_download_token_replaces_permission_for_the_data_only() {
    let router = router();
    let token = put(&router, "x", "data").await.json()["downloadTokens"].clone();
    let token = token.as_str().unwrap();
    for (uri, status) in [
        (format!("{OBJECT}?alt=media&token={token}"), StatusCode::OK),
        (
            format!("{OBJECT}?alt=media&token=wrong"),
            StatusCode::FORBIDDEN,
        ),
        (format!("{OBJECT}?alt=media&token="), StatusCode::FORBIDDEN),
        (format!("{OBJECT}?token={token}"), StatusCode::FORBIDDEN),
    ] {
        let reply = send_as(&router, "", Method::GET, &uri, "").await;
        expect_eq!(reply.status, status, "{uri}");
    }
}

#[gtest]
#[tokio::test]
async fn a_listing_is_judged_by_its_folder() {
    let router = router();
    load(
        &router,
        "match /folders/a/{all=**} { allow list; }
         match /limited { allow list: if request.params.maxResults == '5'; }",
    )
    .await;
    for (query, status) in [
        ("prefix=folders/a/&delimiter=/", StatusCode::OK),
        ("prefix=folders/a/deep/er/&delimiter=/", StatusCode::OK),
        ("prefix=folders/a/de&delimiter=/", StatusCode::OK),
        ("prefix=folders/b/&delimiter=/", StatusCode::FORBIDDEN),
        ("prefix=&delimiter=/", StatusCode::FORBIDDEN),
        // Would also return `folders/ab`.
        ("prefix=folders/a&delimiter=/", StatusCode::FORBIDDEN),
        // Would return more than the folder.
        ("prefix=folders/a/", StatusCode::FORBIDDEN),
        ("prefix=limited/&delimiter=/&maxResults=5", StatusCode::OK),
        ("prefix=limited/&delimiter=/", StatusCode::FORBIDDEN),
    ] {
        let uri = format!("/v0/b/bucket/o?{query}");
        let reply = send_as(&router, "", Method::GET, &uri, "").await;
        expect_eq!(reply.status, status, "{query}");
    }
}

#[gtest]
#[tokio::test]
async fn a_resumable_upload_is_judged_at_the_end_as_whoever_started_it() {
    let router = router();
    load(
        &router,
        "match /x { allow create: if request.auth.uid == 'alice' && request.resource.size == 6; }",
    )
    .await;
    for (second, status) in [("def", StatusCode::OK), ("defg", StatusCode::FORBIDDEN)] {
        send(&router, Method::POST, "/internal/reset", &[], "").await;
        let alice = user(&json!({}));
        let start = [
            ("x-goog-upload-protocol", "resumable"),
            ("x-goog-upload-command", "start"),
        ];
        let reply =
            common::send_with_auth(&router, Some(&alice), Method::POST, UPLOAD, &start, "{}").await;
        expect_eq!(reply.status, StatusCode::OK);
        let url = reply.header("x-goog-upload-url").to_owned();
        for (command, offset, data, status) in [
            ("upload", "0", "abc", StatusCode::OK),
            ("upload, finalize", "3", second, status),
        ] {
            let headers = [
                ("x-goog-upload-command", command),
                ("x-goog-upload-offset", offset),
            ];
            let data = data.to_owned();
            let reply = common::send_with_auth(&router, None, Method::POST, &url, &headers, data);
            expect_eq!(reply.await.status, status);
        }
        let stored = get(&router, OBJECT).await.status == StatusCode::OK;
        expect_eq!(stored, status == StatusCode::OK);
    }
}

#[gtest]
#[tokio::test]
async fn rules_read_firestore_in_the_project_of_the_token() {
    let member = RulesValue::map([("clubs", RulesValue::list(["chess".into()]))]);
    let documents = BTreeMap::from([(
        "demo/databases/(default)/documents/users/alice".to_owned(),
        member,
    )]);
    let router = emulator_storage::router(Documents(documents), Default::default());
    load(
        &router,
        "function user() {
           return firestore.get(/databases/(default)/documents/users/$(request.auth.uid)).data;
         }
         match /{club}/{name} { allow create: if club in user().clubs; }
         match /open {
           allow create: if !firestore.exists(/databases/(default)/documents/users/bob);
         }",
    )
    .await;
    for (auth, name, status) in [
        (user(&json!({})), "chess/x", StatusCode::OK),
        (user(&json!({})), "golf/x", StatusCode::FORBIDDEN),
        (
            user(&json!({ "sub": "bob" })),
            "chess/x",
            StatusCode::FORBIDDEN,
        ),
        (
            user(&json!({ "aud": "other" })),
            "chess/x",
            StatusCode::FORBIDDEN,
        ),
        (user(&json!({ "aud": "other" })), "open", StatusCode::OK),
        // A failed lookup is not a missing document.
        (
            user(&json!({ "aud": "broken" })),
            "open",
            StatusCode::FORBIDDEN,
        ),
    ] {
        send(&router, Method::POST, "/internal/reset", &[], "").await;
        let uri = format!("/v0/b/bucket/o?name={name}");
        let reply = send_as(&router, &auth, Method::POST, &uri, "x").await;
        expect_eq!(reply.status, status, "{name}: {:?}", reply.body);
    }
}

#[gtest]
#[tokio::test]
async fn rules_can_be_set_per_bucket_and_a_bad_set_changes_nothing() {
    let router = router();
    let open = rules("match /{all=**} { allow read; }");
    let closed = rules("match /{all=**} { allow read: if false; }");
    let reply = set_rules(
        &router,
        json!([
            { "name": "a.rules", "content": open, "resource": "a" },
            { "name": "b.rules", "content": closed, "resource": "b" },
        ]),
    )
    .await;
    expect_eq!(reply.status, StatusCode::OK);

    let expect_access = async || {
        for (bucket, status) in [
            ("a", StatusCode::NOT_FOUND),
            ("b", StatusCode::FORBIDDEN),
            ("other", StatusCode::FORBIDDEN),
        ] {
            let uri = format!("/v0/b/{bucket}/o/x");
            let reply = send_as(&router, "", Method::GET, &uri, "").await;
            expect_eq!(reply.status, status, "{bucket}");
        }
    };
    expect_access().await;

    let broken = json!({ "name": "x.rules", "content": "service firebase.storage {\n  oops }" });
    for (files, message) in [
        (json!([]), "empty"),
        (json!("text"), "Invalid request body"),
        (json!([{ "name": "x" }]), "Invalid request body"),
        (json!([broken]), "x.rules: L2:3 "),
        (json!([{ "content": open }, broken]), "x.rules: L2:3 "),
        (
            json!([{ "content": open }, { "content": open }]),
            "same bucket",
        ),
    ] {
        let reply = set_rules(&router, files).await;
        expect_eq!(reply.status, StatusCode::BAD_REQUEST);
        let text = reply.json()["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        expect_that!(text, contains_substring(message));
    }
    // Neither a bad set nor a reset changes the loaded rules.
    send(&router, Method::POST, "/internal/reset", &[], "").await;
    expect_access().await;
}

/// Rules do not cover the API of server SDKs, so it must not serve anyone else.
#[rstest]
#[case::list(Method::GET, "/b/bucket/o")]
#[case::metadata(Method::GET, "/b/bucket/o/x")]
#[case::data(Method::GET, "/download/storage/v1/b/bucket/o/x?alt=media")]
#[case::update(Method::PATCH, "/storage/v1/b/bucket/o/x")]
#[case::upload(
    Method::POST,
    "/upload/storage/v1/b/bucket/o?uploadType=multipart&name=y"
)]
#[case::resumable(
    Method::POST,
    "/upload/storage/v1/b/bucket/o?uploadType=resumable&name=y"
)]
#[case::delete(Method::DELETE, "/storage/v1/b/bucket/o/x")]
#[tokio::test]
async fn the_server_api_is_for_the_owner(#[case] method: Method, #[case] uri: &str) {
    let router = router();
    put(&router, "x", "data").await;
    let request = async |auth: Option<&str>, header: Option<(&str, &str)>| {
        let mut headers = vec![("content-type", "multipart/related; boundary=b42")];
        headers.extend(header);
        let body = match method {
            Method::POST if uri.contains("multipart") => multipart(&json!({}), "data"),
            _ => "{}".to_owned(),
        };
        let reply =
            common::send_with_auth(&router, auth, method.clone(), uri, &headers, body).await;
        reply.status
    };

    let user = user(&json!({ "admin": true }));
    let origin = ("origin", "http://localhost:5173");
    for (auth, header, status) in [
        (Some(user.as_str()), None, StatusCode::FORBIDDEN),
        (Some(user.as_str()), Some(origin), StatusCode::FORBIDDEN),
        (None, Some(origin), StatusCode::FORBIDDEN),
        (
            None,
            Some(("sec-fetch-site", "same-site")),
            StatusCode::FORBIDDEN,
        ),
        (Some("Bearer x"), None, StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(request(auth, header).await, status, "{auth:?} {header:?}");
    }
    assert_eq!(
        get(&router, "/v0/b/bucket/o/y").await.status,
        StatusCode::NOT_FOUND
    );

    // Like the SDKs, which send no credentials to an emulator.
    let allowed = request(None, None).await;
    assert!(allowed.is_success(), "{allowed}");
}

/// An upload keeps the caller that started it.
#[gtest]
#[tokio::test]
async fn the_server_api_does_not_finish_uploads_of_clients_as_the_owner() {
    let router = router();
    let headers = [
        ("x-goog-upload-protocol", "resumable"),
        ("x-goog-upload-command", "start"),
    ];
    let started = common::send_with_auth(&router, None, Method::POST, UPLOAD, &headers, "{}").await;
    assert_eq!(started.status, StatusCode::OK);
    let url = started
        .header("x-goog-upload-url")
        .replace("/v0/", "/upload/storage/v1/");
    let url = url.strip_prefix("http://storage.test:9199").unwrap();
    let reply = common::send_with_auth(&router, None, Method::PUT, url, &[], "data").await;
    expect_eq!(reply.status, StatusCode::FORBIDDEN);
    expect_eq!(get(&router, OBJECT).await.status, StatusCode::NOT_FOUND);
}
