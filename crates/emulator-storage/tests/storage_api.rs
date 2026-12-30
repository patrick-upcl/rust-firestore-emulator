#![allow(unused_crate_dependencies)]

use std::time::Duration;

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode},
};
use googletest::prelude::*;
use rstest::rstest;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Reply {
    status:  StatusCode,
    headers: HeaderMap,
    body:    Bytes,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("a JSON body")
    }

    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "storage.test:9199");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(body.into()).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    Reply {
        status:  parts.status,
        headers: parts.headers,
        body:    to_bytes(body, usize::MAX).await.unwrap(),
    }
}

async fn get(router: &Router, uri: &str) -> Reply {
    send(router, Method::GET, uri, &[], Body::empty()).await
}

const MULTIPART: [(&str, &str); 2] = [
    ("x-goog-upload-protocol", "multipart"),
    ("content-type", "multipart/related; boundary=b42"),
];

fn multipart(metadata: &Value, data: &str) -> String {
    format!(
        "--b42\r\nContent-Type: application/json; \
         charset=utf-8\r\n\r\n{metadata}\r\n--b42\r\nContent-Type: \
         text/plain\r\n\r\n{data}\r\n--b42--"
    )
}

async fn put(router: &Router, name: &str, data: &str) -> Reply {
    let uri = format!("/v0/b/bucket/o?name={name}");
    let body = multipart(&json!({}), data);
    send(router, Method::POST, &uri, &MULTIPART, body).await
}

#[gtest]
#[tokio::test]
async fn multipart_upload_returns_and_stores_metadata() {
    let router = emulator_storage::router();
    let metadata = json!({
        "name": "a/b c.txt",
        "contentType": "text/css",
        "cacheControl": "max-age=5",
        "metadata": { "color": "red" },
    });
    let reply = send(
        &router,
        Method::POST,
        "/v0/b/bucket/o?name=a%2Fb%20c.txt",
        &MULTIPART,
        multipart(&metadata, "123456789"),
    )
    .await;

    expect_eq!(reply.status, StatusCode::OK);
    let stored = reply.json();
    for (field, value) in [
        ("bucket", json!("bucket")),
        ("name", json!("a/b c.txt")),
        ("size", json!("9")),
        ("contentType", json!("text/css")),
        ("cacheControl", json!("max-age=5")),
        ("metadata", json!({ "color": "red" })),
        ("metageneration", json!("1")),
        // Published check values for the input "123456789".
        ("md5Hash", json!("JfnnlDI7RTiF9RgfG2JNCw==")),
        ("crc32c", json!("4waSgw==")),
    ] {
        expect_eq!(stored[field], value, "{field}");
    }
    expect_eq!(stored["downloadTokens"].as_str().map(str::len), Some(36));

    let uri = "/v0/b/bucket/o/a%2Fb%20c.txt";
    expect_eq!(get(&router, uri).await.json(), stored);
    let media = get(&router, &format!("{uri}?alt=media")).await;
    expect_eq!(media.status, StatusCode::OK);
    expect_eq!(&media.body[..], b"123456789");
    expect_eq!(media.header("content-type"), "text/css");
    expect_eq!(media.header("cache-control"), "max-age=5");
}

#[gtest]
#[tokio::test]
async fn multipart_upload_keeps_data_that_looks_like_a_boundary() {
    let router = emulator_storage::router();
    let data = "\r\n--b42\r\n\r\n--b42--\r\n";
    expect_eq!(put(&router, "x", data).await.status, StatusCode::OK);
    let media = get(&router, "/v0/b/bucket/o/x?alt=media").await;
    expect_eq!(&media.body[..], data.as_bytes());
}

#[rstest]
#[case::no_boundary(&[MULTIPART[0], ("content-type", "multipart/related")], "--b42")]
#[case::empty(&MULTIPART, "")]
#[case::one_part(&MULTIPART, "--b42\r\n\r\n{}\r\n--b42--")]
#[case::not_closed(&MULTIPART, "--b42\r\n\r\n{}\r\n--b42\r\n\r\ndata")]
#[case::invalid_json(&MULTIPART, "--b42\r\n\r\n{\r\n--b42\r\n\r\ndata\r\n--b42--")]
#[case::json_array(&MULTIPART, "--b42\r\n\r\n[]\r\n--b42\r\n\r\ndata\r\n--b42--")]
#[case::wrong_type(&MULTIPART, "--b42\r\n\r\n{\"contentType\":1}\r\n--b42\r\n\r\nd\r\n--b42--")]
#[case::wrong_custom_type(
    &MULTIPART,
    "--b42\r\n\r\n{\"metadata\":{\"a\":{}}}\r\n--b42\r\n\r\nd\r\n--b42--"
)]
#[case::wrong_md5(
    &MULTIPART,
    "--b42\r\n\r\n{\"md5Hash\":\"AAAA\"}\r\n--b42\r\n\r\nd\r\n--b42--"
)]
#[case::unknown_protocol(&[], "data")]
#[tokio::test]
async fn invalid_uploads_are_refused(#[case] headers: &[(&str, &str)], #[case] body: &'static str) {
    let router = emulator_storage::router();
    let uri = "/v0/b/bucket/o?name=x";
    let reply = send(&router, Method::POST, uri, headers, body).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"]["code"], 400);
    let stored = get(&router, "/v0/b/bucket/o/x").await;
    assert_eq!(stored.status, StatusCode::NOT_FOUND);
}

#[rstest]
#[case("")]
#[case("a//b")]
#[case("a/")]
#[case("/a")]
#[case("..")]
#[case("a%0Ab")]
#[tokio::test]
async fn unsupported_names_are_refused(#[case] name: &str) {
    let reply = put(&emulator_storage::router(), name, "x").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

const CHUNK: &str = "x-goog-upload-command";
const OFFSET: &str = "x-goog-upload-offset";

async fn start(router: &Router) -> String {
    let reply = send(
        router,
        Method::POST,
        "/v0/b/bucket/o?name=big",
        &[
            ("x-goog-upload-protocol", "resumable"),
            (CHUNK, "start"),
            ("x-goog-upload-header-content-type", "image/png"),
        ],
        "{}",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("x-goog-upload-status"), "active");
    let url = reply.header("x-goog-upload-url");
    let path = url.strip_prefix("http://storage.test:9199").unwrap();
    path.to_owned()
}

#[gtest]
#[tokio::test]
async fn resumable_upload_stores_nothing_before_it_is_finalized() {
    let router = emulator_storage::router();
    let url = start(&router).await;
    let post = |command, offset, body: &'static str| {
        let (router, url) = (router.clone(), url.clone());
        async move {
            let headers = [(CHUNK, command), (OFFSET, offset)];
            send(&router, Method::POST, &url, &headers, body).await
        }
    };

    let reply = post("upload", "0", "hello ").await;
    expect_eq!(reply.header("x-goog-upload-status"), "active");
    let query = post("query", "", "").await;
    expect_eq!(query.header("x-goog-upload-status"), "active");
    expect_eq!(query.header("x-goog-upload-size-received"), "6");
    let missing = get(&router, "/v0/b/bucket/o/big").await;
    expect_eq!(missing.status, StatusCode::NOT_FOUND);

    let wrong = post("upload, finalize", "0", "world").await;
    expect_eq!(wrong.status, StatusCode::BAD_REQUEST);

    let reply = post("upload, finalize", "6", "world").await;
    expect_eq!(reply.header("x-goog-upload-status"), "final");
    expect_eq!(reply.json()["contentType"], "image/png");
    let media = get(&router, "/v0/b/bucket/o/big?alt=media").await;
    expect_eq!(&media.body[..], b"hello world");

    let query = post("query", "", "").await;
    expect_eq!(query.header("x-goog-upload-status"), "final");
    expect_eq!(query.header("x-goog-upload-size-received"), "11");
    let again = post("upload", "11", "!").await;
    expect_eq!(again.status, StatusCode::BAD_REQUEST);
}

#[gtest]
#[tokio::test]
async fn resumable_upload_can_be_finalized_without_data_and_cancelled() {
    let router = emulator_storage::router();
    let url = start(&router).await;
    let headers = [(CHUNK, "finalize"), (OFFSET, "0")];
    let reply = send(&router, Method::POST, &url, &headers, "ignored").await;
    expect_eq!(reply.json()["size"], "0");

    let url = start(&router).await;
    let reply = send(&router, Method::POST, &url, &[(CHUNK, "cancel")], "").await;
    expect_eq!(reply.header("x-goog-upload-status"), "cancelled");
    let reply = send(&router, Method::POST, &url, &[(CHUNK, "query")], "").await;
    expect_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[gtest]
#[tokio::test(start_paused = true)]
async fn abandoned_uploads_are_forgotten() {
    let router = emulator_storage::router();
    let url = start(&router).await;

    let silent = Body::from_stream(tokio_stream::pending::<std::io::Result<Bytes>>());
    let headers = [(CHUNK, "upload"), (OFFSET, "0")];
    let reply = send(&router, Method::POST, &url, &headers, silent).await;
    expect_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);

    tokio::time::advance(Duration::from_secs(601)).await;
    let reply = send(&router, Method::POST, &url, &[(CHUNK, "query")], "").await;
    expect_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[gtest]
#[tokio::test]
async fn too_many_uploads_drop_the_oldest() {
    let router = emulator_storage::router();
    let oldest = start(&router).await;
    for _ in 0..1000 {
        start(&router).await;
    }
    let reply = send(&router, Method::POST, &oldest, &[(CHUNK, "query")], "").await;
    expect_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[gtest]
#[tokio::test]
async fn update_merges_metadata_and_null_removes_it() {
    let router = emulator_storage::router();
    let created = put(&router, "x", "data").await.json();
    let patch = |body: Value| {
        let router = router.clone();
        async move {
            let body = body.to_string();
            send(&router, Method::PATCH, "/v0/b/bucket/o/x", &[], body).await
        }
    };

    let updated = patch(json!({ "contentLanguage": "de", "metadata": { "a": "1", "b": "2" } }));
    let updated = updated.await.json();
    expect_eq!(updated["generation"], created["generation"]);
    expect_eq!(updated["metageneration"], "2");
    expect_eq!(updated["contentType"], "text/plain");

    let updated = patch(json!({ "contentLanguage": null, "metadata": { "a": null } })).await;
    expect_eq!(updated.json()["metadata"], json!({ "b": "2" }));
    expect_eq!(updated.json()["contentLanguage"], Value::Null);

    let invalid = patch(json!({ "contentLanguage": "fr", "metadata": { "c": 1 } })).await;
    expect_eq!(invalid.status, StatusCode::BAD_REQUEST);
    let large = patch(json!({ "metadata": { "c": "x".repeat(70_000) } })).await;
    expect_eq!(large.status, StatusCode::BAD_REQUEST);
    let stored = get(&router, "/v0/b/bucket/o/x").await.json();
    expect_eq!(stored, updated.json());
}

#[gtest]
#[tokio::test]
async fn overwriting_starts_a_new_generation() {
    let router = emulator_storage::router();
    let first = put(&router, "x", "same").await.json();
    let second = put(&router, "x", "same").await.json();
    expect_eq!(first["md5Hash"], second["md5Hash"]);
    expect_ne!(first["generation"], second["generation"]);
    expect_ne!(first["downloadTokens"], second["downloadTokens"]);
}

#[rstest]
#[case("bytes=0-3", 206, "0123", "bytes 0-3/10")]
#[case("bytes=0-100", 206, "0123456789", "bytes 0-9/10")]
#[case("bytes=7-", 206, "789", "bytes 7-9/10")]
#[case("bytes=-2", 206, "89", "bytes 8-9/10")]
#[case("bytes=10-", 416, "", "bytes */10")]
#[case("bytes=-0", 416, "", "bytes */10")]
#[case("bytes=3-1", 200, "0123456789", "")]
#[case("bytes=0-1,3-4", 200, "0123456789", "")]
#[case("bytes=0-99999999999999999999999", 200, "0123456789", "")]
#[case("nonsense", 200, "0123456789", "")]
#[tokio::test]
async fn ranges(
    #[case] range: &str,
    #[case] status: u16,
    #[case] body: &str,
    #[case] content_range: &str,
) {
    let router = emulator_storage::router();
    put(&router, "x", "0123456789").await;
    let uri = "/v0/b/bucket/o/x?alt=media";
    let reply = send(&router, Method::GET, uri, &[("range", range)], "").await;
    assert_eq!(reply.status, status);
    assert_eq!(&reply.body[..], body.as_bytes());
    assert_eq!(reply.header("content-range"), content_range);
}

#[gtest]
#[tokio::test]
async fn empty_objects_ignore_ranges_and_bad_header_values_are_left_out() {
    let router = emulator_storage::router();
    put(&router, "x", "").await;
    let patch = json!({ "contentDisposition": "a\nb" }).to_string();
    let reply = send(&router, Method::PATCH, "/v0/b/bucket/o/x", &[], patch).await;
    expect_eq!(reply.status, StatusCode::OK);
    let uri = "/v0/b/bucket/o/x?alt=media";
    let reply = send(&router, Method::GET, uri, &[("range", "bytes=0-5")], "").await;
    expect_eq!(reply.status, StatusCode::OK);
    expect_eq!(reply.header("content-disposition"), "");
}

#[gtest]
#[tokio::test]
async fn list_folds_folders_and_pages() {
    let router = emulator_storage::router();
    for name in ["a", "dir/1", "dir/2", "dir/sub/3", "dir/sub/4", "dir0", "z"] {
        put(&router, name, "x").await;
    }
    let list = |query: String| {
        let router = router.clone();
        async move {
            let page = get(&router, &format!("/v0/b/bucket/o?{query}"))
                .await
                .json();
            let names = page["items"].as_array().unwrap().iter();
            let names: Vec<_> = names.map(|item| item["name"].clone()).collect();
            (
                page["prefixes"].clone(),
                json!(names),
                page["nextPageToken"].clone(),
            )
        }
    };

    let (prefixes, items, next) = list("prefix=&delimiter=/".to_owned()).await;
    expect_eq!(prefixes, json!(["dir/"]));
    expect_eq!(items, json!(["a", "dir0", "z"]));
    expect_eq!(next, Value::Null);

    let (prefixes, items, _) = list("prefix=dir/&delimiter=/".to_owned()).await;
    expect_eq!(prefixes, json!(["dir/sub/"]));
    expect_eq!(items, json!(["dir/1", "dir/2"]));

    let (_, items, _) = list("prefix=dir/sub".to_owned()).await;
    expect_eq!(items, json!(["dir/sub/3", "dir/sub/4"]));

    let mut seen = Vec::new();
    let mut token = String::new();
    loop {
        let query = format!("delimiter=/&maxResults=1&pageToken={token}");
        let (prefixes, items, next) = list(query).await;
        seen.push(json!([prefixes, items]));
        match next.as_str() {
            Some(next) => token = next.to_owned(),
            None => break,
        }
    }
    expect_eq!(
        json!(seen),
        json!([[[], ["a"]], [["dir/"], []], [[], ["dir0"]], [[], ["z"]]])
    );

    let invalid = get(&router, "/v0/b/bucket/o?pageToken=%25").await;
    expect_eq!(invalid.status, StatusCode::BAD_REQUEST);
}

#[gtest]
#[tokio::test]
async fn delete_and_reset() {
    let router = emulator_storage::router();
    put(&router, "x", "1").await;
    put(&router, "y", "2").await;
    let delete = async || {
        send(&router, Method::DELETE, "/v0/b/bucket/o/x", &[], "")
            .await
            .status
    };
    expect_eq!(delete().await, StatusCode::NO_CONTENT);
    expect_eq!(delete().await, StatusCode::NOT_FOUND);

    let reset = send(&router, Method::POST, "/internal/reset", &[], "").await;
    expect_eq!(reset.status, StatusCode::OK);
    let list = get(&router, "/v0/b/bucket/o").await.json();
    expect_eq!(list, json!({ "prefixes": [], "items": [] }));
}

#[gtest]
#[tokio::test]
async fn cors_allows_credentials_and_exposes_upload_headers() {
    let router = emulator_storage::router();
    let headers = [
        ("origin", "http://localhost:3000"),
        ("access-control-request-method", "POST"),
        (
            "access-control-request-headers",
            "authorization,x-goog-upload-command",
        ),
    ];
    let reply = send(&router, Method::OPTIONS, "/v0/b/bucket/o", &headers, "").await;
    expect_eq!(reply.status, StatusCode::OK);
    expect_eq!(reply.header("access-control-allow-origin"), "*");
    expect_eq!(
        reply.header("access-control-allow-headers"),
        "authorization,x-goog-upload-command"
    );
    let reply = send(&router, Method::GET, "/v0/b/b/o/none", &headers[..1], "").await;
    expect_eq!(reply.status, StatusCode::NOT_FOUND);
    expect_eq!(reply.header("access-control-allow-origin"), "*");
    expect_true!(
        reply
            .header("access-control-expose-headers")
            .contains("x-goog-upload-url")
    );
}

/// Sends `body` to the JSON API of server SDKs.
async fn upload_range(router: &Router, url: &str, range: &str, body: &'static str) -> Reply {
    send(router, Method::PUT, url, &[("content-range", range)], body).await
}

async fn start_upload(router: &Router, name: &str) -> String {
    let uri = format!("/upload/storage/v1/b/bucket/o?uploadType=resumable&name={name}");
    let headers = [("x-upload-content-type", "text/css")];
    let reply = send(router, Method::POST, &uri, &headers, "{}").await;
    assert_eq!(reply.status, StatusCode::OK);
    let url = reply.header("location");
    let url = url.strip_prefix("http://storage.test:9199").unwrap();
    assert!(url.starts_with("/upload/storage/v1/b/bucket/o?"));
    url.to_owned()
}

#[rstest]
#[case::node("")]
#[case::others("/storage/v1")]
#[case::python_downloads("/download/storage/v1")]
#[tokio::test]
async fn server_sdks_work_with_objects(#[case] prefix: &str) {
    let router = emulator_storage::router();
    let metadata = json!({ "name": "a/b", "metadata": { "k": "v" }, "crc32c": "4waSgw==" });
    let reply = send(
        &router,
        Method::POST,
        "/upload/storage/v1/b/bucket/o?uploadType=multipart",
        &MULTIPART[1..],
        multipart(&metadata, "123456789"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let generation = reply.json()["generation"].as_str().unwrap().to_owned();

    let object = format!("{prefix}/b/bucket/o/a%2Fb");
    let listed = get(&router, &format!("{prefix}/b/bucket/o?prefix=a")).await;
    assert_eq!(listed.json()["items"], json!([reply.json()]));
    let data = get(
        &router,
        &format!("{object}?alt=media&generation={generation}"),
    )
    .await;
    assert_eq!(data.body, "123456789");
    let patch = json!({ "contentType": "text/css", "metadata": { "k": null } }).to_string();
    let patched = send(&router, Method::PATCH, &object, &[], patch)
        .await
        .json();
    assert_eq!(patched["contentType"], "text/css");
    assert_eq!(patched["metadata"], Value::Null);

    let old = send(
        &router,
        Method::DELETE,
        &format!("{object}?generation=1"),
        &[],
        "",
    )
    .await;
    assert_eq!(old.status, StatusCode::NOT_FOUND);
    let deleted = send(&router, Method::DELETE, &object, &[], "").await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(get(&router, &object).await.status, StatusCode::NOT_FOUND);
}

#[gtest]
#[tokio::test]
async fn server_sdks_upload_in_chunks() {
    let router = emulator_storage::router();
    let url = start_upload(&router, "x").await;
    let none = upload_range(&router, &url, "bytes */9", "").await;
    expect_eq!(none.status, StatusCode::PERMANENT_REDIRECT);
    expect_eq!(none.header("range"), "");
    for range in ["bytes 0-4/9", "bytes */9"] {
        let body = if range.contains('*') { "" } else { "12345" };
        let reply = upload_range(&router, &url, range, body).await;
        expect_eq!(reply.status, StatusCode::PERMANENT_REDIRECT, "{range}");
        expect_eq!(reply.header("range"), "bytes=0-4", "{range}");
    }
    let gap = upload_range(&router, &url, "bytes 7-8/9", "89").await;
    expect_eq!(gap.status, StatusCode::BAD_REQUEST);
    let done = upload_range(&router, &url, "bytes 5-8/9", "6789").await;
    expect_eq!(done.status, StatusCode::OK);
    expect_eq!(done.json()["size"], "9");
    expect_eq!(done.json()["contentType"], "text/css");
    expect_eq!(done.json()["crc32c"], "4waSgw==");
    let again = upload_range(&router, &url, "bytes */9", "").await;
    expect_eq!(again.status, StatusCode::GONE);
}

#[rstest]
#[case::rest_of_unknown_length("bytes 0-*/*", "123", "3")]
#[case::empty("bytes */0", "", "0")]
#[tokio::test]
async fn server_sdks_upload_in_one_request(
    #[case] range: &str,
    #[case] body: &'static str,
    #[case] size: &str,
) {
    let router = emulator_storage::router();
    let url = start_upload(&router, "x").await;
    let done = upload_range(&router, &url, range, body).await;
    assert_eq!(done.status, StatusCode::OK);
    assert_eq!(done.json()["size"], size);
}

#[rstest]
#[case(Method::GET, "/b/bucket", "", "GET /b/bucket")]
#[case(
    Method::POST,
    "/b/bucket/o/x/rewriteTo/b/bucket/o/y",
    "{}",
    "rewriteTo"
)]
#[case(Method::PUT, "/storage/v1/b/bucket/o/x", "{}", "PUT /storage/v1")]
#[case(Method::GET, "/b/bucket/o?versions=true", "", "'versions'")]
#[case(
    Method::DELETE,
    "/b/bucket/o/x?ifGenerationMatch=1",
    "",
    "'ifGenerationMatch'"
)]
#[case(Method::PATCH, "/b/bucket/o/x", r#"{"acl":[]}"#, "'acl'")]
#[case(
    Method::PATCH,
    "/b/bucket/o/x",
    r#"{"storageClass":"NEARLINE"}"#,
    "'storageClass'"
)]
#[case(
    Method::PATCH,
    "/b/bucket/o/x",
    r#"{"metadata":{"firebaseStorageDownloadTokens":"t"}}"#,
    "'firebaseStorageDownloadTokens'"
)]
#[case(
    Method::POST,
    "/upload/storage/v1/b/bucket/o?uploadType=media&name=x",
    "",
    "'media'"
)]
#[tokio::test]
async fn the_rest_of_the_json_api_is_not_implemented(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] body: &'static str,
    #[case] what: &str,
) {
    let router = emulator_storage::router();
    put(&router, "x", "data").await;
    let reply = send(&router, method, uri, &[], body).await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    let message = reply.json()["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        message.starts_with("Not implemented in this emulator"),
        "{message}"
    );
    assert!(message.contains(what), "{message}");
    assert_eq!(
        get(&router, "/v0/b/bucket/o/x").await.status,
        StatusCode::OK
    );
}
