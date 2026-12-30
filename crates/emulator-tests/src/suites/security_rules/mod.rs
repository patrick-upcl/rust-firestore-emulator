//! Security Rules: loading them, credentials, and what clients may read.

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use http::{HeaderMap, Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::client::TestDb;

mod coverage;
mod loading;
mod reads;
mod webchannel;
mod writes;

const DENY_ALL: &str = "match /{doc=**} { allow read, write: if false; }";

/// Wraps match blocks into a complete ruleset.
fn rules(blocks: &str) -> String {
    format!(
        "rules_version = '2';\nservice cloud.firestore {{\n match \
         /databases/{{database}}/documents {{\n{blocks}\n}} }}"
    )
}

/// Loads rules the way `@firebase/rules-unit-testing` does.
async fn put_rules(db: &TestDb, project: &str, source: &str) -> (StatusCode, Value) {
    let body = json!({ "rules": { "files": [{ "content": source }] } });
    let uri = format!("/emulator/v1/projects/{project}:securityRules");
    let (status, bytes) = db
        .http_raw_body(Method::PUT, &uri, Some("text/plain"), body.to_string())
        .await;
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn load(db: &TestDb, blocks: &str) {
    let (status, body) = put_rules(db, "test-project", &rules(blocks)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The unsigned token of a test user.
fn token(uid: &str) -> String {
    let payload = json!({ "sub": uid, "aud": "test-project", "iat": 0, "exp": 3600 });
    format!(
        "Bearer {}.{}.",
        BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"none","type":"JWT"}"#),
        BASE64_URL_SAFE_NO_PAD.encode(payload.to_string()),
    )
}

fn signed_in(db: &TestDb, uid: &str) -> TestDb {
    db.with_authorization(Some(&token(uid)))
}

fn signed_out(db: &TestDb) -> TestDb {
    db.with_authorization(None)
}

fn owner(db: &TestDb) -> TestDb {
    db.with_authorization(Some("Bearer owner"))
}

async fn rest(db: &TestDb, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    if body.is_some() {
        headers.insert("content-type", "application/json".parse().unwrap());
    }
    let body = body.map_or_else(String::new, |body| body.to_string());
    let (status, _, bytes) = db.http_raw_request(method, uri, headers, body.into()).await;
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}
