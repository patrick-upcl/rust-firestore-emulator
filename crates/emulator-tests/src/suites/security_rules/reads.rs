use googleapis::{
    fields,
    google::firestore::v1::{Value, structured_query::field_filter::Operator},
};
use rstest::rstest;
use tonic::Code;

use super::{load, owner, signed_in, signed_out};
use crate::{
    harness::{
        builders::{
            AggregationSpec, QuerySpec, WriteBatchSpec, and_filters, doc_path, field_filter,
            or_filters,
        },
        client::TestDb,
        env::TestEnv,
        matchers::assert_status_code,
        stream::ListenHandle,
    },
    suites::listen_targets::{add, doc, next_frame, query, show},
};

/// `notes` belong to their owner, `shared` documents to the members of their `teams` document.
const RULES: &str = "
    match /notes/{id} {
      allow read: if resource.data.owner == request.auth.uid;
    }
    match /shared/{id} {
      allow get: if exists(/databases/$(database)/documents/teams/$(resource.data.team))
        && request.auth.uid in
          get(/databases/$(database)/documents/teams/$(resource.data.team)).data.members;
    }
    match /pages/{id} { allow list: if request.query.limit <= 10; }
    match /{path=**}/public/{id} { allow read; }";

async fn db() -> TestDb {
    let mut db = TestEnv::new().build_db();
    db.commit_writes(
        WriteBatchSpec::new()
            .put("notes/a", fields!({ "owner": "alice", "n": 1i64 }))
            .put("notes/b", fields!({ "owner": "bob", "n": 1i64 }))
            .put("teams/t", fields!({ "members": ["alice"] }))
            .put("shared/s", fields!({ "team": "t" }))
            .put("shared/lost", fields!({ "team": "gone" }))
            .put("pages/p", fields!({ "n": 1i64 }))
            .put("x/y/public/z", fields!({ "n": 1i64 })),
    )
    .await
    .unwrap();
    load(&db, RULES).await;
    db
}

fn denied<T: std::fmt::Debug>(result: Result<T, tonic::Status>) {
    assert_status_code(result, Code::PermissionDenied);
}

#[tokio::test]
async fn get_is_decided_per_document() {
    let db = db().await;
    let mut alice = signed_in(&db, "alice");
    alice.get("notes/a").await.unwrap();
    alice.get("shared/s").await.unwrap();
    signed_out(&db).get("x/y/public/z").await.unwrap();
    denied(alice.get("notes/b").await);
    denied(alice.get("shared/lost").await);
    denied(signed_in(&db, "bob").get("shared/s").await);
    denied(signed_out(&db).get("notes/a").await);
    // The answer does not tell whether the document exists.
    denied(alice.get("notes/missing").await);
    assert_status_code(alice.get("x/y/public/missing").await, Code::NotFound);

    let batch = alice.batch_get(["notes/a", "shared/s", "x/y/public/missing"]);
    let batch = batch.await.unwrap();
    assert_eq!(
        (batch.found_docs().len(), batch.missing_names().len()),
        (2, 1)
    );
    denied(alice.batch_get(["notes/a", "notes/b"]).await);
}

/// Ten documents per operation, twenty for a request with several.
#[tokio::test]
async fn a_batch_reads_at_most_twenty_other_documents() {
    let db = TestEnv::new().build_db();
    load(
        &db,
        "match /c/{id} { allow get: if !exists(/databases/$(database)/documents/other/$(id)); }",
    )
    .await;
    let names = |count| (0..count).map(|i| format!("c/{i}")).collect::<Vec<_>>();
    let mut client = signed_out(&db);
    client.batch_get(names(20)).await.unwrap();
    denied(client.batch_get(names(21)).await);
}

#[tokio::test]
async fn queries_are_judged_by_what_they_could_return() {
    let mut db = db().await;
    let mut alice = signed_in(&db, "alice");
    let notes = || QuerySpec::collection("notes");
    let owned_by = |uid: &str| field_filter("owner", Operator::Equal, uid);
    let n = |op| field_filter("n", op, 1i64);

    for (name, spec, allowed) in [
        ("own", notes().where_filter(owned_by("alice")), true),
        ("other", notes().where_filter(owned_by("bob")), false),
        ("all", notes(), false),
        (
            "and",
            notes().where_filter(and_filters(vec![n(Operator::Equal), owned_by("alice")])),
            true,
        ),
        (
            "or, one side open",
            notes().where_filter(or_filters(vec![n(Operator::Equal), owned_by("alice")])),
            false,
        ),
        (
            "or, both own",
            notes().where_filter(or_filters(vec![
                owned_by("alice"),
                and_filters(vec![n(Operator::GreaterThan), owned_by("alice")]),
            ])),
            true,
        ),
        (
            "in, own",
            notes().where_filter(field_filter(
                "owner",
                Operator::In,
                Value::array(vec!["alice".into()]),
            )),
            true,
        ),
        (
            "in, others",
            notes().where_filter(field_filter(
                "owner",
                Operator::In,
                Value::array(vec!["alice".into(), "bob".into()]),
            )),
            false,
        ),
        (
            "not equal",
            notes().where_filter(field_filter("owner", Operator::NotEqual, "bob")),
            false,
        ),
        ("no limit", QuerySpec::collection("pages"), false),
        ("limit", QuerySpec::collection("pages").limit(10), true),
        (
            "high limit",
            QuerySpec::collection("pages").limit(11),
            false,
        ),
        ("group", QuerySpec::collection_group("public"), true),
        (
            "group elsewhere",
            QuerySpec::collection_group("notes"),
            false,
        ),
    ] {
        let result = alice.query(spec.clone()).await;
        assert_eq!(result.is_ok(), allowed, "{name}: {result:?}");
        let count = alice
            .aggregate(spec.clone(), AggregationSpec::new().count("n"))
            .await;
        assert_eq!(count.is_ok(), allowed, "{name}: {count:?}");
        if !allowed {
            denied(result);
            denied(count);
        }
        owner(&db).query(spec).await.unwrap();
    }
    assert_eq!(
        db.query(notes()).await.unwrap_err().code(),
        Code::PermissionDenied
    );
}

/// `ListDocuments` cannot filter.
#[tokio::test]
async fn list_documents_is_a_query_for_all_documents() {
    let db = db().await;
    let mut alice = signed_in(&db, "alice");
    let mut list = async |collection: &str, size| {
        let list = alice.list_docs(collection, size, "", "", None, false, None);
        list.await.map(|page| page.documents.len())
    };
    denied(list("notes", 5).await);
    denied(list("pages", 0).await);
    denied(list("pages", 11).await);
    assert_eq!(list("pages", 10).await.unwrap(), 1);
    assert_eq!(list("x/y/public", 0).await.unwrap(), 1);
}

/// Client SDKs do not use transaction ids. An id would hold locks, or end a transaction of someone
/// else.
#[tokio::test]
async fn transactions_with_an_id_are_for_the_owner() {
    let mut db = db().await;
    db = owner(&db);
    let mut txn = db.begin_rw_txn().await.unwrap();
    txn.get("x/y/public/z").await.unwrap();
    let id = txn.id().to_vec();
    let mut client = signed_out(&db);
    denied(client.begin_rw_txn().await);
    denied(client.rollback_raw(&id).await);
    denied(client.get_in_txn("x/y/public/z", &id).await);
    denied(client.batch_get_in_txn(["x/y/public/z"], &id).await);
    let public = || QuerySpec::collection("x/y/public");
    denied(client.query_in_txn(public(), &id).await);
    let count = AggregationSpec::new().count("n");
    denied(client.aggregate_in_txn(public(), count, &id).await);
    txn.commit().await.unwrap();
}

async fn frames<const N: usize>(handle: &mut ListenHandle) -> [String; N] {
    let mut frames = [const { String::new() }; N];
    for frame in &mut frames {
        *frame = show(&next_frame(handle).await.unwrap());
    }
    frames
}

/// Target 1 is what server SDKs use. Clients use it to look up single documents.
#[rstest]
#[tokio::test]
async fn a_denied_target_leaves_the_stream_alone(#[values(1, 1002)] id: i32) {
    let db = db().await;
    let mut listener = signed_in(&db, "alice").open_raw_listen().await.unwrap();
    for target in [
        doc("notes/b"),
        doc("notes/missing"),
        query(QuerySpec::collection("notes")),
    ] {
        listener.send(add(id, target)).await;
        let expected = [format!("ADD {id}"), format!("REMOVE {id} code=7")];
        assert_eq!(frames(&mut listener).await, expected);
    }
    listener.send(add(id, doc("notes/a"))).await;
    let expected = [
        format!("ADD {id}"),
        format!("doc {id} a"),
        format!("CURRENT {id}"),
        "NO_CHANGE".to_owned(),
    ];
    assert_eq!(frames(&mut listener).await, expected);
}

#[tokio::test]
async fn every_version_of_a_listened_document_is_decided() {
    let db = db().await;
    let mut listener = signed_in(&db, "alice").open_raw_listen().await.unwrap();
    listener.send(add(2, doc("notes/a"))).await;
    listener.send(add(4, doc("x/y/public/z"))).await;
    drop(frames::<8>(&mut listener).await);

    let mut admin = owner(&db);
    let put = admin.put("notes/a", fields!({ "owner": "alice", "n": 2i64 }));
    put.await.unwrap();
    assert_eq!(
        frames(&mut listener).await,
        ["doc 2 a", "CURRENT 2", "NO_CHANGE"]
    );
    let put = admin.put("notes/a", fields!({ "owner": "bob", "secret": 1i64 }));
    put.await.unwrap();
    assert_eq!(frames(&mut listener).await, ["REMOVE 2 code=7"]);

    // The other target goes on.
    admin.delete("x/y/public/z", None).await.unwrap();
    assert_eq!(
        frames(&mut listener).await,
        ["deleted 4 z", "CURRENT 4", "NO_CHANGE"]
    );
}

/// The rules allowed the query, which says nothing about a document that no longer matches it.
#[tokio::test]
async fn a_document_that_leaves_a_query_is_not_revealed() {
    let db = db().await;
    let own = field_filter("owner", Operator::Equal, "alice");
    let target = query(
        QuerySpec::collection("notes").where_filter(and_filters(vec![
            own,
            field_filter("n", Operator::Equal, 1i64),
        ])),
    );
    let mut listener = signed_in(&db, "alice").open_raw_listen().await.unwrap();
    listener.send(add(2, target)).await;
    drop(frames::<5>(&mut listener).await);
    let mut admin = owner(&db);

    // Still readable: the client gets the new version.
    let put = admin.put("notes/a", fields!({ "owner": "alice", "n": 2i64 }));
    put.await.unwrap();
    let left = |how: &str| ["RESET 2", how, "CURRENT 2", "NO_CHANGE"].map(str::to_owned);
    assert_eq!(frames(&mut listener).await, left("left 2 a"));

    let put = admin.put("notes/a", fields!({ "owner": "alice", "n": 1i64 }));
    put.await.unwrap();
    assert_eq!(frames(&mut listener).await, left("doc 2 a"));
    let put = admin.put("notes/a", fields!({ "owner": "bob", "secret": 1i64 }));
    put.await.unwrap();
    assert_eq!(frames(&mut listener).await, left("removed 2 a"));
}

/// Names are paths in the database of the request.
#[tokio::test]
async fn rules_cannot_read_another_database() {
    let mut db = TestEnv::new().build_db();
    db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
    load(
        &db,
        "match /c/{id} { allow get: if exists(/databases/other/documents/c/a); }
         match /d/{id} { allow get: if exists(/databases/(default)/documents/c/a); }",
    )
    .await;
    denied(signed_out(&db).get("c/a").await);
    assert_status_code(signed_out(&db).get("d/a").await, Code::NotFound);
    assert!(doc_path("c/a").starts_with("projects/test-project/databases/(default)/"));
}
