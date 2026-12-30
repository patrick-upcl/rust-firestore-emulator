//! The part of the Cloud Storage JSON API that server SDKs need for objects. Most requests only
//! differ from `/v0` in their URL, so they go to the same handlers.

use std::collections::HashMap;

use axum::{
    extract::Request,
    middleware::{Next, from_fn_with_state},
    routing::put,
};

use super::*;

/// Where the Node.js and the other SDKs look for objects.
const OBJECTS: [&str; 3] = ["/b", "/storage/v1/b", "/download/storage/v1/b"];

/// Every other parameter would change what a request means.
const PARAMS: [&str; 13] = [
    "alt",
    "delimiter",
    "fields",
    "generation",
    "maxResults",
    "name",
    "pageToken",
    "prefix",
    "prettyPrint",
    "projection",
    "quotaUser",
    "uploadType",
    "upload_id",
];

pub(super) fn router(emulator: &Arc<Emulator>) -> Router<Arc<Emulator>> {
    let mut router = Router::new().route(
        "/upload/storage/v1/b/{bucket}/o",
        put(continue_upload).post(start_upload),
    );
    for objects in OBJECTS {
        router = router
            .route(&format!("{objects}/{{bucket}}/o"), get(list))
            .route(
                &format!("{objects}/{{bucket}}/o/{{name}}"),
                get(get_object).patch(update_object).delete(delete_object),
            );
    }
    router
        .method_not_allowed_fallback(not_implemented)
        .route_layer(from_fn_with_state(Arc::clone(emulator), check))
}

pub(super) async fn not_implemented(method: axum::http::Method, uri: Uri) -> Error {
    Error::not_implemented(format!("{method} {}", uri.path()))
}

/// Refuses what the handlers would ignore.
async fn check(
    State(emulator): Shared,
    Path(path): Path<HashMap<String, String>>,
    Query(params): Query<HashMap<String, String>>,
    request: Request,
    next: Next,
) -> Result<Response> {
    if let Some(param) = params.keys().find(|p| !PARAMS.contains(&p.as_str())) {
        return Err(Error::not_implemented(format!("the parameter '{param}'")));
    }
    // Only the latest generation is kept.
    if let (Some(generation), Some(name)) = (params.get("generation"), path.get("name")) {
        let store = emulator.store();
        let current = store.get(&path["bucket"], name).map(|o| o.generation);
        if current.map(|current| current.to_string()).as_ref() != Some(generation) {
            return Err(Error::not_found());
        }
    }
    Ok(next.run(request).await)
}

/// Unlike `/v0`, lists the objects with their metadata.
async fn list(
    state: Shared,
    Path(bucket): Path<String>,
    params: Query<ListParams>,
) -> Result<Json<Value>> {
    let emulator = Arc::clone(&state);
    let Json(mut page) = list_objects(state, Path(bucket.clone()), params).await?;
    let store = emulator.store();
    if let Some(items) = page["items"].as_array_mut() {
        *items = items
            .iter()
            .filter_map(|item| store.get(&bucket, item["name"].as_str()?))
            .map(Object::to_json)
            .collect();
    }
    Ok(Json(page))
}

async fn start_upload(
    state: Shared,
    path: Path<String>,
    Query(params): Query<HashMap<String, String>>,
    uri: Uri,
    mut headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let protocol = match params.get("uploadType").map(String::as_str) {
        Some("multipart") => "multipart",
        Some("resumable") => "resumable",
        other => {
            let other = other.unwrap_or_default();
            return Err(Error::not_implemented(format!("uploadType '{other}'")));
        }
    };
    headers.insert(UPLOAD_PROTOCOL, HeaderValue::from_static(protocol));
    headers.insert(UPLOAD_COMMAND, HeaderValue::from_static("start"));
    for (from, to) in [
        ("x-upload-content-length", UPLOAD_CONTENT_LENGTH),
        ("x-upload-content-type", UPLOAD_CONTENT_TYPE),
    ] {
        if let Some(value) = headers.get(from).cloned() {
            headers.insert(to, value);
        }
    }
    let params = UploadParams {
        name:      params.get("name").cloned(),
        upload_id: None,
    };
    let mut response = upload_object(state, path, Query(params), uri, headers, body).await?;
    if let Some(url) = response.headers_mut().remove(UPLOAD_URL) {
        let url = url.to_str().map_err(Error::internal)?;
        let url = url.replacen("/v0/", "/upload/storage/v1/", 1);
        let url = HeaderValue::try_from(url).map_err(Error::internal)?;
        response.headers_mut().insert(header::LOCATION, url);
    }
    Ok(response)
}

async fn continue_upload(
    State(emulator): Shared,
    Query(params): Query<HashMap<String, String>>,
    mut headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let range = match headers.get(header::CONTENT_RANGE) {
        None => "bytes 0-*/*",
        Some(range) => range.to_str().unwrap_or_default(),
    };
    let id = params.get("upload_id").map_or("", String::as_str);
    let received = match emulator.sessions().get_mut(id)? {
        Session {
            upload: Some(_),
            received,
            ..
        } => *received,
        // The object is no longer known here. On this status, clients start over.
        _ => {
            return Err(Error::new(
                StatusCode::GONE,
                "The upload is already finished.",
            ));
        }
    };
    let (command, offset) = upload_command(range, received).ok_or_else(|| {
        Error::bad_request("Expected a Content-Range like 'bytes 0-9/10' or 'bytes */10'.")
    })?;
    headers.insert(UPLOAD_COMMAND, HeaderValue::from_static(command));
    headers.insert(UPLOAD_OFFSET, HeaderValue::from(offset));

    let mut response = emulator.continue_upload(id, &headers, body).await?;
    if response.headers()[UPLOAD_STATUS] == "active" {
        *response.status_mut() = StatusCode::PERMANENT_REDIRECT;
        let received = response.headers()[UPLOAD_SIZE_RECEIVED].to_str();
        let received: usize = received.unwrap_or_default().parse().unwrap_or(0);
        if let Some(last) = received.checked_sub(1) {
            let range = HeaderValue::try_from(format!("bytes=0-{last}"));
            let range = range.map_err(Error::internal)?;
            response.headers_mut().insert(header::RANGE, range);
        }
    }
    Ok(response)
}

/// Translates a `Content-Range` to a command of `/v0` and the offset of the body, for an upload of
/// which `received` bytes have arrived.
fn upload_command(range: &str, received: usize) -> Option<(&'static str, usize)> {
    let (range, total) = range.strip_prefix("bytes ")?.split_once('/')?;
    let total = total.parse().ok();
    if range == "*" {
        // Without data, this finishes a complete upload, and asks for the status of any other.
        let command = if total == Some(received) {
            "finalize"
        } else {
            "query"
        };
        return Some((command, received));
    }
    let (first, last) = range.split_once('-')?;
    // Without the last byte, the body has all the rest.
    let finished = last == "*" || Some(last.parse::<usize>().ok()?.checked_add(1)?) == total;
    let command = if finished {
        "upload, finalize"
    } else {
        "upload"
    };
    Some((command, first.parse().ok()?))
}
