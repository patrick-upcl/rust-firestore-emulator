//! Credentials of clients in browsers, which only the first request of a stream carries.

use googleapis::fields;
use http::StatusCode;
use serde_json::{Value, json};

use super::{load, token};
use crate::{
    harness::{
        builders::doc_path,
        client::TestDb,
        env::{DATABASE_ROOT, TestEnv},
    },
    suites::webchannel::Channel,
};

const RULES: &str = "match /notes/{id} {
    allow read, write: if resource.data.owner == request.auth.uid;
}";

async fn db() -> TestDb {
    let mut db = TestEnv::new().build_db();
    db.put("notes/a", fields!({ "owner": "alice" }))
        .await
        .unwrap();
    load(&db, RULES).await;
    db
}

fn listen(target_id: i32) -> Value {
    json!({ "database": DATABASE_ROOT, "addTarget": {
        "targetId": target_id, "documents": { "documents": [doc_path("notes/a")] }
    } })
}

/// All messages up to the current state or the refusal of a target.
async fn answers(channel: &Channel, acknowledged: u64) -> String {
    let mut back_channel = channel.connect(acknowledged, "&CI=0").await;
    let mut seen = String::new();
    while !seen.contains("CURRENT") && !seen.contains("cause") && !seen.contains("error") {
        seen += &json!(back_channel.messages().await).to_string();
    }
    seen
}

#[tokio::test]
async fn a_listener_is_judged_by_the_token_of_its_client() {
    let db = db().await;
    let alice = Channel::open_as(&db, Some(&token("alice")), "Listen", listen(2)).await;
    let seen = answers(&alice, 0).await;
    assert!(seen.contains("documentChange"), "{seen}");

    for authorization in [None, Some(token("bob"))] {
        let channel = Channel::open_as(&db, authorization.as_deref(), "Listen", listen(2)).await;
        let seen = answers(&channel, 0).await;
        assert!(!seen.contains("documentChange"), "{seen}");
        assert!(seen.contains(r#""code":7"#), "{seen}");
    }
}

#[tokio::test]
async fn a_session_keeps_the_identity_it_was_opened_with() {
    let db = db().await;
    let bob = Channel::open_as(&db, Some(&token("bob")), "Listen", listen(2)).await;
    let alice = Channel::open_as(&db, Some(&token("alice")), "Listen", listen(2)).await;
    answers(&bob, 0).await;

    // Neither other credentials on a later request nor the session of someone else help.
    let with_header = |channel: &Channel| channel.with_authorization(&token("alice"));
    let (status, _) = with_header(&bob).send(1, 0, listen(4)).await;
    assert_eq!(status, StatusCode::OK);
    let seen = answers(&with_header(&bob), 1).await;
    assert!(!seen.contains("documentChange"), "{seen}");
    assert!(seen.contains(r#""code":7"#), "{seen}");

    let seen = answers(&alice, 0).await;
    assert!(seen.contains("documentChange"), "{seen}");
}
