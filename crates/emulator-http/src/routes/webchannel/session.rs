//! State of one WebChannel connection, which outlives the HTTP requests that carry its messages.

use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    hash::{BuildHasher, RandomState},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
};
use emulator_database::FirestoreProject;
use futures_util::stream::{Stream, StreamExt, unfold};
use serde_json::json;
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, timeout_at},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Extensions, Request, Status, metadata::MetadataMap};

use super::{Rpc, chunk};
use crate::error::{RestError, Result};

/// The client gives up on a back channel that is silent for 1.5 times this long.
pub(super) const KEEP_ALIVE: Duration = Duration::from_secs(30);
/// How long a session survives without a back channel. The client waits up to a minute between its
/// attempts to reconnect.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Far more than parallel browser tests need, although every closed tab leaves its sessions behind
/// for `IDLE_TIMEOUT`. Such a session holds no connection, and 25 kB plus its unacknowledged
/// messages.
const MAX_SESSIONS: usize = 10_000;
/// Limit on what is kept for resending until the client acknowledges it. The client only does so
/// when it sends a request, so a back channel also ends after this many bytes to make it reconnect.
const MAX_UNACKNOWLEDGED_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default)]
pub(super) struct Sessions(Mutex<HashMap<String, Arc<Session>>>);

impl Sessions {
    pub(super) fn get(&self, id: &str) -> Result<Arc<Session>> {
        self.lock().get(id).cloned().ok_or_else(|| {
            // The client looks for these words to tell a lost session from a bad request.
            RestError::bad_request("Unknown SID")
        })
    }

    /// Starts a stream of `rpc`, to which `headers` are passed on as the metadata of the call.
    pub(super) fn open(
        self: &Arc<Self>,
        project: &'static FirestoreProject,
        rpc: Rpc,
        headers: HeaderMap,
    ) -> Result<Arc<Session>> {
        let mut sessions = self.lock();
        if sessions.len() >= MAX_SESSIONS {
            return Err(RestError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "UNAVAILABLE",
                "Too many open WebChannel sessions",
            ));
        }
        // A larger capacity would only add memory: the client sends one request at a time.
        let (sender, messages) = mpsc::channel(1);
        let session = Arc::new(Session {
            id:    new_session_id(),
            inbox: tokio::sync::Mutex::new(Inbox { next_id: 0, sender }),
            state: watch::Sender::new(State {
                outbox: VecDeque::new(),
                unacknowledged_bytes: 0,
                last_id: 0,
                finished: false,
                closed: false,
                back_channels: 0,
                back_channel: None,
                last_seen: Instant::now(),
            }),
        });
        sessions.insert(session.id.clone(), Arc::clone(&session));
        drop(sessions);

        let request = Request::from_parts(
            MetadataMap::from_headers(headers),
            Extensions::default(),
            ReceiverStream::new(messages),
        );
        tokio::spawn({
            let session = Arc::clone(&session);
            let sessions = Arc::clone(self);
            async move {
                tokio::select! {
                    () = session.pump(rpc.start(project, request)) => {}
                    () = session.closed_or_idle() => {}
                }
                session.close();
                sessions.lock().remove(&session.id);
            }
        });
        Ok(session)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Session>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Unpredictable, so that a client of an earlier emulator process cannot end up in the session of
/// another client.
fn new_session_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{:016x}{n:x}", RandomState::new().hash_one(n))
}

#[derive(Debug)]
pub(super) struct Session {
    pub(super) id: String,
    /// An async lock, because a retried request must wait for the one it repeats.
    inbox: tokio::sync::Mutex<Inbox>,
    state: watch::Sender<State>,
}

#[derive(Debug)]
struct Inbox {
    next_id: u64,
    sender:  mpsc::Sender<String>,
}

#[derive(Debug)]
struct State {
    /// Messages to the client that it has not acknowledged, by ascending id.
    outbox: VecDeque<(u64, String)>,
    unacknowledged_bytes: usize,
    last_id: u64,
    /// No more messages will be added to `outbox`.
    finished: bool,
    closed: bool,
    /// Number of back channels so far.
    back_channels: u64,
    /// Which of them is connected. A new one replaces the old one.
    back_channel: Option<u64>,
    last_seen: Instant,
}

impl State {
    fn push(&mut self, message: String) {
        self.last_id += 1;
        self.unacknowledged_bytes += message.len();
        self.outbox.push_back((self.last_id, message));
    }

    fn acknowledge(&mut self, id: u64) {
        while let Some((_, message)) = self.outbox.pop_front_if(|(first, _)| *first <= id) {
            self.unacknowledged_bytes -= message.len();
        }
    }
}

impl Session {
    pub(super) fn close(&self) {
        self.state.send_modify(|state| state.closed = true);
    }

    /// Passes messages with their ids to the stream handler, once each even if the client repeats a
    /// request. Waits while the handler is busy.
    pub(super) async fn receive(&self, messages: Vec<(u64, String)>) -> Result<()> {
        let mut inbox = self.inbox.lock().await;
        for (id, message) in messages {
            if id > inbox.next_id {
                return Err(RestError::bad_request(format!(
                    "Message {} is missing",
                    inbox.next_id
                )));
            }
            if id == inbox.next_id {
                // Fails when the handler has ended. The client finds the reason on its back
                // channel.
                drop(inbox.sender.send(message).await);
                inbox.next_id += 1;
            }
        }
        Ok(())
    }

    /// Notes a sign of life from a client that has seen all messages up to `acknowledged`.
    pub(super) fn acknowledge(&self, acknowledged: u64) {
        self.state.send_modify(|state| {
            state.acknowledge(acknowledged);
            state.last_seen = Instant::now();
        });
    }

    /// The answer to a request of the client: whether there is a back channel, the id of the last
    /// message and the number of bytes that are not acknowledged.
    pub(super) fn status(&self) -> String {
        let state = self.state.borrow();
        json!([
            u8::from(state.back_channel.is_some()),
            state.last_id,
            state.unacknowledged_bytes
        ])
        .to_string()
    }

    /// Queues everything the stream handler answers, and never returns, so that the client can
    /// still fetch the end of the stream.
    async fn pump(&self, mut responses: impl Stream<Item = Result<String, Status>> + Unpin) {
        let mut state = self.state.subscribe();
        while let Some(response) = responses.next().await {
            let message = response.unwrap_or_else(|status| error_message(&status));
            // Waiting here makes the handler wait too, as a slow gRPC client would.
            drop(
                state
                    .wait_for(|state| state.unacknowledged_bytes < MAX_UNACKNOWLEDGED_BYTES)
                    .await,
            );
            self.state.send_modify(|state| state.push(message));
        }
        drop(responses);
        self.state.send_modify(|state| {
            state.push(json!(["close"]).to_string());
            state.finished = true;
        });
        std::future::pending().await
    }

    async fn closed_or_idle(&self) {
        let mut changes = self.state.subscribe();
        loop {
            let idle_since = {
                let state = changes.borrow_and_update();
                if state.closed {
                    return;
                }
                state.back_channel.is_none().then_some(state.last_seen)
            };
            // The sender lives in `self`, so `changed` cannot fail.
            match idle_since {
                None => drop(changes.changed().await),
                Some(since) => {
                    if timeout_at(since + IDLE_TIMEOUT, changes.changed())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }

    /// The body of a back channel: all messages after `acknowledged`, including those that an
    /// earlier back channel sent but the client did not see.
    ///
    /// With `poll_timeout`, the body ends after the first batch or the timeout.
    pub(super) fn back_channel(
        self: Arc<Self>,
        acknowledged: u64,
        poll_timeout: Option<Duration>,
    ) -> impl Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
        self.acknowledge(acknowledged);
        let mut number = 0;
        self.state.send_modify(|state| {
            state.back_channels += 1;
            number = state.back_channels;
            state.back_channel = Some(number);
        });
        let back_channel = BackChannel {
            changes: self.state.subscribe(),
            session: self,
            number,
            last_sent: acknowledged,
            sent_bytes: 0,
            poll_timeout,
            ended: false,
        };
        unfold(back_channel, |mut back_channel| async move {
            let chunk = back_channel.next_chunk().await?;
            Some((Ok(Bytes::from(chunk)), back_channel))
        })
    }
}

struct BackChannel {
    session: Arc<Session>,
    changes: watch::Receiver<State>,
    number: u64,
    last_sent: u64,
    sent_bytes: usize,
    poll_timeout: Option<Duration>,
    ended: bool,
}

impl BackChannel {
    async fn next_chunk(&mut self) -> Option<String> {
        if self.ended {
            return None;
        }
        // A streaming client takes silence right after connecting for a proxy that buffers.
        let patience = match self.poll_timeout {
            None if self.sent_bytes == 0 => Duration::ZERO,
            None => KEEP_ALIVE,
            Some(timeout) => timeout.min(KEEP_ALIVE),
        };
        let deadline = Instant::now() + patience;
        loop {
            {
                let state = self.changes.borrow_and_update();
                if state.closed || state.back_channel != Some(self.number) {
                    return None;
                }
                let unsent: Vec<_> = state
                    .outbox
                    .iter()
                    .filter(|(id, _)| *id > self.last_sent)
                    .map(|(id, message)| format!("[{id},{message}]"))
                    .collect();
                if !unsent.is_empty() {
                    let chunk = chunk(&format!("[{}]", unsent.join(",")));
                    self.last_sent = state.last_id;
                    self.sent_bytes += chunk.len();
                    self.ended = self.poll_timeout.is_some()
                        || state.finished
                        || self.sent_bytes >= MAX_UNACKNOWLEDGED_BYTES;
                    return Some(chunk);
                }
            }
            if timeout_at(deadline, self.changes.changed()).await.is_err() {
                // The client takes over the id of every message, so repeat the last one.
                let chunk = chunk(&json!([[self.last_sent, ["noop"]]]).to_string());
                self.sent_bytes += chunk.len();
                self.ended = self.poll_timeout.is_some();
                return Some(chunk);
            }
        }
    }
}

impl Drop for BackChannel {
    fn drop(&mut self) {
        self.session.state.send_modify(|state| {
            if state.back_channel == Some(self.number) {
                state.back_channel = None;
                state.last_seen = Instant::now();
            }
        });
    }
}

fn error_message(status: &Status) -> String {
    json!([{ "error": { "message": status.message(), "status": code_name(status.code()) } }])
        .to_string()
}

fn code_name(code: Code) -> &'static str {
    match code {
        Code::Ok => "OK",
        Code::Cancelled => "CANCELLED",
        Code::Unknown => "UNKNOWN",
        Code::InvalidArgument => "INVALID_ARGUMENT",
        Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        Code::NotFound => "NOT_FOUND",
        Code::AlreadyExists => "ALREADY_EXISTS",
        Code::PermissionDenied => "PERMISSION_DENIED",
        Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        Code::FailedPrecondition => "FAILED_PRECONDITION",
        Code::Aborted => "ABORTED",
        Code::OutOfRange => "OUT_OF_RANGE",
        Code::Unimplemented => "UNIMPLEMENTED",
        Code::Internal => "INTERNAL",
        Code::Unavailable => "UNAVAILABLE",
        Code::DataLoss => "DATA_LOSS",
        Code::Unauthenticated => "UNAUTHENTICATED",
    }
}
