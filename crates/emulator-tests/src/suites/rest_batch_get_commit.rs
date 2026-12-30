//! REST `:batchGet` and `:commit`, and CORS, as used by the Firebase client SDK in browsers.

use axum::body::Body;
use googleapis::fields;
use googletest::prelude::*;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use rstest::rstest;
use serde_json::{Value, json};
use tonic::Code;

use crate::harness::{
    builders::doc_path,
    client::TestDb,
    env::{DATABASE_ROOT, DOCUMENTS_ROOT, TestEnv},
    matchers::assert_status_code,
};

const ORIGIN: &str = "http://localhost:5173";

/// Sends `body` the way the client SDK does: JSON declared as `text/plain`, with an API key.
async fn call(db: &TestDb, verb: &str, body: Value) -> (StatusCode, Value) {
    let (status, bytes) = db
        .http_raw_body(
            Method::POST,
            &format!("/v1/{DOCUMENTS_ROOT}:{verb}?key=fake"),
            Some("text/plain"),
            body.to_string(),
        )
        .await;
    (status, serde_json::from_slice(&bytes).expect("JSON answer"))
}

#[gtest]
#[tokio::test]
async fn commit_applies_every_kind_of_write() {
    let mut db = TestEnv::new().build_db();
    db.put("c/gone", fields!({ "v": 1i64 })).await.unwrap();
    db.put("c/read", fields!({ "v": 1i64 })).await.unwrap();

    let (status, res) = call(
        &db,
        "commit",
        json!({ "writes": [
            {
                "update": { "name": doc_path("c/a"), "fields": {
                    "n": { "integerValue": "1" },
                    "list": { "arrayValue": { "values": [{ "stringValue": "x" }] } }
                } },
                "currentDocument": { "exists": false }
            },
            {
                "update": { "name": doc_path("c/a"), "fields": { "b": { "booleanValue": true } } },
                "updateMask": { "fieldPaths": ["b"] },
                "updateTransforms": [
                    { "fieldPath": "n", "increment": { "integerValue": "2" } },
                    { "fieldPath": "at", "setToServerValue": "REQUEST_TIME" },
                    { "fieldPath": "list", "appendMissingElements":
                        { "values": [{ "stringValue": "x" }, { "stringValue": "y" }] } }
                ]
            },
            {
                "update": { "name": doc_path("c/a") },
                "updateMask": {},
                "updateTransforms": [
                    { "fieldPath": "at2", "setToServerValue": 1 },
                    { "fieldPath": "list", "removeAllFromArray":
                        { "values": [{ "stringValue": "x" }] } }
                ]
            },
            { "delete": doc_path("c/gone") },
            { "verify": doc_path("c/read"), "currentDocument": { "exists": true } }
        ] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let time = &res["commitTime"];
    expect_true!(time.is_string());
    let results = res["writeResults"].as_array().unwrap();
    assert_eq!(results.len(), 5);
    expect_eq!(results[0], json!({ "updateTime": time }));
    expect_eq!(
        results[1]["transformResults"],
        json!([{ "integerValue": "3" }, { "timestampValue": time }, { "nullValue": null }])
    );
    expect_eq!(results[3], json!({}));

    let (_, docs) = call(&db, "batchGet", json!({ "documents": [doc_path("c/a")] })).await;
    expect_eq!(
        docs[0]["found"]["fields"],
        json!({
            "n": { "integerValue": "3" },
            "b": { "booleanValue": true },
            "list": { "arrayValue": { "values": [{ "stringValue": "y" }] } },
            "at": { "timestampValue": time },
            "at2": { "timestampValue": time }
        })
    );
    assert_status_code(db.get("c/gone").await, Code::NotFound);
}

#[gtest]
#[tokio::test]
async fn commit_is_atomic_and_reports_failed_preconditions() {
    let mut db = TestEnv::new().build_db();
    let old = db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
    db.put("c/a", fields!({ "v": 2i64 })).await.unwrap();
    let old_time = serde_json::to_value(old.update_time).unwrap();

    for (precondition, code, name) in [
        (
            json!({ "updateTime": old_time }),
            400,
            "FAILED_PRECONDITION",
        ),
        (json!({ "exists": false }), 409, "ALREADY_EXISTS"),
    ] {
        let (status, res) = call(
            &db,
            "commit",
            json!({ "writes": [
                { "update": { "name": doc_path("c/sibling") } },
                { "delete": doc_path("c/a"), "currentDocument": precondition }
            ] }),
        )
        .await;
        expect_eq!(status.as_u16(), code);
        expect_eq!(res["error"]["code"], code);
        expect_eq!(res["error"]["status"], name);
        expect_true!(res["error"]["message"].is_string());
    }
    assert_status_code(db.get("c/sibling").await, Code::NotFound);
}

#[gtest]
#[tokio::test]
async fn transactions_begun_over_grpc_can_read_and_commit() {
    let mut db = TestEnv::new().build_db();
    db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
    let txn = db.begin_rw_txn().await.unwrap();
    // `Value` serializes `bytesValue` as the base64 that `transaction` needs.
    let id = serde_json::to_value(googleapis::google::firestore::v1::Value::bytes(
        txn.id().to_vec(),
    ))
    .unwrap()["bytesValue"]
        .clone();

    let (status, docs) = call(
        &db,
        "batchGet",
        json!({ "documents": [doc_path("c/a")], "transaction": id }),
    )
    .await;
    expect_eq!(status, StatusCode::OK);
    expect_eq!(docs[0]["found"]["name"], doc_path("c/a"));

    let commit = json!({ "writes": [{ "delete": doc_path("c/a") }], "transaction": id });
    let (status, res) = call(&db, "commit", commit.clone()).await;
    expect_eq!(status, StatusCode::OK, "{res}");
    assert_status_code(db.get("c/a").await, Code::NotFound);
    // The transaction is over.
    let (status, _) = call(&db, "commit", commit).await;
    expect_eq!(status, StatusCode::BAD_REQUEST);
}

#[gtest]
#[tokio::test]
async fn batch_get_returns_found_and_missing_once_each() {
    let mut db = TestEnv::new().build_db();
    let first = db
        .put("c/a", fields!({ "v": 1i64, "w": 1i64 }))
        .await
        .unwrap();
    db.put("c/a", fields!({ "v": 2i64, "w": 2i64 }))
        .await
        .unwrap();

    let (status, docs) = call(
        &db,
        "batchGet",
        json!({
            "documents": [doc_path("c/a"), doc_path("c/none"), doc_path("c/a")],
            "mask": { "fieldPaths": ["v"] }
        }),
    )
    .await;
    expect_eq!(status, StatusCode::OK);
    let docs = docs.as_array().unwrap();
    assert_eq!(docs.len(), 2, "duplicate names are elided");
    expect_eq!(docs[0]["found"]["name"], doc_path("c/a"));
    expect_eq!(
        docs[0]["found"]["fields"],
        json!({ "v": { "integerValue": "2" } })
    );
    expect_eq!(docs[1]["missing"], doc_path("c/none"));
    expect_true!(docs.iter().all(|doc| doc["readTime"].is_string()));

    let read_time = serde_json::to_value(first.update_time).unwrap();
    let (_, docs) = call(
        &db,
        "batchGet",
        json!({ "documents": [doc_path("c/a")], "readTime": read_time }),
    )
    .await;
    expect_eq!(docs[0]["found"]["fields"]["v"]["integerValue"], "1");
    expect_eq!(docs[0]["readTime"], read_time);

    expect_eq!(
        call(&db, "batchGet", json!({})).await,
        (StatusCode::OK, json!([]))
    );
}

#[rstest]
#[case::other_database("commit", json!({ "database": "projects/x/databases/y" }), 400)]
#[case::unknown_field("commit", json!({ "write": [] }), 400)]
#[case::unknown_document_field(
    "commit",
    json!({ "writes": [{ "update": { "name": doc_path("c/a"), "field": {} } }] }),
    400
)]
#[case::two_operations(
    "commit",
    json!({ "writes": [{ "delete": doc_path("c/a"), "verify": doc_path("c/a") }] }),
    400
)]
#[case::two_transforms(
    "commit",
    json!({ "writes": [{ "update": { "name": doc_path("c/a") }, "updateTransforms": [
        { "fieldPath": "a", "setToServerValue": "REQUEST_TIME", "increment": { "integerValue": "1" } }
    ] }] }),
    400
)]
#[case::unknown_server_value(
    "commit",
    json!({ "writes": [{ "update": { "name": doc_path("c/a") }, "updateTransforms": [
        { "fieldPath": "a", "setToServerValue": "NOW" }
    ] }] }),
    400
)]
#[case::write_to_other_database(
    "commit",
    json!({ "writes": [{ "delete": "projects/x/databases/y/documents/c/a" }] }),
    400
)]
#[case::malformed_transaction("commit", json!({ "transaction": "AAAA" }), 400)]
#[case::read_from_other_database(
    "batchGet",
    json!({ "documents": ["projects/x/databases/y/documents/c/a"] }),
    400
)]
#[case::malformed_name("batchGet", json!({ "documents": ["c/a"] }), 400)]
#[case::two_selectors(
    "batchGet",
    json!({ "transaction": "AAAA", "readTime": "2024-01-01T00:00:00Z" }),
    400
)]
#[case::new_transaction("batchGet", json!({ "newTransaction": {} }), 501)]
#[case::request_options("commit", json!({ "requestOptions": {} }), 501)]
#[tokio::test]
async fn invalid_requests_are_refused(
    #[case] verb: &str,
    #[case] body: Value,
    #[case] expected: u16,
) {
    let db = TestEnv::new().build_db();
    let (status, res) = call(&db, verb, body).await;
    assert_eq!(status.as_u16(), expected, "{res}");
    assert_eq!(res["error"]["code"], expected);
}

#[gtest]
#[tokio::test]
async fn cors_allows_browsers_on_the_firestore_api_only() {
    let db = TestEnv::new().build_db();
    let origin = (header::ORIGIN, HeaderValue::from_static(ORIGIN));
    let requested = "authorization,google-cloud-resource-prefix,x-firebase-gmpid,x-goog-api-client";
    let preflight = HeaderMap::from_iter([
        origin.clone(),
        (
            header::ACCESS_CONTROL_REQUEST_METHOD,
            HeaderValue::from_static("POST"),
        ),
        (
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            HeaderValue::from_static(requested),
        ),
    ]);
    let commit = format!("/v1/{DOCUMENTS_ROOT}:commit");
    let unimplemented = format!("/v1/{DOCUMENTS_ROOT}:executePipeline");
    let get = |headers: &HeaderMap, name: HeaderName| {
        headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };

    let (status, headers, _) = db
        .http_raw_request(Method::OPTIONS, &commit, preflight.clone(), Body::empty())
        .await;
    expect_eq!(status, StatusCode::OK);
    expect_eq!(
        get(&headers, header::ACCESS_CONTROL_ALLOW_HEADERS).as_deref(),
        Some(requested)
    );
    expect_eq!(
        get(&headers, header::ACCESS_CONTROL_ALLOW_METHODS).as_deref(),
        Some("POST")
    );

    // Errors need the headers too, or the SDK cannot tell them from a lost connection.
    for (uri, expected) in [
        (&commit, StatusCode::BAD_REQUEST),
        (&unimplemented, StatusCode::NOT_IMPLEMENTED),
    ] {
        let (status, headers, _) = db
            .http_raw_request(
                Method::POST,
                uri,
                HeaderMap::from_iter([origin.clone()]),
                Body::from("{"),
            )
            .await;
        expect_eq!(status, expected);
        expect_eq!(
            get(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN).as_deref(),
            Some(ORIGIN)
        );
        expect_eq!(
            get(&headers, header::ACCESS_CONTROL_ALLOW_CREDENTIALS).as_deref(),
            Some("true")
        );
    }

    let (_, headers, _) = db
        .http_raw_request(
            Method::OPTIONS,
            &format!("/emulator/v1/{DATABASE_ROOT}/documents"),
            preflight,
            Body::empty(),
        )
        .await;
    expect_eq!(get(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN), None);
}

/// Other endpoints keep refusing `text/plain`.
#[tokio::test]
async fn text_plain_is_only_accepted_by_custom_verbs() {
    let db = TestEnv::new().build_db();
    let (status, _) = db
        .http_raw_body(
            Method::POST,
            &format!("/v1/{DOCUMENTS_ROOT}/c"),
            Some("text/plain"),
            r#"{"fields":{}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, res) = call(
        &db,
        "runQuery",
        json!({ "structuredQuery": { "from": [{ "collectionId": "c" }] } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
}
