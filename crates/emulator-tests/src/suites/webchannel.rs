//! `Write` and `Listen` over WebChannel, as the Firebase client SDK uses them in browsers.

use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use googleapis::fields;
use googletest::prelude::*;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_stream::StreamExt;

use crate::harness::{
    builders::doc_path,
    client::TestDb,
    env::{DATABASE_ROOT, TestEnv},
};

const SERVICE: &str = "/google.firestore.v1.Firestore";
/// What the server may keep for a client that does not acknowledge anything, plus one message.
const MAX_OUTSTANDING_BYTES: u64 = 3 * 1024 * 1024;

/// Encodes everything but letters and digits, a superset of what `encodeURIComponent` does.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => char::from(byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn form(offset: u64, messages: &[Value]) -> String {
    let mut form = format!("count={}&ofs={offset}", messages.len());
    for (index, message) in messages.iter().enumerate() {
        form += &format!("&req{index}___data__={}", encode(&message.to_string()));
    }
    form
}

/// Takes the first `<length>\n<json>` chunk off `text`.
fn take_chunk(text: &mut String) -> Option<Value> {
    let (length, rest) = text.split_once('\n')?;
    let length: usize = length.parse().expect("length of the chunk");
    let units: Vec<u16> = rest.encode_utf16().collect();
    let json = String::from_utf16(units.get(..length)?).unwrap();
    let chunk = serde_json::from_str(&json).expect("JSON chunk");
    *text = rest[json.len()..].to_owned();
    Some(chunk)
}

pub(super) struct Channel {
    db:  TestDb,
    url: String,
}

impl Channel {
    async fn open(db: &TestDb, rpc: &str, first: Value) -> Self {
        Self::open_as(db, Some("Bearer owner"), rpc, first).await
    }

    /// Sends the credentials in the body of the first request, like the SDK.
    pub(super) async fn open_as(
        db: &TestDb,
        authorization: Option<&str>,
        rpc: &str,
        first: Value,
    ) -> Self {
        let url = format!("{SERVICE}/{rpc}/channel?VER=8&CVER=22&RID=1");
        let authorization =
            authorization.map_or_else(String::new, |value| format!("Authorization:{value}\r\n"));
        let headers = encode(&format!("{authorization}X-Goog-Api-Key:k\r\n"));
        let body = format!("headers={headers}&{}", form(0, &[first]));
        let (status, answer) = post(db, &url, body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer[0][0], 0);
        let hello = &answer[0][1];
        let sid = hello[1].as_str().unwrap();
        assert_eq!(*hello, json!(["c", sid, "", 8, 12, 30000]));
        Self {
            db:  db.clone(),
            url: format!("{SERVICE}/{rpc}/channel?VER=8&SID={sid}"),
        }
    }

    /// The same session, with a header that later requests of the SDK do not have.
    pub(super) fn with_authorization(&self, authorization: &str) -> Self {
        Self {
            db:  self.db.with_authorization(Some(authorization)),
            url: self.url.clone(),
        }
    }

    async fn open_write(db: &TestDb) -> Self {
        Self::open(db, "Write", json!({ "database": DATABASE_ROOT })).await
    }

    async fn open_listen(db: &TestDb, documents: &str) -> Self {
        Self::open(
            db,
            "Listen",
            json!({ "database": DATABASE_ROOT, "addTarget": {
                "targetId": 2, "documents": { "documents": [doc_path(documents)] }
            } }),
        )
        .await
    }

    pub(super) async fn send(
        &self,
        offset: u64,
        acknowledged: u64,
        message: Value,
    ) -> (StatusCode, Value) {
        post(
            &self.db,
            &format!("{}&RID=2&AID={acknowledged}", self.url),
            form(offset, &[message]),
        )
        .await
    }

    pub(super) async fn connect(&self, acknowledged: u64, params: &str) -> BackChannel {
        let url = format!(
            "{}&RID=rpc&TYPE=xmlhttp&AID={acknowledged}{params}",
            self.url
        );
        let (status, body) = self.db.http_stream(&url).await;
        assert_eq!(status, StatusCode::OK);
        BackChannel {
            body,
            text: String::new(),
        }
    }

    /// One long polling request.
    async fn poll(&self, acknowledged: u64) -> Value {
        let mut back_channel = self.connect(acknowledged, "&CI=1").await;
        let chunk = back_channel.next().await.expect("one chunk");
        assert_eq!(back_channel.next().await, None);
        chunk
    }
}

pub(super) struct BackChannel {
    body: BodyDataStream,
    text: String,
}

impl BackChannel {
    async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(chunk) = take_chunk(&mut self.text) {
                return Some(chunk);
            }
            let data = timeout(Duration::from_secs(60), self.body.next())
                .await
                .expect("timed out waiting for the back channel")?
                .unwrap();
            self.text += str::from_utf8(&data).unwrap();
        }
    }

    /// The next messages with their ids, without keep-alives.
    pub(super) async fn messages(&mut self) -> Vec<Value> {
        loop {
            let chunk = self.next().await.expect("back channel is open");
            if chunk[0][1] != json!(["noop"]) {
                return chunk.as_array().unwrap().clone();
            }
        }
    }
}

async fn post(db: &TestDb, url: &str, body: String) -> (StatusCode, Value) {
    let (status, bytes) = db
        .http_raw_body(
            Method::POST,
            url,
            Some("application/x-www-form-urlencoded;charset=utf-8"),
            body,
        )
        .await;
    let mut text = String::from_utf8(bytes.to_vec()).unwrap();
    let answer = if status == StatusCode::OK {
        take_chunk(&mut text).unwrap_or_default()
    } else {
        serde_json::from_str(&text).unwrap()
    };
    (status, answer)
}

fn increment(rel_doc: &str) -> Value {
    json!({ "streamToken": "AA==", "writes": [{
        "update": { "name": doc_path(rel_doc) },
        "updateMask": {},
        "updateTransforms": [{ "fieldPath": "n", "increment": { "integerValue": "1" } }]
    }] })
}

#[gtest]
#[tokio::test]
async fn write_stream_streams_its_answers() {
    let mut db = TestEnv::new().build_db();
    let channel = Channel::open_write(&db).await;
    let mut back_channel = channel.connect(0, "&CI=0").await;

    let messages = back_channel.messages().await;
    assert_eq!(messages.len(), 1);
    expect_eq!(messages[0][0], 1);
    let opened = &messages[0][1][0];
    expect_true!(opened["streamId"].is_string());
    expect_true!(opened["streamToken"].is_string());

    let name = "c/é 😀";
    let (_, status) = channel.send(1, 1, increment(name)).await;
    expect_eq!(status[0], 1, "there is a back channel");
    let messages = back_channel.messages().await;
    expect_eq!(messages[0][0], 2);
    let answer = &messages[0][1][0];
    expect_eq!(
        answer["writeResults"][0]["transformResults"],
        json!([{ "integerValue": "1" }])
    );
    expect_true!(answer["commitTime"].is_string());
    expect_eq!(db.get(name).await.unwrap().fields, fields!({ "n": 1i64 }));
}

#[gtest]
#[tokio::test]
async fn an_error_ends_the_stream_with_its_status() {
    let db = TestEnv::new().build_db();
    let channel = Channel::open_write(&db).await;
    let mut back_channel = channel.connect(0, "&CI=0").await;
    back_channel.messages().await;

    let write = json!({ "writes": [{
        "update": { "name": doc_path("c/a") }, "currentDocument": { "exists": true }
    }] });
    channel.send(1, 1, write).await;
    let messages = back_channel.messages().await;
    let error = &messages[0][1][0]["error"];
    expect_eq!(error["status"], "NOT_FOUND");
    expect_true!(error["message"].as_str().unwrap().contains("c/a"));
    let mut rest = messages[1..].to_vec();
    if rest.is_empty() {
        rest = back_channel.messages().await;
    }
    expect_eq!(rest, [json!([3, ["close"]])]);
    expect_eq!(back_channel.next().await, None);

    // Late messages are accepted: the client may not have seen the error yet.
    let (status, _) = channel.send(2, 1, increment("c/a")).await;
    expect_eq!(status, StatusCode::OK);
}

#[gtest]
#[tokio::test]
async fn reconnecting_sends_everything_after_the_last_seen_message_again() {
    let mut db = TestEnv::new().build_db();
    db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
    let channel = Channel::open_listen(&db, "c/a").await;
    let mut lost = channel.connect(0, "&CI=0").await;
    let mut seen = Vec::new();
    while seen.len() < 4 {
        seen.extend(lost.messages().await);
    }
    let ids: Vec<_> = seen.iter().map(|m| m[0].as_u64().unwrap()).collect();
    assert_eq!(ids, [1, 2, 3, 4]);
    expect_eq!(seen[0][1][0]["targetChange"]["targetChangeType"], "ADD");
    expect_eq!(
        seen[1][1][0]["documentChange"]["document"]["fields"],
        json!({ "v": { "integerValue": "1" } })
    );
    expect_eq!(seen[1][1][0]["documentChange"]["targetIds"], json!([2]));
    expect_eq!(seen[2][1][0]["targetChange"]["targetChangeType"], "CURRENT");
    expect_true!(seen[3][1][0]["targetChange"]["readTime"].is_string());

    // The new back channel replaces the old one, which the server may not know to be dead.
    let mut back_channel = channel.connect(1, "&CI=0").await;
    expect_eq!(lost.next().await, None);
    expect_eq!(back_channel.messages().await, seen[1..]);
    drop(lost);

    db.put("c/a", fields!({ "v": 2i64 })).await.unwrap();
    expect_eq!(back_channel.messages().await[0][0], 5);
    drop(back_channel);

    let (_, status) = channel
        .send(
            1,
            4,
            json!({ "database": DATABASE_ROOT, "removeTarget": 2 }),
        )
        .await;
    expect_eq!(status[0], 0, "the back channel is missing");
    expect_eq!(channel.poll(4).await[0][0], 5);
}

#[gtest]
#[tokio::test]
async fn repeated_requests_are_applied_once_and_gaps_refused() {
    let mut db = TestEnv::new().build_db();
    let channel = Channel::open_write(&db).await;
    channel.send(1, 0, increment("c/a")).await;
    channel.send(1, 0, increment("c/a")).await;
    let url = format!("{}&RID=3&AID=0", channel.url);
    post(&db, &url, form(1, &[increment("c/a"), increment("c/a")])).await;

    let (status, answer) = channel.send(4, 0, increment("c/a")).await;
    expect_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

    let mut last_id = 0;
    while last_id < 3 {
        let chunk = channel.poll(last_id).await;
        last_id = chunk.as_array().unwrap().last().unwrap()[0]
            .as_u64()
            .unwrap();
    }
    expect_eq!(db.get("c/a").await.unwrap().fields, fields!({ "n": 2i64 }));
}

#[gtest]
#[tokio::test(start_paused = true)]
async fn silence_is_filled_with_keep_alives() {
    let db = TestEnv::new().build_db();
    let channel = Channel::open_write(&db).await;
    let hello = channel.poll(0).await;
    expect_eq!(hello[0][0], 1);

    // At once, so that the client sees that no proxy buffers the answer; then regularly.
    let mut back_channel = channel.connect(1, "&CI=0").await;
    let start = tokio::time::Instant::now();
    for expected in [0, 30, 60] {
        expect_eq!(back_channel.next().await, Some(json!([[1, ["noop"]]])));
        expect_eq!(start.elapsed().as_secs(), expected);
    }

    // Long polling, with the timeout the client asks for, but no longer than the keep-alive.
    for (params, expected) in [
        ("&CI=1&TO=5000", 5),
        ("&CI=1&TO=99999999", 30),
        ("&CI=1", 30),
    ] {
        let start = tokio::time::Instant::now();
        let mut back_channel = channel.connect(1, params).await;
        expect_eq!(back_channel.next().await, Some(json!([[1, ["noop"]]])));
        expect_eq!(back_channel.next().await, None);
        expect_eq!(start.elapsed().as_secs(), expected);
    }
}

#[gtest]
#[rstest]
#[case::beacon(Method::POST)]
#[case::image(Method::GET)]
#[tokio::test]
async fn terminate_ends_the_session(#[case] method: Method) {
    let db = TestEnv::new().build_db();
    let channel = Channel::open_write(&db).await;
    let mut back_channel = channel.connect(0, "&CI=0").await;
    back_channel.messages().await;
    let url = format!("{}&RID=2&TYPE=terminate", channel.url);
    let (status, _) = db.http_raw_body(method, &url, None, "").await;
    expect_eq!(status, StatusCode::OK);
    expect_eq!(back_channel.next().await, None);
    assert_gone(&channel).await;
}

/// The client looks for `Unknown SID` in a 400, and then opens a new stream.
async fn assert_gone(channel: &Channel) {
    let mut answer = channel.send(1, 0, increment("c/a")).await;
    for _ in 0..50 {
        if answer.0 != StatusCode::OK {
            break;
        }
        tokio::task::yield_now().await;
        answer = channel.send(1, 0, increment("c/a")).await;
    }
    expect_eq!(answer.0, StatusCode::BAD_REQUEST);
    expect_eq!(answer.1["error"]["message"], "Unknown SID");
}

#[gtest]
#[tokio::test(start_paused = true)]
async fn sessions_expire_without_a_back_channel() {
    let db = TestEnv::new().build_db();
    let abandoned = Channel::open_write(&db).await;
    let used = Channel::open_write(&db).await;
    let mut back_channel = used.connect(0, "&CI=0").await;
    back_channel.messages().await;

    tokio::time::sleep(Duration::from_secs(80)).await;
    let (status, _) = abandoned.send(1, 0, increment("c/a")).await;
    expect_eq!(status, StatusCode::OK, "still within the idle timeout");
    tokio::time::sleep(Duration::from_secs(100)).await;
    assert_gone(&abandoned).await;

    // An open back channel keeps the session alive, and so does the time to reconnect it.
    tokio::time::sleep(Duration::from_secs(600)).await;
    drop(back_channel);
    tokio::time::sleep(Duration::from_secs(80)).await;
    let (status, _) = used.send(1, 1, increment("c/b")).await;
    expect_eq!(status, StatusCode::OK);
    tokio::time::sleep(Duration::from_secs(100)).await;
    assert_gone(&used).await;
}

/// A closed browser tab does not end its sessions, and nothing tells it from a lost connection.
#[gtest]
#[tokio::test]
async fn closed_tabs_leave_room_for_others_and_can_reconnect() {
    let mut db = TestEnv::new().build_db();
    db.put("c/a", fields!({ "v": 1i64 })).await.unwrap();
    let mut abandoned = Vec::new();
    for _ in 0..1_000 {
        let channel = Channel::open_listen(&db, "c/a").await;
        channel.connect(0, "&CI=0").await.messages().await;
        abandoned.push(channel);
    }

    for channel in [&abandoned[0], &abandoned[999]] {
        let mut back_channel = channel.connect(0, "&CI=0").await;
        expect_eq!(back_channel.messages().await[0][0], 1);
    }
}

#[gtest]
#[tokio::test(start_paused = true)]
async fn the_number_of_sessions_is_limited() {
    let db = TestEnv::new().build_db();
    let url = format!("{SERVICE}/Write/channel?VER=8&RID=1");
    let body = form(0, &[json!({ "database": DATABASE_ROOT })]);
    for _ in 0..10_000 {
        let (status, _) = post(&db, &url, body.clone()).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, answer) = post(&db, &url, body.clone()).await;
    expect_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    expect_eq!(answer["error"]["status"], "UNAVAILABLE");

    tokio::time::sleep(Duration::from_secs(100)).await;
    let (status, _) = post(&db, &url, body).await;
    expect_eq!(status, StatusCode::OK, "abandoned sessions make room again");
}

#[gtest]
#[tokio::test]
async fn a_client_that_acknowledges_nothing_gets_a_bounded_buffer() {
    let mut db = TestEnv::new().build_db();
    let blob = "x".repeat(700_000);
    for i in 0..12 {
        db.put(&format!("c/{i:02}"), fields!({ "blob": blob.as_str() }))
            .await
            .unwrap();
    }
    let target = json!({ "database": DATABASE_ROOT, "addTarget": {
        "targetId": 2,
        "query": {
            "parent": format!("{DATABASE_ROOT}/documents"),
            "structuredQuery": { "from": [{ "collectionId": "c" }] }
        }
    } });
    let channel = Channel::open(&db, "Listen", target).await;

    // Each back channel ends early, so that the client reconnects and thereby acknowledges.
    let (mut acknowledged, mut documents, mut back_channels) = (0, 0, 0);
    while documents < 12 {
        let mut back_channel = channel.connect(acknowledged, "&CI=0").await;
        back_channels += 1;
        while documents < 12
            && let Some(chunk) = back_channel.next().await
        {
            for message in chunk.as_array().unwrap() {
                acknowledged = message[0].as_u64().unwrap();
                documents += usize::from(message[1][0]["documentChange"].is_object());
            }
            let url = format!("{}&RID=2&AID=0", channel.url);
            let (_, status) = post(&db, &url, form(1, &[])).await;
            expect_le!(status[2].as_u64().unwrap(), MAX_OUTSTANDING_BYTES);
        }
    }
    expect_ge!(back_channels, 4);
}

#[gtest]
#[rstest]
#[case::no_session(Method::GET, "RID=rpc", "")]
#[case::unknown_session(Method::GET, "SID=1", "")]
#[case::unknown_session_terminate(Method::POST, "SID=1&TYPE=terminate", "")]
#[case::bad_number(Method::GET, "SID=1&AID=-1", "")]
#[case::bad_escape(Method::POST, "RID=%zz", "")]
#[case::bad_form(Method::POST, "RID=1", "count=%")]
#[case::bad_offset(Method::POST, "RID=1", "ofs=x")]
#[case::bad_index(Method::POST, "RID=1", "req-1___data__=x")]
#[case::overflow(Method::POST, "RID=1", "ofs=18446744073709551615&req1___data__=x")]
#[case::bad_headers(Method::POST, "RID=1", "headers=a%0Ab")]
#[case::bad_header_value(Method::POST, "RID=1", "headers=a:%00")]
#[tokio::test]
async fn bad_requests_are_refused(#[case] method: Method, #[case] query: &str, #[case] body: &str) {
    let db = TestEnv::new().build_db();
    let url = format!("{SERVICE}/Listen/channel?{query}");
    let (status, _) = db.http_raw_body(method, &url, None, body.to_owned()).await;
    expect_eq!(status, StatusCode::BAD_REQUEST);
}

#[gtest]
#[rstest]
#[case::not_json("{")]
#[case::wrong_type("[]")]
#[case::two_changes(r#"{ "addTarget": {}, "removeTarget": 1 }"#)]
#[case::no_database("{}")]
#[tokio::test]
async fn bad_messages_end_the_stream(#[case] message: &str) {
    let db = TestEnv::new().build_db();
    let url = format!("{SERVICE}/Listen/channel?RID=1");
    let body = format!("req0___data__={}", encode(message));
    let (status, answer) = post(&db, &url, body).await;
    assert_eq!(status, StatusCode::OK);
    let channel = Channel {
        db:  db.clone(),
        url: format!(
            "{SERVICE}/Listen/channel?SID={}",
            answer[0][1][1].as_str().unwrap()
        ),
    };
    let chunk = channel.poll(0).await;
    expect_eq!(chunk[0][1][0]["error"]["status"], "INVALID_ARGUMENT");
}

#[gtest]
#[tokio::test]
async fn browsers_may_connect_from_another_origin() {
    let db = TestEnv::new().build_db();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://localhost:5173"),
    );
    let (status, headers, _) = db
        .http_raw_request(
            Method::POST,
            &format!("{SERVICE}/Write/channel?RID=1"),
            headers,
            Body::empty(),
        )
        .await;
    expect_eq!(status, StatusCode::OK);
    expect_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://localhost:5173"
    );
    expect_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
    expect_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
}
