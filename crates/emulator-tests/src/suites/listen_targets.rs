//! Several targets on one `Listen` stream, as the web and mobile client SDKs use it.

use std::{cell::Cell, collections::BTreeMap, time::Duration};

use googleapis::{
    fields,
    google::{
        firestore::v1::{
            ListenRequest, ListenResponse, Target, Value, listen_request,
            listen_response::ResponseType,
            structured_query::field_filter::Operator,
            target::{self, DocumentsTarget, QueryTarget, ResumeType, query_target},
            target_change::TargetChangeType,
        },
        protobuf::Timestamp,
    },
};
use rstest::rstest;
use tonic::{Code, Status};

use crate::harness::{
    builders::{QuerySpec, WriteBatchSpec, doc_path, field_filter, or_filters},
    env::{DATABASE_ROOT, DOCUMENTS_ROOT, TestEnv},
    stream::ListenHandle,
};

fn request(target_change: listen_request::TargetChange) -> ListenRequest {
    ListenRequest {
        database: DATABASE_ROOT.to_string(),
        target_change: Some(target_change),
        ..Default::default()
    }
}

pub(super) fn add(target_id: i32, target_type: target::TargetType) -> ListenRequest {
    request(listen_request::TargetChange::AddTarget(Target {
        target_id,
        target_type: Some(target_type),
        ..Default::default()
    }))
}

pub(super) fn doc(rel_doc: &str) -> target::TargetType {
    target::TargetType::Documents(DocumentsTarget {
        documents: vec![doc_path(rel_doc)],
    })
}

pub(super) fn query(spec: QuerySpec) -> target::TargetType {
    let (_, structured_query) = spec.into_parts();
    target::TargetType::Query(QueryTarget {
        parent:     DOCUMENTS_ROOT.to_string(),
        query_type: Some(query_target::QueryType::StructuredQuery(structured_query)),
    })
}

fn n_equals(value: i64) -> target::TargetType {
    query(QuerySpec::collection("c").where_filter(field_filter("n", Operator::Equal, value)))
}

fn remove(target_id: i32) -> ListenRequest {
    request(listen_request::TargetChange::RemoveTarget(target_id))
}

fn with_resume(mut req: ListenRequest, resume_type: ResumeType) -> ListenRequest {
    if let Some(listen_request::TargetChange::AddTarget(target)) = &mut req.target_change {
        target.resume_type = Some(resume_type);
    }
    req
}

pub(super) async fn next_frame(handle: &mut ListenHandle) -> Result<ListenResponse, Status> {
    tokio::time::timeout(Duration::from_secs(5), handle.next_raw())
        .await
        .expect("timed out waiting for a frame")
        .expect("stream ended")
}

pub(super) fn show(frame: &ListenResponse) -> String {
    fn ids(ids: &[i32]) -> String {
        ids.iter().map(|id| format!(" {id}")).collect()
    }
    fn short(name: &str) -> &str {
        name.rsplit('/').next().unwrap()
    }
    match frame.response_type.as_ref().unwrap() {
        ResponseType::TargetChange(tc) => {
            let kind = TargetChangeType::try_from(tc.target_change_type).unwrap();
            let cause = tc.cause.as_ref().map(|c| format!(" code={}", c.code));
            let kind = kind.as_str_name();
            format!("{kind}{}{}", ids(&tc.target_ids), cause.unwrap_or_default())
        }
        ResponseType::DocumentChange(dc) => {
            let name = short(&dc.document.as_ref().unwrap().name);
            if dc.target_ids.is_empty() {
                format!("left{} {name}", ids(&dc.removed_target_ids))
            } else {
                format!("doc{} {name}", ids(&dc.target_ids))
            }
        }
        ResponseType::DocumentDelete(dd) => {
            format!(
                "deleted{} {}",
                ids(&dd.removed_target_ids),
                short(&dd.document)
            )
        }
        ResponseType::DocumentRemove(dr) => {
            format!(
                "removed{} {}",
                ids(&dr.removed_target_ids),
                short(&dr.document)
            )
        }
        ResponseType::Filter(f) => format!("filter {} count={}", f.target_id, f.count),
    }
}

/// All frames until the next snapshot of the entire stream.
async fn next_snapshot(handle: &mut ListenHandle) -> Vec<String> {
    let mut frames = vec![];
    loop {
        let frame = show(&next_frame(handle).await.unwrap());
        if frame == "NO_CHANGE" {
            return frames;
        }
        frames.push(frame);
    }
}

#[rstest]
#[case::standard(TestEnv::new())]
#[case::enterprise(TestEnv::enterprise())]
#[tokio::test]
async fn targets_share_a_stream_and_one_snapshot_per_commit(#[case] env: TestEnv) {
    let mut db = env.build_db();
    db.put("c/a", fields!({ "n": 1i64 })).await.unwrap();
    let mut handle = db.open_raw_listen().await.unwrap();

    handle.send(add(1002, doc("c/a"))).await;
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["ADD 1002", "doc 1002 a", "CURRENT 1002"]
    );
    handle.send(add(1004, n_equals(1))).await;
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["ADD 1004", "RESET 1004", "doc 1004 a", "CURRENT 1004"]
    );
    handle.send(add(1003, doc("c/missing"))).await;
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["ADD 1003", "deleted 1003 missing", "CURRENT 1003"]
    );

    // One commit gives one snapshot, in which the query also learns the new version of the
    // document that left it.
    db.commit_writes(
        WriteBatchSpec::new()
            .put("c/a", fields!({ "n": 2i64 }))
            .put("c/b", fields!({ "n": 1i64 })),
    )
    .await
    .unwrap();
    assert_eq!(
        next_snapshot(&mut handle).await,
        [
            "doc 1002 a",
            "CURRENT 1002",
            "RESET 1004",
            "doc 1004 b",
            "left 1004 a",
            "CURRENT 1004"
        ]
    );

    db.delete("c/b", None).await.unwrap();
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["RESET 1004", "deleted 1004 b", "CURRENT 1004"]
    );

    // Clearing the database resets all targets in one snapshot.
    db.clear_default_db().await;
    assert_eq!(
        next_snapshot(&mut handle).await,
        [
            "RESET 1002",
            "deleted 1002 a",
            "CURRENT 1002",
            "RESET 1003",
            "deleted 1003 missing",
            "CURRENT 1003",
            "RESET 1004",
            "CURRENT 1004"
        ]
    );
}

#[tokio::test]
async fn removed_target_is_confirmed_and_silent_while_others_continue() {
    let mut db = TestEnv::new().build_db();
    let mut handle = db.open_raw_listen().await.unwrap();
    // An unknown target is confirmed as well.
    handle.send(remove(8)).await;
    assert_eq!(show(&next_frame(&mut handle).await.unwrap()), "REMOVE 8");

    for id in [2, 4] {
        handle.send(add(id, doc("c/a"))).await;
        next_snapshot(&mut handle).await;
    }
    handle.send(remove(2)).await;
    assert_eq!(show(&next_frame(&mut handle).await.unwrap()), "REMOVE 2");
    db.put("c/a", fields!({ "n": 1i64 })).await.unwrap();
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["doc 4 a", "CURRENT 4"],
        "only the remaining target gets the write"
    );

    // The stream survives without targets, and an id can be used again.
    handle.send(remove(4)).await;
    assert_eq!(show(&next_frame(&mut handle).await.unwrap()), "REMOVE 4");
    db.put("c/a", fields!({ "n": 2i64 })).await.unwrap();
    handle.send(add(2, doc("c/a"))).await;
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["ADD 2", "doc 2 a", "CURRENT 2"]
    );
}

#[tokio::test]
async fn failing_target_leaves_the_stream_and_other_targets_alive() {
    let mut db = TestEnv::new().build_db();
    let mut handle = db.open_raw_listen().await.unwrap();
    // The id that the Python server SDK uses.
    handle.send(add(0x5079, doc("c/a"))).await;
    next_snapshot(&mut handle).await;

    for (id, target, code) in [
        (
            4,
            query(QuerySpec::collection("c").where_filter(or_filters(vec![]))),
            Code::InvalidArgument,
        ),
        // Also target 1, that ends the stream when it is the only one.
        (
            1,
            target::TargetType::Documents(DocumentsTarget {
                documents: vec!["projects/other/databases/(default)/documents/c/a".to_string()],
            }),
            Code::InvalidArgument,
        ),
        (
            6,
            target::TargetType::Documents(DocumentsTarget {
                documents: vec![doc_path("c/a"), doc_path("c/b")],
            }),
            Code::Unimplemented,
        ),
    ] {
        handle.send(add(id, target)).await;
        assert_eq!(
            show(&next_frame(&mut handle).await.unwrap()),
            format!("REMOVE {id} code={}", code as i32)
        );
    }

    db.put("c/a", fields!({ "n": 1i64 })).await.unwrap();
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["doc 20601 a", "CURRENT 20601"]
    );
}

#[rstest]
#[case::duplicate_id(add(2, doc("c/a")), Code::InvalidArgument)]
#[case::negative_id(add(-2, doc("c/a")), Code::InvalidArgument)]
#[case::id_assigned_by_server(add(0, doc("c/a")), Code::Unimplemented)]
#[case::other_database(
    ListenRequest { database: "projects/other/databases/(default)".to_string(), ..remove(2) },
    Code::InvalidArgument
)]
#[tokio::test]
async fn malformed_request_ends_the_stream(#[case] req: ListenRequest, #[case] code: Code) {
    let mut db = TestEnv::new().build_db();
    let mut handle = db.open_raw_listen().await.unwrap();
    handle.send(add(2, doc("c/a"))).await;
    next_snapshot(&mut handle).await;
    handle.send(req).await;
    assert_eq!(next_frame(&mut handle).await.unwrap_err().code(), code);
    assert!(handle.next_raw().await.is_none());
}

#[tokio::test]
async fn reconnecting_client_resumes_each_target() {
    let mut db = TestEnv::new().build_db();
    db.put("c/a", fields!({ "n": 1i64 })).await.unwrap();
    db.put("d/x", fields!({ "n": 1i64 })).await.unwrap();
    let (first, init) = db.listen_doc("c/a", None).await.unwrap();
    first.close().await;
    db.put("c/b", fields!({ "n": 1i64 })).await.unwrap();

    let token = ResumeType::ResumeToken(init.resume_token);
    let mut handle = db.open_raw_listen().await.unwrap();
    handle
        .send(with_resume(add(2, doc("d/x")), token.clone()))
        .await;
    assert_eq!(next_snapshot(&mut handle).await, ["ADD 2", "CURRENT 2"]);

    // The client SDKs add these two when they resume.
    let mut resumed = with_resume(add(4, n_equals(1)), token);
    resumed.labels.insert(
        "goog-listen-tags".to_string(),
        "existence-filter-mismatch".to_string(),
    );
    if let Some(listen_request::TargetChange::AddTarget(target)) = &mut resumed.target_change {
        target.expected_count = Some(googleapis::google::protobuf::Int32Value { value: 1 });
    }
    handle.send(resumed).await;
    assert_eq!(
        next_snapshot(&mut handle).await,
        ["ADD 4", "doc 4 b", "filter 4 count=2", "CURRENT 4"]
    );

    // A read time in the future is refused, without moving the other targets there.
    let future = Timestamp {
        seconds: init.read_time.unwrap().seconds + 3600,
        nanos:   0,
    };
    handle
        .send(with_resume(
            add(6, doc("d/x")),
            ResumeType::ReadTime(future),
        ))
        .await;
    for expected in ["ADD 6", "NO_CHANGE 6", "REMOVE 6 code=3"] {
        assert_eq!(show(&next_frame(&mut handle).await.unwrap()), expected);
    }
}

/// Every commit writes the same number to all documents. So whenever the stream claims to be
/// consistent, all targets must show that same number, also while targets are being added.
#[tokio::test]
async fn snapshots_are_consistent_across_targets_during_writes() {
    const TARGETS: i32 = 30;
    const LAST: i64 = -1;
    let mut db = TestEnv::new().build_db();
    let commit = |n: i64| {
        ["a", "b", "z"]
            .into_iter()
            .fold(WriteBatchSpec::new(), |batch, id| {
                batch.put(&format!("c/{id}"), fields!({ "n": n }))
            })
    };
    db.commit_writes(commit(0)).await.unwrap();
    let mut handle = db.open_raw_listen().await.unwrap();
    let all_added = Cell::new(false);

    let writer = async {
        let mut n = 0;
        while !all_added.get() {
            n += 1;
            db.commit_writes(commit(n)).await.unwrap();
        }
        db.commit_writes(commit(LAST)).await.unwrap();
    };
    let reader = async {
        let mut state: BTreeMap<i32, BTreeMap<String, Value>> = BTreeMap::new();
        let mut last_read_time = Timestamp::default();
        for id in 1.. {
            if id <= TARGETS {
                let target = match id % 3 {
                    0 => doc("c/a"),
                    1 => query(QuerySpec::collection("c")),
                    // Runs again for every write.
                    _ => query(QuerySpec::collection("c").order_desc("n").limit(2)),
                };
                handle.send(add(id, target)).await;
            }
            // Read one snapshot.
            loop {
                match next_frame(&mut handle)
                    .await
                    .unwrap()
                    .response_type
                    .unwrap()
                {
                    ResponseType::DocumentChange(dc) => {
                        let doc = dc.document.unwrap();
                        let n = doc.fields.get("n").unwrap();
                        for id in dc.target_ids {
                            let docs = state.entry(id).or_default();
                            docs.insert(doc.name.clone(), n.clone());
                        }
                        for id in dc.removed_target_ids {
                            state.entry(id).or_default().remove(&doc.name);
                        }
                    }
                    ResponseType::TargetChange(tc) if tc.target_ids.is_empty() => {
                        let read_time = tc.read_time.unwrap();
                        assert!(read_time >= last_read_time, "read_time went back");
                        last_read_time = read_time;
                        break;
                    }
                    ResponseType::TargetChange(tc) => {
                        if tc.target_change_type == TargetChangeType::Reset as i32 {
                            state.insert(tc.target_ids[0], BTreeMap::new());
                        }
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            let seen: Vec<&Value> = state.values().flat_map(BTreeMap::values).collect();
            assert!(
                seen.iter().all(|n| *n == seen[0]),
                "inconsistent snapshot: {state:?}"
            );
            if *seen[0] == Value::integer(LAST) {
                break;
            }
            all_added.set(state.len() == usize::try_from(TARGETS).unwrap());
        }
    };
    tokio::join!(writer, reader);
}
