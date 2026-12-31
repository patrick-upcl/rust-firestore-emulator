#![doc = include_str!("../README.md")]
#![cfg_attr(test, allow(unused_crate_dependencies))]

use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use emulator_rules::{Caller, Method};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use tower_http::{
    cors::{AllowHeaders, Any, CorsLayer},
    trace::TraceLayer,
};

use crate::{
    error::{Error, Result},
    object::{Object, UserMetadata, checksums},
    rules::{Operation, Rules, caller},
    store::Store,
    upload::{
        MAX_OBJECT, MAX_PENDING, Session, Sessions, Upload, default_content_type, parse_metadata,
        parse_multipart, too_large,
    },
};

mod error;
mod import;
mod json_api;
mod object;
mod rules;
mod store;
mod upload;

pub use import::{Objects, import};
pub use rules::{Firestore, FirestoreResult};

const UPLOAD_COMMAND: HeaderName = HeaderName::from_static("x-goog-upload-command");
const UPLOAD_OFFSET: HeaderName = HeaderName::from_static("x-goog-upload-offset");
const UPLOAD_PROTOCOL: HeaderName = HeaderName::from_static("x-goog-upload-protocol");
const UPLOAD_SIZE_RECEIVED: HeaderName = HeaderName::from_static("x-goog-upload-size-received");
const UPLOAD_STATUS: HeaderName = HeaderName::from_static("x-goog-upload-status");
const UPLOAD_URL: HeaderName = HeaderName::from_static("x-goog-upload-url");
const UPLOAD_CONTENT_LENGTH: HeaderName =
    HeaderName::from_static("x-goog-upload-header-content-length");
const UPLOAD_CONTENT_TYPE: HeaderName =
    HeaderName::from_static("x-goog-upload-header-content-type");

/// The page size of Cloud Storage for Firebase, and the most a client can ask for.
const MAX_RESULTS: usize = 1000;

struct Emulator {
    firestore: Box<dyn Firestore>,
    rules:     Mutex<Rules>,
    store:     Mutex<Store>,
    sessions:  Mutex<Sessions>,
    /// One permit for every byte that unfinished uploads may still hold.
    pending:   Arc<Semaphore>,
}

type Shared = State<Arc<Emulator>>;

/// Builds the HTTP service, with its own set of buckets that holds `objects`, and without rules.
/// Rules read other documents from `firestore`.
pub fn router(firestore: impl Firestore, objects: Objects) -> Router {
    let emulator = Arc::new(Emulator {
        firestore: Box::new(firestore),
        rules:     Mutex::default(),
        store:     Mutex::new(objects.store),
        sessions:  Mutex::default(),
        pending:   Arc::new(Semaphore::new(MAX_PENDING)),
    });
    Router::new()
        .route("/v0/b/{bucket}/o", get(list_objects).post(upload_object))
        .route(
            "/v0/b/{bucket}/o/{name}",
            get(get_object).patch(update_object).delete(delete_object),
        )
        .route("/internal/reset", post(reset))
        .route("/internal/setRules", put(set_rules))
        .merge(json_api::router(&emulator))
        .fallback(json_api::not_implemented)
        .with_state(emulator)
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                // `*` would not cover `Authorization`.
                .allow_headers(AllowHeaders::mirror_request())
                .expose_headers([
                    header::CONTENT_LENGTH,
                    header::CONTENT_RANGE,
                    header::CONTENT_TYPE,
                    header::ETAG,
                    UPLOAD_SIZE_RECEIVED,
                    UPLOAD_STATUS,
                    UPLOAD_URL,
                ]),
        )
        .layer(TraceLayer::new_for_http())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListParams {
    #[serde(default)]
    prefix:      String,
    delimiter:   Option<String>,
    page_token:  Option<String>,
    max_results: Option<usize>,
}

async fn list_objects(
    State(emulator): Shared,
    Path(bucket): Path<String>,
    Query(params): Query<ListParams>,
    Query(all_params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    let caller = caller(&headers)?;
    let start = match params.page_token.as_deref() {
        None | Some("") => String::new(),
        Some(token) => BASE64_URL_SAFE_NO_PAD
            .decode(token)
            .ok()
            .and_then(|name| String::from_utf8(name).ok())
            .ok_or_else(|| Error::bad_request("Invalid pageToken."))?,
    };
    if !matches!(caller, Caller::Owner) && params.delimiter.as_deref() != Some("/") {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "Permission denied: rules decide about one folder, so a listing needs 'delimiter=/'.",
        ));
    }
    // A prefix that ends inside a name can also match its neighbours, so all of the folder counts.
    let folder = params.prefix.rsplit_once('/').map_or("", |(path, _)| path);
    let operation = Operation {
        method: Method::List,
        bucket: &bucket,
        path: folder,
        resource: None,
        new_resource: None,
        params: &all_params,
    };
    emulator.authorize(&caller, operation).await?;
    let page = emulator.store().list(
        &bucket,
        &params.prefix,
        params.delimiter.as_deref().filter(|d| !d.is_empty()),
        &start,
        params
            .max_results
            .filter(|&max| max > 0)
            .map_or(MAX_RESULTS, |max| max.min(MAX_RESULTS)),
    );
    let items: Vec<_> = page
        .items
        .iter()
        .map(|name| json!({ "name": name, "bucket": bucket }))
        .collect();
    let mut body = json!({ "prefixes": page.prefixes, "items": items });
    if let Some(next) = page.next {
        body["nextPageToken"] = BASE64_URL_SAFE_NO_PAD.encode(next).into();
    }
    Ok(Json(body))
}

async fn get_object(
    State(emulator): Shared,
    Path((bucket, name)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response> {
    let caller = caller(&headers)?;
    let object = emulator.store().get(&bucket, &name).cloned();
    let media = params.get("alt").is_some_and(|alt| alt == "media");
    let has_token = media
        && object
            .as_ref()
            .zip(params.get("token"))
            .is_some_and(|(object, token)| object.download_tokens.split(',').any(|t| t == token));
    if !has_token {
        let operation = Operation {
            method: Method::Get,
            bucket: &bucket,
            path: &name,
            resource: object.as_ref(),
            new_resource: None,
            params: &params,
        };
        emulator.authorize(&caller, operation).await?;
    }
    let object = object.ok_or_else(Error::not_found)?;
    if media {
        Ok(download(&object, headers.get(header::RANGE)))
    } else {
        Ok(Json(object.to_json()).into_response())
    }
}

fn download(object: &Object, range: Option<&HeaderValue>) -> Response {
    let size = object.data.len();
    let range = range
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_range(value, size));
    let mut response = match range {
        None => object.data.clone().into_response(),
        Some(ref range) if range.is_empty() => StatusCode::RANGE_NOT_SATISFIABLE.into_response(),
        Some(ref range) => (
            StatusCode::PARTIAL_CONTENT,
            object.data.slice(range.clone()),
        )
            .into_response(),
    };

    let content = |field| object.user.content.get(field).cloned();
    let content_range = range.map(|range| match range.is_empty() {
        true => format!("bytes */{size}"),
        false => format!("bytes {}-{}/{size}", range.start, range.end - 1),
    });
    let cache_control = content("cacheControl").unwrap_or_else(|| "private, max-age=0".to_owned());
    let content_type =
        content("contentType").unwrap_or_else(|| "application/octet-stream".to_owned());
    for (name, value) in [
        (header::ACCEPT_RANGES, Some("bytes".to_owned())),
        (header::CACHE_CONTROL, Some(cache_control)),
        (header::CONTENT_DISPOSITION, content("contentDisposition")),
        (header::CONTENT_ENCODING, content("contentEncoding")),
        (header::CONTENT_LANGUAGE, content("contentLanguage")),
        (header::CONTENT_RANGE, content_range),
        (header::CONTENT_TYPE, Some(content_type)),
        (header::ETAG, Some(format!("\"{}\"", object.etag()))),
    ] {
        // Clients choose these values, so they need not be valid in a header.
        if let Some(value) = value.and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok()) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

/// The bytes a `Range` header selects: empty when it selects nothing, `None` when it must be
/// ignored.
fn parse_range(value: &str, size: usize) -> Option<Range<usize>> {
    let (first, last) = value.strip_prefix("bytes=")?.trim().split_once('-')?;
    if size == 0 {
        return None;
    }
    if first.is_empty() {
        let suffix: usize = last.parse().ok()?;
        return Some(size.saturating_sub(suffix)..size);
    }
    let first: usize = first.parse().ok()?;
    let last = match last {
        "" => size - 1,
        last => last.parse::<usize>().ok()?.min(size - 1),
    };
    if first >= size {
        return Some(0..0);
    }
    (first <= last).then_some(first..last + 1)
}

async fn update_object(
    State(emulator): Shared,
    Path((bucket, name)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>> {
    let caller = caller(&headers)?;
    let patch = parse_metadata(&body)?;
    // The same answer whether or not the object exists.
    UserMetadata::default().patch(&patch)?;
    let updated = emulator
        .change(&caller, &bucket, &name, &params, |current| {
            let Some(current) = current else {
                return Ok((&[Method::Update], None));
            };
            let mut object = current.clone();
            object.user.patch(&patch)?;
            object.metageneration += 1;
            object.updated = OffsetDateTime::now_utc();
            Ok((&[Method::Update], Some(object)))
        })
        .await?;
    updated
        .map(|object| Json(object.to_json()))
        .ok_or_else(Error::not_found)
}

async fn delete_object(
    State(emulator): Shared,
    Path((bucket, name)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    let caller = caller(&headers)?;
    let mut existed = false;
    emulator
        .change(&caller, &bucket, &name, &params, |current| {
            existed = current.is_some();
            Ok((&[Method::Delete], None))
        })
        .await?;
    if existed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::not_found())
    }
}

/// Replaces all loaded rules.
async fn set_rules(State(emulator): Shared, body: Bytes) -> Response {
    let (status, message) = match Rules::load(&body) {
        Ok(rules) => {
            *emulator.rules() = rules;
            (StatusCode::OK, "Rules updated successfully".to_owned())
        }
        Err(message) => (StatusCode::BAD_REQUEST, message),
    };
    (status, Json(json!({ "message": message }))).into_response()
}

/// Empties every bucket and keeps the rules.
async fn reset(State(emulator): Shared) -> Json<Value> {
    emulator.sessions().clear();
    emulator.store().clear();
    Json(json!({}))
}

#[derive(Debug, Deserialize)]
struct UploadParams {
    name:      Option<String>,
    upload_id: Option<String>,
}

async fn upload_object(
    State(emulator): Shared,
    Path(bucket): Path<String>,
    Query(params): Query<UploadParams>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let header = |name: &HeaderName| headers.get(name).and_then(|value| value.to_str().ok());

    emulator.sessions().remove_idle();
    if let Some(id) = params.upload_id {
        return emulator.continue_upload(&id, &headers, body).await;
    }

    let caller = caller(&headers)?;
    check_bucket(&bucket)?;
    let upload = |metadata| {
        let name = match (params.name, &metadata) {
            (Some(name), _) => name,
            (None, metadata) => serde_json::Map::get(metadata, "name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        };
        check_name(&name)?;
        Ok(Upload {
            caller,
            bucket: bucket.clone(),
            name,
            metadata,
        })
    };

    match header(&UPLOAD_PROTOCOL) {
        Some("multipart") => {
            let mut received = emulator.receive(body, MAX_OBJECT).await?;
            let bytes = Bytes::from(std::mem::take(&mut received.data));
            let (metadata, data) = parse_multipart(&headers, &bytes)?;
            let object = emulator.finish_upload(upload(metadata)?, data).await?;
            Ok(Json(object.to_json()).into_response())
        }
        Some("resumable") if header(&UPLOAD_COMMAND) == Some("start") => {
            let declared = header(&UPLOAD_CONTENT_LENGTH).and_then(|v| v.parse::<usize>().ok());
            if declared.is_some_and(|size| size > MAX_OBJECT) {
                return Err(too_large());
            }
            let received = emulator.receive(body, object::MAX_METADATA).await?;
            let mut metadata = parse_metadata(&received.data)?;
            default_content_type(&mut metadata, header(&UPLOAD_CONTENT_TYPE));
            let upload = upload(metadata)?;

            let host = uri
                .authority()
                .map(|authority| authority.as_str())
                .or_else(|| header(&header::HOST))
                .ok_or_else(|| Error::bad_request("The Host header is missing."))?;
            let id = random_token()?;
            let url = format!("http://{host}/v0/b/{bucket}/o?upload_id={id}");
            emulator
                .sessions()
                .insert(id, Session::new(Some(upload), 0));
            Ok(([(UPLOAD_URL, url)], [(UPLOAD_STATUS, "active")]).into_response())
        }
        _ => Err(Error::bad_request(
            "Expected 'X-Goog-Upload-Protocol: multipart', or 'resumable' with \
             'X-Goog-Upload-Command: start'.",
        )),
    }
}

impl Emulator {
    fn rules(&self) -> MutexGuard<'_, Rules> {
        self.rules.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn continue_upload(&self, id: &str, headers: &HeaderMap, body: Body) -> Result<Response> {
        let header = |name: &HeaderName| headers.get(name).and_then(|value| value.to_str().ok());
        let commands = header(&UPLOAD_COMMAND).unwrap_or_default();
        let has = |command| {
            commands
                .split(',')
                .any(|c| c.trim().eq_ignore_ascii_case(command))
        };
        let status = |status: &'static str, received: usize| {
            [
                (UPLOAD_STATUS, HeaderValue::from_static(status)),
                (UPLOAD_SIZE_RECEIVED, HeaderValue::from(received)),
            ]
        };

        if has("cancel") {
            self.sessions().remove(id).ok_or_else(Error::not_found)?;
            return Ok(status("cancelled", 0).into_response());
        }
        if has("query") {
            let mut sessions = self.sessions();
            let session = sessions.get_mut(id)?;
            let name = if session.upload.is_some() {
                "active"
            } else {
                "final"
            };
            return Ok(status(name, session.received).into_response());
        }
        if !has("upload") && !has("finalize") {
            return Err(Error::bad_request("Unknown X-Goog-Upload-Command."));
        }

        // A chunk counts only when all of it has arrived, so that an offset is never ambiguous.
        let received = self.sessions().get_mut(id)?.received;
        let body = if has("upload") { body } else { Body::empty() };
        let limit = MAX_OBJECT.saturating_sub(received);
        let chunk = self.receive(body, limit).await?;

        let mut session = {
            let mut sessions = self.sessions();
            let session = sessions.get_mut(id)?;
            if session.upload.is_none() {
                return Err(Error::bad_request("The upload is already finished."));
            }
            let offset = header(&UPLOAD_OFFSET).and_then(|v| v.parse().ok());
            if offset != Some(session.received) || session.received != received {
                return Err(Error::bad_request(format!(
                    "Expected X-Goog-Upload-Offset: {}.",
                    session.received
                )));
            }
            session.append(chunk);
            if !has("finalize") {
                return Ok(status("active", session.received).into_response());
            }
            sessions.remove(id).ok_or_else(Error::not_found)?
        };

        let upload = session.upload.take().ok_or_else(Error::not_found)?;
        let data = Bytes::from(std::mem::take(&mut session.data));
        let object = self.finish_upload(upload, data).await?;
        // Remembered for a client that missed this response and asks for the status.
        let finished = Session::new(None, session.received);
        self.sessions().insert(id.to_owned(), finished);
        Ok((status("final", session.received), Json(object.to_json())).into_response())
    }

    async fn finish_upload(&self, upload: Upload, data: Bytes) -> Result<Object> {
        let hashed = data.clone();
        let (md5_hash, crc32c) = tokio::task::spawn_blocking(move || checksums(&hashed))
            .await
            .map_err(Error::internal)?;
        for (field, actual) in [("md5Hash", &md5_hash), ("crc32c", &crc32c)] {
            match upload.metadata.get(field).and_then(Value::as_str) {
                Some(expected) if expected != actual => {
                    return Err(Error::bad_request(format!(
                        "The {field} of the data is {actual}, not {expected}."
                    )));
                }
                _ => {}
            }
        }
        let mut user = UserMetadata::default();
        user.patch(&upload.metadata)?;
        let now = OffsetDateTime::now_utc();
        let generation = self.store().next_generation(now);
        let object = Object {
            bucket: upload.bucket,
            name: upload.name,
            data,
            user,
            md5_hash,
            crc32c,
            generation,
            metageneration: 1,
            time_created: now,
            updated: now,
            download_tokens: random_token()?,
        };
        let params = HashMap::from([("name".to_owned(), object.name.clone())]);
        self.change(
            &upload.caller,
            &object.bucket,
            &object.name,
            &params,
            |current| {
                // The documentation calls every upload a `create`, while production is reported to
                // check an overwrite as `update`: <https://firebase.google.com/docs/storage/security/core-syntax#granular_operations>.
                let methods: &[Method] = match current {
                    None => &[Method::Create],
                    Some(_) => &[Method::Create, Method::Update],
                };
                Ok((methods, Some(object.clone())))
            },
        )
        .await?;
        Ok(object)
    }

    /// Replaces an object with what `decide` returns for the current one, or removes it. The rules
    /// must allow each of the returned methods.
    async fn change<'m>(
        &self,
        caller: &Caller,
        bucket: &str,
        name: &str,
        params: &HashMap<String, String>,
        mut decide: impl FnMut(Option<&Object>) -> Result<(&'m [Method], Option<Object>)>,
    ) -> Result<Option<Object>> {
        let version = |object: Option<&Object>| object.map(|o| (o.generation, o.metageneration));
        loop {
            let current = self.store().get(bucket, name).cloned();
            let (methods, new) = decide(current.as_ref())?;
            for &method in methods {
                let operation = Operation {
                    method,
                    bucket,
                    path: name,
                    resource: current.as_ref(),
                    new_resource: new.as_ref(),
                    params,
                };
                self.authorize(caller, operation).await?;
            }
            let mut store = self.store();
            // The rules saw `current`, so decide again when it is no longer what is stored.
            if version(store.get(bucket, name)) != version(current.as_ref()) {
                continue;
            }
            match &new {
                Some(object) => store.insert(object.clone()),
                None => store.remove(bucket, name),
            }
            return Ok(new);
        }
    }
}

fn check_bucket(bucket: &str) -> Result<()> {
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if bucket.len() <= 222 && bucket.chars().all(valid) {
        Ok(())
    } else {
        Err(Error::bad_request("Invalid bucket name."))
    }
}

/// Cloud Storage for Firebase does not support empty path segments, because rules could not
/// match them: <https://firebase.google.com/docs/reference/js/storage#listall_5672645>.
fn check_name(name: &str) -> Result<()> {
    if name.len() <= 1024
        && !name.contains(['\r', '\n'])
        && !matches!(name, "." | "..")
        && name.split('/').all(|segment| !segment.is_empty())
    {
        Ok(())
    } else {
        Err(Error::bad_request(format!("Invalid object name '{name}'.")))
    }
}

/// 128 random bits, formatted as a UUID (version 4).
fn random_token() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    let bits = u128::from_be_bytes(bytes) & !(0xf << 76) & !(0x3 << 62) | (0x4 << 76) | (0x2 << 62);
    let hex = format!("{bits:032x}");
    let parts = [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ];
    Ok(parts.join("-"))
}
