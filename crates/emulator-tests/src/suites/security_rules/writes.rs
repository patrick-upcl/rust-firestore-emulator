use googleapis::{
    FieldMap, fields,
    google::firestore::v1::{Document, Value},
};
use http::{Method, StatusCode};
use serde_json::json;
use tonic::{Code, Status};

use super::{load, owner, rest, signed_in, signed_out};
use crate::{
    harness::{
        builders::{
            WriteBatchSpec, doc_mask, doc_path, pre_exists, pre_update_time, tf_increment,
            tf_server_timestamp,
        },
        client::TestDb,
        env::{DOCUMENTS_ROOT, TestEnv},
        matchers::assert_status_code,
    },
    suites::listen_targets::{add, doc, next_frame},
};

async fn db(rules: &str, docs: WriteBatchSpec) -> TestDb {
    let mut db = TestEnv::new().build_db();
    db.commit_writes(docs).await.unwrap();
    load(&db, rules).await;
    db
}

fn denied<T: std::fmt::Debug>(result: Result<T, Status>) {
    assert_status_code(result, Code::PermissionDenied);
}

async fn stored(db: &TestDb, name: &str) -> Option<FieldMap> {
    match owner(db).get(name).await {
        Ok(document) => Some(document.fields),
        Err(status) if status.code() == Code::NotFound => None,
        Err(status) => panic!("{status}"),
    }
}

const NOTES: &str = "match /notes/{id} {
    allow get: if resource.data.owner == request.auth.uid;
    allow create: if request.resource.data.owner == request.auth.uid
        && request.resource.data.at == request.time;
    allow update: if resource.data.owner == request.auth.uid
        && request.resource.data.diff(resource.data).affectedKeys().hasOnly(['text', 'n']);
    allow delete: if resource.data.owner == request.auth.uid && resource.data.n == 2;
}";

#[tokio::test]
async fn each_write_is_judged_by_what_it_does() {
    let db = db(NOTES, WriteBatchSpec::new()).await;
    let (mut alice, mut bob) = (signed_in(&db, "alice"), signed_in(&db, "bob"));
    let create = |owner: &str, transforms| {
        let fields = fields!({ "owner": owner, "n": 1i64 });
        WriteBatchSpec::new().update_with("notes/a", fields, None, transforms, None)
    };
    let now = || vec![tf_server_timestamp("at")];
    denied(alice.commit_writes(create("alice", vec![])).await);
    denied(alice.commit_writes(create("bob", now())).await);
    denied(signed_out(&db).commit_writes(create("alice", now())).await);
    assert_eq!(stored(&db, "notes/a").await, None);
    alice.commit_writes(create("alice", now())).await.unwrap();

    // The rules see the whole document after the write, not only the fields that were sent.
    let set = |field: &'static str, value: &str| {
        let fields = FieldMap::from([(field.to_owned(), Value::from(value))]);
        WriteBatchSpec::new().update_with("notes/a", fields, Some(vec![field]), vec![], None)
    };
    denied(bob.commit_writes(set("text", "x")).await);
    denied(alice.commit_writes(set("owner", "bob")).await);
    alice.commit_writes(set("text", "x")).await.unwrap();
    denied(alice.put("notes/a", fields!({ "owner": "alice" })).await);

    denied(alice.delete("notes/a", None).await);
    let increment = vec![tf_increment("n", 1i64)];
    let increment =
        WriteBatchSpec::new().update_with("notes/a", fields!({}), Some(vec![]), increment, None);
    alice.commit_writes(increment).await.unwrap();
    denied(bob.delete("notes/a", None).await);
    alice.delete("notes/a", None).await.unwrap();
    assert_eq!(stored(&db, "notes/a").await, None);
}

#[tokio::test]
async fn one_denial_refuses_the_whole_commit() {
    let rules = "match /open/{id} { allow read, write; }";
    let db = db(rules, WriteBatchSpec::new()).await;
    let mut client = signed_out(&db);
    let mut listener = client.open_raw_listen().await.unwrap();
    listener.send(add(2, doc("open/a"))).await;
    listener.next_batch().await.unwrap();

    let v = |n: i64| fields!({ "v": n });
    let batch = WriteBatchSpec::new()
        .put("open/a", v(1))
        .put("closed/b", v(1));
    denied(client.commit_writes(batch).await);
    assert_eq!(stored(&db, "open/a").await, None);

    // The first thing that the listener hears about is the commit that went through.
    client.put("open/a", v(2)).await.unwrap();
    let frame = format!("{:?}", next_frame(&mut listener).await);
    assert!(frame.contains("IntegerValue(2)"), "{frame}");

    // In a BatchWrite, each write stands alone.
    let batch = WriteBatchSpec::new()
        .put("open/c", v(1))
        .put("closed/b", v(1));
    let answer = client.batch_write(batch).await.unwrap();
    let codes: Vec<_> = answer.status.iter().map(|status| status.code).collect();
    assert_eq!(codes, [Code::Ok as i32, Code::PermissionDenied as i32]);
    assert_eq!(stored(&db, "open/c").await, Some(v(1)));
    assert_eq!(stored(&db, "closed/b").await, None);
}

#[tokio::test]
async fn get_after_sees_the_whole_commit_and_get_the_state_before_it() {
    const RULES: &str = "
        function entry(id) { return /databases/$(database)/documents/log/$(id); }
        match /items/{id} {
          allow write: if !exists(entry(id)) && existsAfter(entry(id))
            && getAfter(entry(id)).data.by == request.auth.uid;
        }
        match /log/{id} { allow create; }";
    let db = db(RULES, WriteBatchSpec::new()).await;
    let mut alice = signed_in(&db, "alice");
    let item = || WriteBatchSpec::new().put("items/a", fields!({ "v": 1i64 }));
    let log = |by: &str| fields!({ "by": by });

    denied(alice.commit_writes(item()).await);
    denied(alice.commit_writes(item().put("log/a", log("bob"))).await);
    // The order of the writes does not matter.
    let commit = item().put("log/a", log("alice"));
    alice.commit_writes(commit).await.unwrap();

    // Now `get` finds the entry of the first commit.
    owner(&db).delete("items/a", None).await.unwrap();
    denied(alice.commit_writes(item()).await);
    // A document that the commit deletes is gone afterwards.
    owner(&db).delete("log/a", None).await.unwrap();
    let deleted = item().put("log/a", log("alice")).delete("log/a", None);
    denied(alice.commit_writes(deleted).await);
}

#[tokio::test]
async fn a_document_written_twice_is_judged_step_by_step() {
    const RULES: &str = "match /steps/{id} {
        allow create: if request.resource.data.n == 1;
        allow update: if request.resource.data.n == resource.data.n + 1;
    }";
    let db = db(RULES, WriteBatchSpec::new()).await;
    let mut client = signed_out(&db);
    let steps = |steps: &[i64]| {
        let put = |spec: WriteBatchSpec, &n| spec.put("steps/a", fields!({ "n": n }));
        steps.iter().fold(WriteBatchSpec::new(), put)
    };
    denied(client.commit_writes(steps(&[1, 3])).await);
    denied(client.commit_writes(steps(&[2, 3])).await);
    client.commit_writes(steps(&[1, 2])).await.unwrap();
    client.commit_writes(steps(&[3])).await.unwrap();
}

#[tokio::test]
async fn a_failed_precondition_is_only_reported_when_rules_allow() {
    const RULES: &str = "match /secret/{id} { allow write: if false; }
        match /open/{id} { allow write; }";
    let docs = WriteBatchSpec::new()
        .put("secret/a", fields!({ "v": 1i64 }))
        .put("open/a", fields!({ "v": 1i64 }));
    let db = db(RULES, docs).await;
    let mut client = signed_out(&db);
    let mut messages = Vec::new();
    for name in ["secret/a", "secret/missing"] {
        for exists in [true, false] {
            let precondition = Some(pre_exists(exists));
            messages.push(client.delete(name, precondition).await.unwrap_err());
        }
    }
    for status in &messages {
        assert_eq!(status.code(), Code::PermissionDenied);
        assert_eq!(status.message(), messages[0].message());
    }
    let deleted = client.delete("open/missing", Some(pre_exists(true))).await;
    assert_status_code(deleted, Code::NotFound);
    let created = client.create("open/a", fields!({})).await;
    assert_status_code(created, Code::AlreadyExists);

    // Also when another write of the commit fails its precondition first.
    let batch = WriteBatchSpec::new()
        .delete("open/missing", Some(pre_exists(true)))
        .delete("secret/a", None);
    denied(client.commit_writes(batch).await);
    assert!(stored(&db, "open/a").await.is_some());
}

/// Transactions of client SDKs send `verify` for what they read but do not write.
#[tokio::test]
async fn verify_needs_permission_to_get_the_document() {
    const RULES: &str = "match /notes/{id} {
            allow get: if resource.data.owner == request.auth.uid;
            allow write;
        }
        match /open/{id} { allow write; }";
    let docs = WriteBatchSpec::new().put("notes/a", fields!({ "owner": "alice" }));
    let db = db(RULES, docs).await;
    let read = owner(&db).get("notes/a").await.unwrap();
    let transaction = |time| {
        WriteBatchSpec::new()
            .verify("notes/a", Some(pre_update_time(time)))
            .put("open/a", fields!({ "v": 1i64 }))
    };
    let unchanged = read.update_time.unwrap();
    let mut changed = unchanged;
    changed.seconds -= 1;

    // Bob cannot find out which of the two is right.
    let mut bob = signed_in(&db, "bob");
    denied(bob.commit_writes(transaction(unchanged)).await);
    denied(bob.commit_writes(transaction(changed)).await);
    let mut alice = signed_in(&db, "alice");
    let conflict = alice.commit_writes(transaction(changed)).await;
    assert_status_code(conflict, Code::FailedPrecondition);
    alice.commit_writes(transaction(unchanged)).await.unwrap();
}

#[tokio::test]
async fn the_answer_does_not_show_what_the_client_may_not_read() {
    const RULES: &str = "match /box/{id} { allow write; allow get: if resource.data.v == 2; }";
    let db = db(RULES, WriteBatchSpec::new()).await;
    owner(&db)
        .put("box/a", fields!({ "v": 1i64, "secret": true }))
        .await
        .unwrap();
    let mut client = signed_out(&db);
    let set = |v: i64| (fields!({ "v": v }), Some(doc_mask(["v"])));
    let (fields, mask) = set(3);
    let document = client.update("box/a", fields, mask, None, None).await;
    assert_eq!(document.unwrap().fields, fields!({}));
    let (fields, mask) = set(2);
    let document: Document = client
        .update("box/a", fields, mask, None, None)
        .await
        .unwrap();
    assert_eq!(document.fields, fields!({ "v": 2i64, "secret": true }));
    let created = client.create("box/b", fields!({ "v": 1i64 })).await;
    assert_eq!(created.unwrap().fields, fields!({}));
}

#[tokio::test]
async fn clients_cannot_commit_a_transaction_by_id() {
    let db = db(
        "match /{d=**} { allow read, write; }",
        WriteBatchSpec::new(),
    )
    .await;
    let id = owner(&db).begin_rw_txn().await.unwrap();
    let writes = || {
        WriteBatchSpec::new()
            .put("c/a", fields!({ "v": 1i64 }))
            .into_writes()
    };
    let result = signed_out(&db).commit_raw(id.id(), writes()).await;
    denied(result);
    // The transaction is still there.
    let id = id.id().to_vec();
    owner(&db).commit_raw(&id, writes()).await.unwrap();
}

#[tokio::test]
async fn rest_writes() {
    let db = db(NOTES, WriteBatchSpec::new()).await;
    owner(&db)
        .put("notes/a", fields!({ "owner": "alice", "n": 1i64 }))
        .await
        .unwrap();
    let commit = json!({ "writes": [{
        "update": { "name": doc_path("notes/a"), "fields": { "text": { "stringValue": "x" } } },
        "updateMask": { "fieldPaths": ["text"] },
    }] });
    let root = format!("/v1/{DOCUMENTS_ROOT}");
    let commits = format!("{root}:commit");
    let document = format!("{root}/notes/a");
    for (uid, expected) in [("bob", StatusCode::FORBIDDEN), ("alice", StatusCode::OK)] {
        let client = signed_in(&db, uid);
        let (status, body) = rest(&client, Method::POST, &commits, Some(commit.clone())).await;
        assert_eq!(status, expected, "{body}");
        let (status, _) = rest(&client, Method::DELETE, &document, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}

/// Everyone may go off duty while the other one is on duty.
const ON_DUTY: &str = "match /duty/{id} {
    function other() { return id == 'a' ? 'b' : 'a'; }
    allow create, update: if request.resource.data.on
        || get(/databases/$(database)/documents/duty/$(other())).data.on;
}";

/// Two commits that hold their own document and read the other's. If one waited for the other they
/// would never end. If one used what it read before the other committed, both would go off duty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn competing_commits_that_read_each_other_decide_on_current_data() {
    let duty = |on: bool| fields!({ "on": on });
    let both = WriteBatchSpec::new()
        .put("duty/a", duty(true))
        .put("duty/b", duty(true));
    let db = db(ON_DUTY, both.clone()).await;
    for round in 0..500 {
        owner(&db).commit_writes(both.clone()).await.unwrap();
        // One goes through the path for a single document, the other through the one for several.
        let off = |id: &str, extra: bool| {
            let mut client = signed_in(&db, id);
            let mut spec = WriteBatchSpec::new().put(&format!("duty/{id}"), duty(false));
            if extra {
                spec = spec.put(&format!("duty/{id}{id}"), duty(true));
            }
            tokio::spawn(async move { client.commit_writes(spec).await })
        };
        let (a, b) = (off("a", false), off("b", round % 2 == 0));
        let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            (a.await.unwrap(), b.await.unwrap())
        })
        .await
        .expect("no deadlock");
        let codes = [a, b].map(|result| result.map_or_else(|err| err.code(), |_| Code::Ok));
        assert!(
            codes == [Code::Ok, Code::PermissionDenied]
                || codes == [Code::PermissionDenied, Code::Ok],
            "round {round}: {codes:?}"
        );
        assert_ne!(stored(&db, "duty/a").await, stored(&db, "duty/b").await);
    }
}
