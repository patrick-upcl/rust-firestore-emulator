//! WebChannel (version 8), the transport on which the Firebase client SDK runs its `Listen` and
//! `Write` streams in browsers.
//!
//! It only moves messages between HTTP requests and the stream handlers of `emulator-grpc`:
//!
//! - A `POST` without `SID` opens a session, every later `POST` brings more messages.
//! - A `GET`, the back channel, streams the messages to the client. The client reconnects it at
//!   will and tells the id of the last message it has seen (`AID`), all later ones are sent again.

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderName, HeaderValue, Uri, header},
    response::{IntoResponse, Response},
    routing::{MethodRouter, get},
};
use emulator_database::FirestoreProject;
use emulator_grpc::{listen_stream, write_stream};
use futures_util::stream::{BoxStream, Stream, StreamExt};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use session::{KEEP_ALIVE, Session, Sessions};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Status};

use super::projects::{cors, parse_query_pairs};
use crate::error::{RestBytes, RestError, Result, method_not_allowed_fallback};

mod session;

pub(crate) const PREFIX: &str = "/google.firestore.v1.Firestore";

pub(crate) fn router() -> Router<&'static FirestoreProject> {
    Router::new()
        .route("/Listen/channel", channel(Rpc::Listen))
        .route("/Write/channel", channel(Rpc::Write))
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024))
        .layer(Extension(Arc::new(Sessions::default())))
        // Never sent, but browsers log an error for each one the client looks for in vain.
        .layer(cors().expose_headers([
            HeaderName::from_static("x-client-wire-protocol"),
            HeaderName::from_static("x-http-session-id"),
        ]))
}

fn channel(rpc: Rpc) -> MethodRouter<&'static FirestoreProject> {
    get(connect_back_channel)
        .post(
            move |State(project): State<&'static FirestoreProject>,
                  Extension(sessions): Extension<Arc<Sessions>>,
                  uri: Uri,
                  headers: HeaderMap,
                  RestBytes(body): RestBytes| async move {
                receive_messages(project, &sessions, rpc, &uri, headers, &body).await
            },
        )
        .fallback(method_not_allowed_fallback(PREFIX, "GET, POST"))
}

#[derive(Clone, Copy, Debug)]
enum Rpc {
    Listen,
    Write,
}

impl Rpc {
    /// Runs the stream handler that also serves gRPC, on messages in ProtoJSON.
    fn start(
        self,
        project: &'static FirestoreProject,
        request: Request<ReceiverStream<String>>,
    ) -> BoxStream<'static, Result<String, Status>> {
        match self {
            Self::Listen => encode(listen_stream(project, request.map(decode))),
            Self::Write => encode(write_stream(project, request.map(decode))),
        }
    }
}

fn decode<T: DeserializeOwned>(
    messages: ReceiverStream<String>,
) -> impl Stream<Item = Result<T, Status>> + Send + Unpin + 'static {
    messages.map(|message| {
        serde_json::from_str(&message)
            .map_err(|err| Status::invalid_argument(format!("Invalid JSON payload: {err}")))
    })
}

fn encode<T: Serialize>(
    responses: impl Stream<Item = Result<T, Status>> + Send + 'static,
) -> BoxStream<'static, Result<String, Status>> {
    responses
        .map(|response| {
            serde_json::to_string(&[response?]).map_err(|err| Status::internal(err.to_string()))
        })
        .boxed()
}

async fn receive_messages(
    project: &'static FirestoreProject,
    sessions: &Arc<Sessions>,
    rpc: Rpc,
    uri: &Uri,
    mut headers: HeaderMap,
    body: &[u8],
) -> Result<Response> {
    let params = Params::parse(uri)?;
    if params.terminate {
        return terminate(sessions, &params);
    }
    let form = Form::parse(body)?;
    let Some(sid) = params.sid else {
        headers.extend(form.headers);
        let session = sessions.open(project, rpc, headers)?;
        session.receive(form.messages).await?;
        return Ok(respond(chunk(&handshake(&session))));
    };
    let session = sessions.get(&sid)?;
    session.acknowledge(params.acknowledged);
    session.receive(form.messages).await?;
    Ok(respond(chunk(&session.status())))
}

async fn connect_back_channel(
    Extension(sessions): Extension<Arc<Sessions>>,
    uri: Uri,
) -> Result<Response> {
    let params = Params::parse(&uri)?;
    if params.terminate {
        return terminate(&sessions, &params);
    }
    let session = sessions.get(params.sid.as_deref().unwrap_or_default())?;
    Ok(respond(Body::from_stream(
        session.back_channel(params.acknowledged, params.poll_timeout),
    )))
}

fn terminate(sessions: &Sessions, params: &Params) -> Result<Response> {
    sessions
        .get(params.sid.as_deref().unwrap_or_default())?
        .close();
    Ok(respond(Body::empty()))
}

/// Message 0: the session id, no host prefix, versions of the protocol and of the server, and the
/// interval of the keep-alives.
fn handshake(session: &Session) -> String {
    json!([[
        0,
        ["c", session.id, "", 8, 12, KEEP_ALIVE.as_millis() as u64]
    ]])
    .to_string()
}

/// Frames `json` with its length, which JavaScript counts in UTF-16 code units.
fn chunk(json: &str) -> String {
    format!("{}\n{json}", json.encode_utf16().count())
}

fn respond(body: impl Into<Body>) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        // Browsers would hold back the first messages to guess the type of the content.
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (headers, body.into()).into_response()
}

#[derive(Debug, Default)]
struct Params {
    sid: Option<String>,
    /// Id of the last message that the client has seen.
    acknowledged: u64,
    /// How long the client wants to wait for messages, if it cannot stream.
    poll_timeout: Option<Duration>,
    terminate: bool,
}

impl Params {
    fn parse(uri: &Uri) -> Result<Self> {
        let mut params = Self::default();
        let mut long_polling = false;
        let mut timeout = KEEP_ALIVE;
        for (key, value) in parse_query_pairs(uri.query().unwrap_or_default())? {
            match key.as_str() {
                "SID" => params.sid = Some(value),
                "AID" => params.acknowledged = parse_number(&key, &value)?,
                "CI" => long_polling = value == "1",
                "TO" => timeout = Duration::from_millis(parse_number(&key, &value)?),
                "TYPE" => params.terminate = value == "terminate",
                _ => {}
            }
        }
        params.poll_timeout = long_polling.then_some(timeout);
        Ok(params)
    }
}

/// The body of a `POST`: `headers=…&count=1&ofs=0&req0___data__=…`.
#[derive(Debug, Default)]
struct Form {
    /// Headers that the client puts in the body to avoid a CORS preflight, such as
    /// `Authorization`.
    headers:  HeaderMap,
    messages: Vec<(u64, String)>,
}

impl Form {
    fn parse(body: &[u8]) -> Result<Self> {
        let body = str::from_utf8(body)
            .map_err(|_| RestError::bad_request("Request body is not valid UTF-8"))?;
        let mut form = Self::default();
        let mut offset = 0;
        for (key, value) in parse_query_pairs(body)? {
            if key == "headers" {
                form.headers = parse_headers(&value)?;
            } else if key == "ofs" {
                offset = parse_number(&key, &value)?;
            } else if let Some(index) = key
                .strip_prefix("req")
                .and_then(|key| key.strip_suffix("___data__"))
            {
                form.messages.push((parse_number(&key, index)?, value));
            }
        }
        for (id, _) in &mut form.messages {
            *id = id
                .checked_add(offset)
                .ok_or_else(|| RestError::bad_request("Invalid ofs"))?;
        }
        form.messages.sort_by_key(|(id, _)| *id);
        Ok(form)
    }
}

fn parse_headers(lines: &str) -> Result<HeaderMap> {
    lines
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) = line.split_once(':')?;
            let name: HeaderName = name.trim().parse().ok()?;
            let value: HeaderValue = value.trim().parse().ok()?;
            Some((name, value))
        })
        .collect::<Option<_>>()
        .ok_or_else(|| RestError::bad_request("Invalid headers"))
}

fn parse_number(name: &str, value: &str) -> Result<u64> {
    value
        .parse()
        .map_err(|_| RestError::bad_request(format!("Invalid {name}: {value}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_carries_credentials_and_messages_in_order() {
        let form = Form::parse(
            b"headers=Authorization%3ABearer%20a.b.%0D%0AX-Goog-Api-Key%3Ak%0D%0A&count=2&ofs=7&\
              req1___data__=%7B%22b%22%3A%22%2B%22%7D&req0___data__=%7B%7D",
        )
        .unwrap();
        assert_eq!(form.headers["authorization"], "Bearer a.b.");
        assert_eq!(form.headers["x-goog-api-key"], "k");
        assert_eq!(
            form.messages,
            [(7, "{}".to_owned()), (8, r#"{"b":"+"}"#.to_owned())]
        );
    }

    #[test]
    fn chunk_length_counts_utf16_code_units() {
        assert_eq!(chunk("é😀"), "3\né😀");
    }
}
