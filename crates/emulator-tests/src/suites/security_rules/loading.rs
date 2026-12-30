use googleapis::fields;
use http::{Method, StatusCode};
use serde_json::json;
use tonic::Code;

use super::{DENY_ALL, load, owner, put_rules, rest, rules, signed_in, signed_out};
use crate::{
    harness::{
        env::{DOCUMENTS_ROOT, TestEnv},
        matchers::assert_status_code,
    },
    suites::listen_targets::{add, doc},
};

const SIGNED_IN: &str = "match /{doc=**} { allow read: if request.auth != null; }";

#[tokio::test]
async fn nothing_changes_until_rules_are_loaded() {
    let db = TestEnv::new().build_db();
    for authorization in [None, Some("Bearer owner"), Some("Basic nonsense")] {
        let mut db = db.with_authorization(authorization);
        db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
        db.get("c/a").await.unwrap();
        let txn = db.begin_rw_txn().await.unwrap();
        txn.rollback().await.unwrap();
    }
}

#[tokio::test]
async fn credentials_decide_who_the_caller_is() {
    let mut db = TestEnv::new().build_db();
    db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
    load(&db, SIGNED_IN).await;
    let uri = format!("/v1/{DOCUMENTS_ROOT}/c/a");

    owner(&db).get("c/a").await.unwrap();
    signed_in(&db, "alice").get("c/a").await.unwrap();
    assert_status_code(signed_out(&db).get("c/a").await, Code::PermissionDenied);
    for (caller, expected) in [
        (owner(&db), 200),
        (signed_in(&db, "alice"), 200),
        (signed_out(&db), 403),
    ] {
        assert_eq!(rest(&caller, Method::GET, &uri, None).await.0, expected);
    }

    // Unreadable credentials are an error, not a signed-out user.
    for authorization in ["Bearer nonsense", "Basic b3duZXI=", "owner", "Bearer a.b.c"] {
        let mut db = db.with_authorization(Some(authorization));
        assert_status_code(db.get("c/a").await, Code::Unauthenticated);
        let (status, body) = rest(&db, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["status"], "UNAUTHENTICATED");
        let mut listener = db.open_raw_listen().await.unwrap();
        listener.send(add(2, doc("c/a"))).await;
        assert_status_code(listener.next_raw().await.unwrap(), Code::Unauthenticated);
    }
}

#[tokio::test]
async fn rules_belong_to_a_project_and_are_replaced_by_new_ones() {
    let db = TestEnv::new().build_db();
    let get = |project: &'static str| {
        let db = signed_out(&db);
        async move {
            let uri = format!("/v1/projects/{project}/databases/(default)/documents/c/a");
            rest(&db, Method::GET, &uri, None).await.0
        }
    };
    load(&db, DENY_ALL).await;
    assert_eq!(get("test-project").await, StatusCode::FORBIDDEN);
    assert_eq!(get("other").await, StatusCode::NOT_FOUND);

    let open = rules("match /{doc=**} { allow read; }");
    db.project().load_default_rules(&rules(DENY_ALL)).unwrap();
    assert_eq!(get("other").await, StatusCode::FORBIDDEN);
    assert_eq!(put_rules(&db, "other", &open).await.0, StatusCode::OK);
    assert_eq!(get("other").await, StatusCode::NOT_FOUND);
    assert_eq!(get("test-project").await, StatusCode::FORBIDDEN);
    db.clear_default_db().await;
    assert_eq!(get("test-project").await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn invalid_rules_are_refused_and_change_nothing() {
    let db = TestEnv::new().build_db();
    load(&db, DENY_ALL).await;

    let broken = rules("match /c/{id} { allow read: if unknown(); }");
    let (status, body) = put_rules(&db, "test-project", &broken).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let error = &body["error"];
    assert_eq!(
        (&error["code"], &error["status"]),
        (&json!(400), &json!("INVALID_ARGUMENT"))
    );
    let message = error["message"].as_str().unwrap();
    assert!(
        message.starts_with("Error compiling rules:\nL4:"),
        "{message}"
    );

    let path = "/emulator/v1/projects/test-project:securityRules";
    for (uri, body, expected) in [
        (path, json!({}), 400),
        (path, json!({ "rules": { "files": [] } }), 400),
        (
            path,
            json!({ "rules": { "files": [{ "content": rules(DENY_ALL) }, { "content": rules(DENY_ALL) }] } }),
            400,
        ),
        ("/emulator/v1/projects/a/b:securityRules", json!({}), 404),
        ("/emulator/v1/projects/:securityRules", json!({}), 404),
        ("/emulator/v1/projects/test-project", json!({}), 404),
    ] {
        let (status, _) = rest(&db, Method::PUT, uri, Some(body)).await;
        assert_eq!(status, expected, "{uri}");
    }
    assert_status_code(signed_out(&db).get("c/a").await, Code::PermissionDenied);
}
