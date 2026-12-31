//! Helpers for the tests of this crate.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode},
};
use emulator_rules::Value as RulesValue;
use emulator_storage::{Firestore, FirestoreResult, Objects};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Documents by project and path; the project `broken` cannot be read.
#[derive(Default)]
pub(crate) struct Documents(pub(crate) BTreeMap<String, RulesValue>);

impl Firestore for Documents {
    fn get<'a>(
        &'a self,
        project: Option<&'a str>,
        path: &'a [Arc<str>],
    ) -> std::pin::Pin<Box<dyn Future<Output = FirestoreResult> + Send + 'a>> {
        Box::pin(async move {
            match project {
                Some("broken") => Err("Firestore is broken".to_owned()),
                project => {
                    let key = format!("{}/{}", project.unwrap_or("-"), path.join("/"));
                    Ok(self.0.get(&key).cloned())
                }
            }
        })
    }
}

/// An emulator without rules and without documents.
pub(crate) fn router() -> Router {
    emulator_storage::router(Documents::default(), Objects::default())
}

pub(crate) struct Reply {
    pub(crate) status:  StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body:    Bytes,
}

impl Reply {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("a JSON body")
    }

    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
}

/// Sends a request with full access.
pub(crate) async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> Reply {
    send_with_auth(router, Some("Firebase owner"), method, uri, headers, body).await
}

/// Sends a request, signed out when there is no `auth`.
pub(crate) async fn send_with_auth(
    router: &Router,
    auth: Option<&str>,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "storage.test:9199");
    let auth = auth.map(|auth| ("authorization", auth));
    for (name, value) in headers.iter().copied().chain(auth) {
        request = request.header(name, value);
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

pub(crate) async fn get(router: &Router, uri: &str) -> Reply {
    send(router, Method::GET, uri, &[], Body::empty()).await
}

pub(crate) const MULTIPART: [(&str, &str); 2] = [
    ("x-goog-upload-protocol", "multipart"),
    ("content-type", "multipart/related; boundary=b42"),
];

pub(crate) fn multipart(metadata: &Value, data: &str) -> String {
    format!(
        "--b42\r\nContent-Type: application/json; \
         charset=utf-8\r\n\r\n{metadata}\r\n--b42\r\nContent-Type: \
         text/plain\r\n\r\n{data}\r\n--b42--"
    )
}

pub(crate) async fn put(router: &Router, name: &str, data: &str) -> Reply {
    let uri = format!("/v0/b/bucket/o?name={name}");
    let body = multipart(&json!({}), data);
    send(router, Method::POST, &uri, &MULTIPART, body).await
}
