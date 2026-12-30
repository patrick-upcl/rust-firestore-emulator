use std::{collections::HashMap, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
};
use emulator_rules::Caller;
use serde_json::{Map, Value};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};
use tokio_stream::StreamExt;

use crate::{
    Emulator,
    error::{Error, Result},
    object::MAX_METADATA,
};

/// The largest object that can be uploaded, in bytes.
pub(crate) const MAX_OBJECT: usize = 512 * 1024 * 1024;
/// Limit for the bytes of all unfinished uploads together.
pub(crate) const MAX_PENDING: usize = 2 * MAX_OBJECT;
const MAX_SESSIONS: usize = 1000;
/// How long a resumable upload, or a request body, may be silent.
const SESSION_IDLE: Duration = Duration::from_secs(600);
const BODY_IDLE: Duration = Duration::from_secs(60);

/// What an upload will create, once its bytes have arrived.
#[derive(Debug)]
pub(crate) struct Upload {
    /// Whoever started the upload; later requests only need its URL.
    pub(crate) caller:   Caller,
    pub(crate) bucket:   String,
    pub(crate) name:     String,
    pub(crate) metadata: Map<String, Value>,
}

/// A resumable upload.
#[derive(Debug)]
pub(crate) struct Session {
    /// `None` once the upload is finished.
    pub(crate) upload: Option<Upload>,
    pub(crate) data: Vec<u8>,
    pub(crate) received: usize,
    permit: Option<OwnedSemaphorePermit>,
    last_used: Instant,
}

impl Session {
    pub(crate) fn new(upload: Option<Upload>, received: usize) -> Self {
        Self {
            upload,
            data: Vec::new(),
            received,
            permit: None,
            last_used: Instant::now(),
        }
    }

    pub(crate) fn append(&mut self, chunk: ReceivedBody) {
        self.received += chunk.data.len();
        if self.data.is_empty() {
            self.data = chunk.data;
        } else {
            self.data.extend_from_slice(&chunk.data);
        }
        match &mut self.permit {
            Some(permit) => permit.merge(chunk.permit),
            None => self.permit = Some(chunk.permit),
        }
        self.last_used = Instant::now();
    }
}

#[derive(Debug, Default)]
pub(crate) struct Sessions(HashMap<String, Session>);

impl Sessions {
    pub(crate) fn insert(&mut self, id: String, session: Session) {
        if self.0.len() >= MAX_SESSIONS
            && let Some(oldest) = self.0.iter().min_by_key(|(_, s)| s.last_used)
        {
            let oldest = oldest.0.clone();
            self.0.remove(&oldest);
        }
        self.0.insert(id, session);
    }

    pub(crate) fn get_mut(&mut self, id: &str) -> Result<&mut Session> {
        self.0.get_mut(id).ok_or_else(Error::not_found)
    }

    pub(crate) fn remove(&mut self, id: &str) -> Option<Session> {
        self.0.remove(id)
    }

    pub(crate) fn remove_idle(&mut self) {
        self.0.retain(|_, s| s.last_used.elapsed() < SESSION_IDLE);
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }
}

/// Bytes of a request, counted against [`MAX_PENDING`] until this is dropped.
#[derive(Debug)]
pub(crate) struct ReceivedBody {
    pub(crate) data: Vec<u8>,
    permit: OwnedSemaphorePermit,
}

impl Emulator {
    /// Reads a request body of at most `limit` bytes.
    pub(crate) async fn receive(&self, body: Body, limit: usize) -> Result<ReceivedBody> {
        let reserve = |bytes: usize| {
            u32::try_from(bytes)
                .ok()
                .and_then(|n| self.pending.clone().try_acquire_many_owned(n).ok())
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Too many bytes in unfinished uploads.",
                    )
                })
        };
        let mut received = ReceivedBody {
            data:   Vec::new(),
            permit: reserve(0)?,
        };
        let mut stream = body.into_data_stream();
        loop {
            let chunk = match tokio::time::timeout(BODY_IDLE, stream.next()).await {
                Ok(None) => return Ok(received),
                Ok(Some(Ok(chunk))) => chunk,
                Ok(Some(Err(err))) => return Err(Error::bad_request(err.to_string())),
                Err(_) => {
                    return Err(Error::new(
                        StatusCode::REQUEST_TIMEOUT,
                        "The request body stalled.",
                    ));
                }
            };
            if chunk.len() > limit - received.data.len() {
                return Err(too_large());
            }
            received.permit.merge(reserve(chunk.len())?);
            received.data.extend_from_slice(&chunk);
        }
    }
}

pub(crate) fn too_large() -> Error {
    Error::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("The emulator stores objects of at most {MAX_OBJECT} bytes."),
    )
}

/// Parses the JSON object that describes an upload.
pub(crate) fn parse_metadata(json: &[u8]) -> Result<Map<String, Value>> {
    if json.trim_ascii().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_slice(json)
        .map_err(|err| Error::bad_request(format!("Invalid metadata JSON: {err}")))
}

/// Splits a `multipart/related` body into its metadata and its data.
pub(crate) fn parse_multipart(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<(Map<String, Value>, Bytes)> {
    let invalid = || Error::bad_request("Expected a multipart/related body with two parts.");
    let boundary = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value.split(';').find_map(|param| {
                let (name, value) = param.split_once('=')?;
                let value = value.trim().trim_matches('"');
                (name.trim().eq_ignore_ascii_case("boundary") && !value.is_empty()).then_some(value)
            })
        })
        .ok_or_else(invalid)?;

    let first = format!("--{boundary}\r\n");
    let between = format!("\r\n--{boundary}\r\n");
    let last = format!("\r\n--{boundary}--");

    let rest = body.strip_prefix(first.as_bytes()).ok_or_else(invalid)?;
    // Only the start is searched, so that the size of the data does not matter.
    let head = &rest[..rest.len().min(2 * MAX_METADATA)];
    let (metadata_part, _) = split_once(head, between.as_bytes()).ok_or_else(invalid)?;
    let (_, json) = split_once(metadata_part, b"\r\n\r\n").ok_or_else(invalid)?;

    let data_part = &rest[metadata_part.len() + between.len()..];
    let head = &data_part[..data_part.len().min(MAX_METADATA)];
    let (data_headers, _) = split_once(head, b"\r\n\r\n").ok_or_else(invalid)?;
    let data = &data_part[data_headers.len() + 4..];
    let data = data
        .strip_suffix(b"\r\n")
        .unwrap_or(data)
        .strip_suffix(last.as_bytes())
        .ok_or_else(invalid)?;

    let mut metadata = parse_metadata(json)?;
    let data_type = data_headers.split(|&b| b == b'\n').find_map(|line| {
        let (name, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
        name.eq_ignore_ascii_case("content-type")
            .then(|| value.trim())
    });
    default_content_type(&mut metadata, data_type);
    Ok((metadata, body.slice_ref(data)))
}

fn split_once<'a>(bytes: &'a [u8], separator: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = bytes
        .windows(separator.len())
        .position(|w| w == separator)?;
    Some((&bytes[..at], &bytes[at + separator.len()..]))
}

/// The type in the metadata wins over the one in the headers.
pub(crate) fn default_content_type(metadata: &mut Map<String, Value>, header: Option<&str>) {
    if metadata.get("contentType").is_none_or(Value::is_null) {
        let content_type = header.unwrap_or("application/octet-stream");
        metadata.insert("contentType".to_owned(), content_type.into());
    }
}
