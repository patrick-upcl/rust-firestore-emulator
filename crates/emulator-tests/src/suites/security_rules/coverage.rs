//! Every RPC and route needs a decision about clients. A new one without a line here fails.

use std::collections::BTreeSet;

use googleapis::{
    fields,
    google::firestore::v1::{
        BatchWriteRequest, CommitRequest, CreateDocumentRequest, DeleteDocumentRequest, Document,
        PartitionQueryRequest, StructuredQuery, UpdateDocumentRequest, WriteRequest,
        partition_query_request,
    },
};
use http::{Method, StatusCode};
use serde_json::json;
use tokio_stream::StreamExt;
use tonic::{Code, Status};

use super::{DENY_ALL, load, owner, rest, signed_out};
use crate::{
    harness::{
        builders::{AggregationSpec, PipelineSpec, QuerySpec, WriteBatchSpec, doc_path},
        client::TestDb,
        env::{DATABASE_ROOT, DOCUMENTS_ROOT, TestEnv},
    },
    suites::listen_targets::{add, doc},
};

const PROTO: &str =
    include_str!("../../../../googleapis/include/google/firestore/v1/firestore.proto");
const API_ROUTES: &str = include_str!("../../../../emulator-http/src/routes/projects/mod.rs");
const API_DISPATCH: &str =
    include_str!("../../../../emulator-http/src/routes/projects/documents.rs");
const CONTROL_ROUTES: &str = include_str!("../../../../emulator-http/src/routes/emulator.rs");
const LOGGING_ROUTES: &str = include_str!("../../../../emulator-http/src/routes/logging.rs");
const ROUTES: &str = include_str!("../../../../emulator-http/src/routes.rs");
const WEBCHANNEL_ROUTES: &str =
    include_str!("../../../../emulator-http/src/routes/webchannel/mod.rs");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Rules,
    /// Clients are refused, whatever the rules say.
    Owner,
    /// Nobody can use it.
    Refused,
}
use Decision::{Owner, Refused, Rules};

const RPCS: &[(&str, Decision)] = &[
    ("GetDocument", Rules),
    ("ListDocuments", Rules),
    ("UpdateDocument", Refused),
    ("DeleteDocument", Refused),
    ("BatchGetDocuments", Rules),
    ("BeginTransaction", Owner),
    ("Commit", Refused),
    ("Rollback", Owner),
    ("RunQuery", Rules),
    ("ExecutePipeline", Owner),
    ("RunAggregationQuery", Rules),
    ("PartitionQuery", Refused),
    ("Write", Refused),
    ("Listen", Rules),
    ("ListCollectionIds", Owner),
    ("BatchWrite", Refused),
    ("CreateDocument", Refused),
];

/// Sends a request that is fine for the owner.
async fn call(db: &mut TestDb, rpc: &str) -> Result<(), Status> {
    let database = DATABASE_ROOT.to_owned();
    let query = || QuerySpec::collection("c");
    let writes = || {
        WriteBatchSpec::new()
            .put("c/a", fields!({ "v": 2i64 }))
            .into_writes()
    };
    let first = |response: Option<Result<_, Status>>| response.expect("an answer").map(drop);
    match rpc {
        "GetDocument" => db.get("c/a").await.map(drop),
        "ListDocuments" => {
            let list = db.list_docs("c", 0, "", "", None, false, None);
            list.await.map(drop)
        }
        "UpdateDocument" => {
            let request = UpdateDocumentRequest {
                document: Some(Document {
                    name: doc_path("c/a"),
                    ..Default::default()
                }),
                ..Default::default()
            };
            db.raw_grpc().update_document(request).await.map(drop)
        }
        "DeleteDocument" => {
            let request = DeleteDocumentRequest {
                name: doc_path("c/a"),
                ..Default::default()
            };
            db.raw_grpc().delete_document(request).await.map(drop)
        }
        "BatchGetDocuments" => db.batch_get(["c/a"]).await.map(drop),
        "BeginTransaction" => db.begin_rw_txn().await.map(drop),
        "Commit" => {
            let request = CommitRequest {
                database,
                writes: writes(),
                ..Default::default()
            };
            db.raw_grpc().commit(request).await.map(drop)
        }
        "Rollback" => {
            let id = db.project().database(&TestEnv::root_ref()).await;
            let id = id.new_txn(googleapis::google::firestore::v1::TransactionOptions::READ_WRITE);
            let id = Vec::from(id.await.unwrap());
            db.rollback_raw(&id).await
        }
        "RunQuery" => db.query(query()).await.map(drop),
        "ExecutePipeline" => db.pipeline(PipelineSpec::collection("c")).await.map(drop),
        "RunAggregationQuery" => {
            let count = db.aggregate(query(), AggregationSpec::new().count("n"));
            count.await.map(drop)
        }
        "PartitionQuery" => {
            let query = partition_query_request::QueryType::StructuredQuery(StructuredQuery {
                ..query().into_parts().1
            });
            let request = PartitionQueryRequest {
                parent: DOCUMENTS_ROOT.to_owned(),
                query_type: Some(query),
                ..Default::default()
            };
            db.raw_grpc().partition_query(request).await.map(drop)
        }
        "Write" => {
            let open = WriteRequest {
                database,
                ..Default::default()
            };
            let write = WriteRequest {
                stream_token: vec![1],
                writes: writes(),
                ..Default::default()
            };
            let requests = tokio_stream::iter([open, write]);
            let mut answers = db.raw_grpc().write(requests).await?.into_inner();
            first(answers.next().await)?;
            first(answers.next().await)
        }
        "Listen" => {
            let mut listener = db.open_raw_listen().await?;
            listener.send(add(1002, doc("c/a"))).await;
            let batch = listener.next_batch().await?;
            assert!(batch.saw_current);
            Ok(())
        }
        "ListCollectionIds" => db.list_collection_ids("", 0, "", None).await.map(drop),
        "BatchWrite" => {
            let request = BatchWriteRequest {
                database,
                writes: writes(),
                ..Default::default()
            };
            let answer = db.raw_grpc().batch_write(request).await?.into_inner();
            match &answer.status[0] {
                status if status.code == 0 => Ok(()),
                status => Err(Status::new(status.code.into(), &status.message)),
            }
        }
        "CreateDocument" => {
            let request = CreateDocumentRequest {
                parent: DOCUMENTS_ROOT.to_owned(),
                collection_id: "c".to_owned(),
                ..Default::default()
            };
            db.raw_grpc().create_document(request).await.map(drop)
        }
        rpc => panic!("no request for {rpc}"),
    }
}

async fn db() -> TestDb {
    // Standard Edition has no pipelines.
    let mut db = TestEnv::enterprise().build_db();
    db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
    db
}

fn code<T>(result: Result<T, Status>) -> Code {
    result.map_or_else(|status| status.code(), |_| Code::Ok)
}

#[test]
fn every_rpc_has_a_decision() {
    let declared: BTreeSet<_> = PROTO
        .lines()
        .filter_map(|line| line.trim().strip_prefix("rpc ")?.split('(').next())
        .collect();
    let decided: BTreeSet<_> = RPCS.iter().map(|(rpc, _)| *rpc).collect();
    assert_eq!(declared, decided);
}

#[tokio::test]
async fn rpcs_do_what_was_decided() {
    for &(rpc, decision) in RPCS {
        let db = db().await;
        load(&db, DENY_ALL).await;
        let closed = code(call(&mut signed_out(&db), rpc).await);
        load(&db, "match /{doc=**} { allow read, write; }").await;
        let open = code(call(&mut signed_out(&db), rpc).await);
        let expected = match decision {
            Rules => (Code::PermissionDenied, Code::Ok),
            Owner => (Code::PermissionDenied, Code::PermissionDenied),
            Refused => (Code::Unimplemented, Code::Unimplemented),
        };
        assert_eq!((closed, open), expected, "{rpc}");
        if rpc != "PartitionQuery" {
            load(&db, DENY_ALL).await;
            call(&mut owner(&db), rpc).await.unwrap();
        }
    }
}

/// Method, path, and body of a request that is fine for the owner. `{}` stands for the documents
/// root.
const API: &[(&str, &str, &str, Decision)] = &[
    (
        "GET",
        "/v1/projects/test-project/databases/(default)",
        "",
        Owner,
    ),
    (
        "PATCH",
        "/v1/projects/test-project/databases/(default)",
        "{}",
        Owner,
    ),
    ("POST", "{}:listCollectionIds", "{}", Owner),
    ("POST", "{}/c/a:listCollectionIds", "{}", Owner),
    ("POST", "{}:runQuery", QUERY, Rules),
    ("POST", "{}/c/a:runQuery", QUERY, Rules),
    ("POST", "{}:runAggregationQuery", COUNT, Rules),
    ("POST", "{}/c/a:runAggregationQuery", COUNT, Rules),
    ("POST", "{}:batchGet", r#"{"documents":["NAME"]}"#, Rules),
    (
        "POST",
        "{}:commit",
        r#"{"writes":[{"delete":"NAME"}]}"#,
        Refused,
    ),
    ("POST", "{}:batchWrite", "{}", Refused),
    ("POST", "{}:beginTransaction", "{}", Refused),
    ("POST", "{}:rollback", "{}", Refused),
    ("POST", "{}:executePipeline", "{}", Refused),
    ("POST", "{}:partitionQuery", "{}", Refused),
    ("POST", "{}/c/a:partitionQuery", "{}", Refused),
    ("GET", "{}/c", "", Rules),
    ("POST", "{}/c", "{}", Refused),
    ("GET", "{}/c/a", "", Rules),
    ("PATCH", "{}/c/a", "{}", Refused),
    ("DELETE", "{}/c/a", "", Refused),
];
const QUERY: &str = r#"{"structuredQuery":{"from":[{"collectionId":"c"}]}}"#;
const COUNT: &str = r#"{"structuredAggregationQuery":{"structuredQuery":{"from":
    [{"collectionId":"c"}]},"aggregations":[{"alias":"n","count":{}}]}}"#;

/// Routes that only the emulator has. Test tools use them without credentials, to load rules and to
/// clear the database, so they are open like the port itself.
const CONTROL: &[&str] = &[
    "/",
    "/events",
    "/export",
    "/import",
    "/contention",
    "/contention/events",
    "/{*ref}",
    "/{name}",
    "/{name}/{*rest}",
    "/emulator/v1/usage-summary",
    "/emulator/v1/logging",
    "/emulator/v1/logging/",
    "/emulator/v1/logging/{*rest}",
    "/ui/{*path}",
    "/lit-html.js",
];

fn routes(source: &str) -> impl Iterator<Item = &str> {
    let source = source.split("#[cfg(test)]").next().unwrap_or(source);
    let calls = source.split(".route(").skip(1);
    calls.map(|call| call.split('"').nth(1).expect("a literal path"))
}

#[test]
fn every_route_has_a_decision() {
    let routers: Vec<_> = ROUTES
        .split(".nest(")
        .skip(1)
        .filter_map(|call| call.split(',').next())
        .collect();
    let known = [
        r#""/emulator/v1""#,
        r#""/v1/projects""#,
        "webchannel::PREFIX",
        r#""/emulator/v1/logging""#,
    ];
    assert_eq!(routers, known, "check the routes of a new router here");

    // They run the handlers of the RPCs, see `webchannel.rs`.
    for route in routes(WEBCHANNEL_ROUTES) {
        let rpc = route.trim_start_matches('/').strip_suffix("/channel");
        assert!(
            RPCS.iter().any(|(name, _)| Some(*name) == rpc),
            "no decision for {route}"
        );
    }

    let control: Vec<_> = [CONTROL_ROUTES, LOGGING_ROUTES, ROUTES]
        .into_iter()
        .flat_map(routes)
        .collect();
    for route in control {
        assert!(CONTROL.contains(&route), "no decision for {route}");
    }

    let database = "/{project_id}/databases/{database_id}";
    for route in routes(API_ROUTES) {
        let route = route.strip_prefix(database).expect(route);
        let route = route.strip_prefix("/documents").unwrap_or(route);
        let decided = match route {
            // Decided by method, below.
            "" | "/{*tail}" => true,
            verb => API
                .iter()
                .any(|(_, path, ..)| path.strip_prefix("{}") == Some(verb)),
        };
        assert!(decided, "no decision for {route}");
    }

    // What the catch-all routes do: `(Method::POST, Ref::Document(_), Some("verb")) =>`.
    let arms = API_DISPATCH
        .split("match (method, parsed_ref, verb) {")
        .nth(1)
        .unwrap();
    let arms = arms.split("(method, target_ref, verb) =>").next().unwrap();
    for arm in arms.split("(Method::").skip(1) {
        let arm = arm.split("=>").next().unwrap();
        let method = arm.split(',').next().unwrap();
        let verb = arm
            .split("Some(\"")
            .nth(1)
            .and_then(|v| v.split('"').next());
        for (kind, path) in [
            ("Root", "{}"),
            ("Collection", "{}/c"),
            ("Document", "{}/c/a"),
        ] {
            if arm.contains(&format!("Ref::{kind}")) {
                let decided = API.iter().any(|(m, p, ..)| {
                    let rest = p.strip_prefix(path);
                    m == &method
                        && match verb {
                            Some(verb) => rest.and_then(|r| r.strip_prefix(':')) == Some(verb),
                            None if arm.contains("Some(v)") => {
                                rest.is_some_and(|r| r.starts_with(':'))
                            }
                            None => rest == Some(""),
                        }
                });
                assert!(decided, "no decision for {method} {path} {verb:?}");
            }
        }
    }
}

#[tokio::test]
async fn routes_do_what_was_decided() {
    for &(method, path, body, decision) in API {
        let uri = match path.strip_prefix("{}") {
            Some(rest) => format!("/v1/{DOCUMENTS_ROOT}{rest}"),
            None => path.to_owned(),
        };
        let method: Method = method.parse().unwrap();
        let body = body.replace("NAME", &doc_path("c/a"));
        let body = (!body.is_empty()).then(|| serde_json::from_str(&body).unwrap());
        let send = |db: TestDb| {
            let (method, uri, body) = (method.clone(), uri.clone(), body.clone());
            async move { rest(&db, method, &uri, body).await.0 }
        };

        let db = db().await;
        load(&db, DENY_ALL).await;
        let closed = send(signed_out(&db)).await;
        load(&db, "match /{doc=**} { allow read, write; }").await;
        let open = send(signed_out(&db)).await;
        let expected = match decision {
            Rules => (StatusCode::FORBIDDEN, StatusCode::OK),
            Owner => (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN),
            Refused => (StatusCode::NOT_IMPLEMENTED, StatusCode::NOT_IMPLEMENTED),
        };
        assert_eq!((closed, open), expected, "{method} {path}");
        if decision != Refused {
            load(&db, DENY_ALL).await;
            assert_eq!(send(owner(&db)).await, StatusCode::OK, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn test_tools_need_no_credentials_for_control_routes() {
    let db = db().await;
    load(&db, DENY_ALL).await;
    let client = signed_out(&db);
    for path in [
        "/emulator/v1",
        "/emulator/v1/export",
        "/emulator/v1/usage-summary",
    ] {
        assert_eq!(
            rest(&client, Method::GET, path, None).await.0,
            StatusCode::OK
        );
    }
    let clear = format!("/emulator/v1/{DOCUMENTS_ROOT}");
    let (status, body) = rest(&client, Method::DELETE, &clear, None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({})));
    assert_eq!(
        owner(&db).get("c/a").await.unwrap_err().code(),
        Code::NotFound
    );
}
