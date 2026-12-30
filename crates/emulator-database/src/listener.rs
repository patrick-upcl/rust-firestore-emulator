use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    marker::Unpin,
    pin::Pin,
    sync::{
        Arc,
        atomic::{self, AtomicUsize},
    },
};

use futures_util::FutureExt;
use googleapis::google::{
    firestore::v1::{
        Document, DocumentChange, DocumentDelete, DocumentRemove, ExistenceFilter, ListenRequest,
        ListenResponse, Target, TargetChange, listen_request,
        listen_response::ResponseType,
        target::{self, query_target},
        target_change::TargetChangeType,
    },
    protobuf::Timestamp,
};
use itertools::Itertools;
use tokio::sync::mpsc;
use tokio_stream::{
    StreamExt, StreamMap, StreamNotifyClose,
    wrappers::{BroadcastStream, ReceiverStream, errors::BroadcastStreamRecvError},
};
use tracing::{Level, debug, error, instrument, warn};

use crate::{
    DatabaseEdition, FirestoreDatabase, FirestoreProject, GenericDatabaseError,
    database::{read_consistency::ReadConsistency, reference::Ref},
    document::StoredDocumentVersion,
    error::Result,
    event::DatabaseEvent,
    query::{Query, QueryMatch},
    reference::{DocumentRef, RootRef},
    required_option,
    rules::{Caller, Guard, LookupBudget},
    unimplemented, unimplemented_bool, unimplemented_option,
};

/// The Node.js server SDK opens one stream per listener, always with this target id. It gets an
/// error of that target as the status of the stream, which keeps the gRPC code; every other target
/// gets `TargetChange(REMOVE)`, so that its neighbours on the stream live on. So does a target that
/// rules refuse, because they do not apply to server SDKs.
const SERVER_SDK_TARGET_ID: i32 = 1;
/// Bounds the memory of a stream whose client only ever adds targets.
const MAX_TARGETS_PER_STREAM: usize = 10_000;
const MAX_RESET_RETRIES: usize = 3;

const TARGET_CHANGE_DEFAULT: TargetChange = TargetChange {
    target_change_type: TargetChangeType::NoChange as _,
    target_ids: Vec::new(),
    cause: None,
    resume_token: Vec::new(),
    read_time: None,
};

fn target_add(target_id: i32) -> ResponseType {
    ResponseType::TargetChange(TargetChange {
        target_change_type: TargetChangeType::Add as _,
        target_ids: vec![target_id],
        ..TARGET_CHANGE_DEFAULT
    })
}

fn target_reset(target_id: i32) -> ResponseType {
    ResponseType::TargetChange(TargetChange {
        target_change_type: TargetChangeType::Reset as _,
        target_ids: vec![target_id],
        ..TARGET_CHANGE_DEFAULT
    })
}

fn document_change(target_id: i32, document: Document) -> ResponseType {
    ResponseType::DocumentChange(DocumentChange {
        document: Some(document),
        target_ids: vec![target_id],
        removed_target_ids: vec![],
    })
}

fn document_removed_change(target_id: i32, document: Document) -> ResponseType {
    ResponseType::DocumentChange(DocumentChange {
        document: Some(document),
        target_ids: vec![],
        removed_target_ids: vec![target_id],
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedResumeType {
    FullSnapshot,
    ResumeAt(Timestamp),
    FutureReadTime(Timestamp),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResumeResolution {
    /// Target was rejected non-fatally (`TargetChange(REMOVE)` already sent); keep stream open.
    Rejected,
    FullSnapshot,
    ResumeAt(Timestamp),
}

fn parse_resume_type(
    resume_type: Option<target::ResumeType>,
) -> std::result::Result<ParsedResumeType, GenericDatabaseError> {
    parse_resume_type_at(resume_type, Timestamp::now())
}

fn parse_resume_type_at(
    resume_type: Option<target::ResumeType>,
    now: Timestamp,
) -> std::result::Result<ParsedResumeType, GenericDatabaseError> {
    match resume_type {
        None => Ok(ParsedResumeType::FullSnapshot),
        Some(target::ResumeType::ResumeToken(token)) if token.is_empty() => {
            Ok(ParsedResumeType::FullSnapshot)
        }
        Some(target::ResumeType::ResumeToken(token)) => {
            // Resume tokens are opaque cursors rather than caller-chosen timestamps, so malformed,
            // pre-epoch (`< 0`), and future (`> now`) tokens reject immediately without `ADD`.
            let ts = Timestamp::from_token(token)
                .map_err(|_| GenericDatabaseError::invalid_argument("bad resume token"))?;
            if ts.seconds < 0 || ts > now {
                return Err(GenericDatabaseError::invalid_argument("bad resume token"));
            }
            Ok(ParsedResumeType::ResumeAt(ts))
        }
        Some(target::ResumeType::ReadTime(time)) => {
            if time.seconds == 0 && time.nanos == 0 {
                // Cloud treats Proto3's default `(0, 0)` timestamp as an unset `read_time`
                // sentinel rather than Unix epoch.
                return Err(GenericDatabaseError::invalid_argument(
                    "Must provide a read time.",
                ));
            }
            if time.seconds < 0 {
                return Err(GenericDatabaseError::invalid_argument(format!(
                    "Invalid read_time: seconds ({}) must be non-negative",
                    time.seconds
                )));
            }
            if !(0..1_000_000_000).contains(&time.nanos) {
                return Err(GenericDatabaseError::invalid_argument(format!(
                    "Invalid read_time: nanos ({}) must be in [0, 999_999_999]",
                    time.nanos
                )));
            }
            if !time.is_valid_proto3() {
                return Err(GenericDatabaseError::invalid_argument(format!(
                    "Invalid read_time: seconds ({}) out of range",
                    time.seconds
                )));
            }
            if time > now {
                Ok(ParsedResumeType::FutureReadTime(time))
            } else {
                Ok(ParsedResumeType::ResumeAt(time))
            }
        }
    }
}

fn document_delete(target_id: i32, document: &DocumentRef, read_time: Timestamp) -> ResponseType {
    ResponseType::DocumentDelete(DocumentDelete {
        document: document.to_string(),
        removed_target_ids: vec![target_id],
        read_time: Some(read_time),
    })
}

fn document_remove(target_id: i32, document: &DocumentRef, read_time: Timestamp) -> ResponseType {
    ResponseType::DocumentRemove(DocumentRemove {
        document: document.to_string(),
        removed_target_ids: vec![target_id],
        read_time: Some(read_time),
    })
}

/// Accumulates `(doc_ref, item)` pairs without allocating or sorting when at most one item is
/// collected; sorts deterministically by [`DocumentRef`] (`Ord`) when `len > 1`.
enum OrderedUpdates<'a, T> {
    Empty,
    One(&'a DocumentRef, T),
    Many(Vec<(&'a DocumentRef, T)>),
}

impl<'a, T> OrderedUpdates<'a, T> {
    fn push(&mut self, doc_ref: &'a DocumentRef, item: T) {
        match std::mem::replace(self, Self::Empty) {
            Self::Empty => *self = Self::One(doc_ref, item),
            Self::One(first_ref, first_item) => {
                *self = Self::Many(vec![(first_ref, first_item), (doc_ref, item)]);
            }
            Self::Many(mut items) => {
                items.push((doc_ref, item));
                *self = Self::Many(items);
            }
        }
    }

    fn into_sorted_vec<U>(self, mut map: impl FnMut(T) -> U) -> Vec<U> {
        match self {
            Self::Empty => Vec::new(),
            Self::One(_, item) => vec![map(item)],
            Self::Many(mut items) => {
                items.sort_unstable_by_key(|(a, _)| *a);
                items.into_iter().map(|(_, item)| map(item)).collect()
            }
        }
    }
}

pub(crate) struct Listener {
    /// For debug purposes.
    id: usize,
    project: &'static FirestoreProject,
    caller: Caller,
    /// Subscribed while there are targets; all targets of a stream listen to the same database.
    database_events: DatabaseEvents,
    /// Taken from `database_events` by [`Listener::catch_up`], but not processed yet.
    deferred_event: Option<DatabaseEventItem>,
    sender: mpsc::Sender<Result<ListenResponse>>,
    targets: BTreeMap<i32, ListenerTarget>,
    /// Read time of the last consistent snapshot of the entire stream.
    last_read_time: Timestamp,
}

type DatabaseEvents = StreamMap<RootRef, StreamNotifyClose<BroadcastStream<Arc<DatabaseEvent>>>>;
type DatabaseEventItem = (
    RootRef,
    Option<std::result::Result<Arc<DatabaseEvent>, BroadcastStreamRecvError>>,
);

async fn next_database_event(
    deferred: &mut Option<DatabaseEventItem>,
    events: &mut DatabaseEvents,
) -> Option<DatabaseEventItem> {
    match deferred.take() {
        Some(item) => Some(item),
        None => events.next().await,
    }
}

impl Listener {
    fn new(
        id: usize,
        project: &'static FirestoreProject,
        caller: Caller,
        sender: mpsc::Sender<Result<ListenResponse>>,
    ) -> Self {
        Self {
            id,
            project,
            caller,
            database_events: Default::default(),
            deferred_event: None,
            sender,
            // No targets yet, they are added by messages in the request stream.
            targets: Default::default(),
            last_read_time: Default::default(),
        }
    }

    pub(crate) fn start(
        project: &'static FirestoreProject,
        caller: Caller,
        request_stream: impl tokio_stream::Stream<Item = ListenRequest> + Send + Unpin + 'static,
    ) -> ReceiverStream<Result<ListenResponse>> {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

        let (sender, rx) = mpsc::channel(16);
        let id = NEXT_ID.fetch_add(1, atomic::Ordering::Relaxed);
        let listener = Self::new(id, project, caller, sender);

        tokio::spawn(listener.go(request_stream));

        ReceiverStream::new(rx)
    }

    #[instrument(level = Level::DEBUG, name = "listener", skip_all, fields(id = self.id), err(level = Level::DEBUG))]
    async fn go(
        mut self,
        mut request_stream: impl tokio_stream::Stream<Item = ListenRequest> + Send + Unpin,
    ) -> Result<()> {
        // Every Listener has a single event-loop, this is it:
        loop {
            tokio::select! {
                _ = self.sender.closed() => {
                    debug!("response stream closed");
                    return Ok(());
                }

                req = request_stream.next() => {
                    match req {
                        Some(msg) => {
                            if let Err(err) = self.process_request(msg).await {
                                self.send_err(err).await?;
                                return Ok(());
                            }
                        }
                        // We're done, drop the listener.
                        None => {
                            debug!("request stream finished");
                            return Ok(());
                        }
                    }
                }

                Some(item) = next_database_event(&mut self.deferred_event, &mut self.database_events) => {
                    if let Err(err) = self.process_database_event(item).await {
                        self.send_err(err).await?;
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn process_database_event(&mut self, (db_name, item): DatabaseEventItem) -> Result<()> {
        match item {
            // Database was dropped, reconnect to automatically create a new Database.
            None => self.reacquire_and_reset(&db_name).await,
            // Received an event from the database.
            Some(Ok(event)) => {
                let now = Timestamp::now();
                let Some(read_time) = self.process_event(&event, now).await? else {
                    return Ok(());
                };
                if read_time == now {
                    self.catch_up(now).await?;
                }
                self.send_snapshot(read_time).await
            }
            // Buffer overflow, we weren't able to keep up with the amount of events of the
            // database.
            Some(Err(BroadcastStreamRecvError::Lagged(count))) => {
                warn!(
                    id = self.id,
                    count = count,
                    "listener missed {} events, because of buffer overflow",
                    count
                );
                self.reacquire_and_reset(&db_name).await
            }
        }
    }

    #[instrument(level = Level::DEBUG, skip_all, err(level = Level::DEBUG))]
    async fn process_request(&mut self, msg: ListenRequest) -> Result<()> {
        let ListenRequest {
            database,
            // Only tell why the client adds the target, e.g. `goog-listen-tags: limbo-document`.
            labels: _,
            target_change,
            request_options,
        } = msg;
        unimplemented_option!(request_options);
        required_option!(target_change);

        let db_name: RootRef = database.parse()?;
        if let Some(current) = self.database_events.keys().find(|name| **name != db_name) {
            return Err(GenericDatabaseError::invalid_argument(format!(
                "this listen stream belongs to database {current}, not {db_name}"
            )));
        }

        // The rules at this moment stay in force for the target.
        let guard = self.project.guard(&self.caller, &db_name)?;

        match target_change {
            listen_request::TargetChange::AddTarget(target) => {
                let target_id = target.target_id;
                debug!(target_id);
                if target_id == 0 {
                    unimplemented!("target_id assigned by the server")
                }
                if target_id < 0 || self.targets.contains_key(&target_id) {
                    return Err(GenericDatabaseError::invalid_argument(format!(
                        "target_id {target_id} is negative or already active on this stream"
                    )));
                }
                let database = self.project.database(&db_name).await;
                match parse_target(&database, target, guard) {
                    Ok((target, resume_type)) => {
                        self.add_target(database, target_id, target, resume_type)
                            .await
                    }
                    Err(err) => self.fail_target(target_id, err).await,
                }
            }
            listen_request::TargetChange::RemoveTarget(target_id) => {
                // Also confirmed for an unknown target: the client may not yet have seen that the
                // server removed it, and it waits for an answer to every request.
                self.forget_target(target_id);
                self.send_target_remove(target_id, None).await
            }
        }
    }

    /// Adds a target to the stream and sends its initial state. The only place where this happens.
    #[instrument(level = Level::DEBUG, skip_all, err(level = Level::DEBUG))]
    async fn add_target(
        &mut self,
        database: Arc<FirestoreDatabase>,
        target_id: i32,
        mut target: ListenerTarget,
        resume_type: Option<target::ResumeType>,
    ) -> Result<()> {
        if self.targets.len() >= MAX_TARGETS_PER_STREAM {
            let err = GenericDatabaseError::failed_precondition(format!(
                "a listen stream can have at most {MAX_TARGETS_PER_STREAM} targets"
            ));
            return self.fail_target(target_id, err).await;
        }
        let resume_time = match self.resolve_resume_type(target_id, resume_type).await? {
            ResumeResolution::Rejected => return Ok(()),
            ResumeResolution::FullSnapshot => None,
            ResumeResolution::ResumeAt(ts) => Some(ts),
        };

        // Subscribe before reading, so that every write is either read now or delivered as event.
        self.ensure_subscribed_to(&database);

        // Response: I'm on it!
        self.send(target_add(target_id)).await?;

        let result = target.start(target_id, &database, resume_time).await;
        self.targets.insert(target_id, target);
        if matches!(&result, Err(err) if is_cleared_retryable(&database, err)) {
            return self.reacquire_and_reset(&database.name).await;
        }

        if let Some(read_time) = self.deliver(target_id, result).await? {
            self.catch_up(read_time).await?;
            self.send_snapshot(read_time).await?;
        }
        Ok(())
    }

    /// A snapshot of the stream promises that every target is up to date until its read time. So
    /// after one target was read at `read_time`, the other targets need the events until then that
    /// are still waiting.
    async fn catch_up(&mut self, read_time: Timestamp) -> Result<()> {
        if self.targets.len() == 1 {
            return Ok(());
        }
        while let Some(Some(item)) =
            next_database_event(&mut self.deferred_event, &mut self.database_events).now_or_never()
        {
            match item {
                (_, Some(Ok(event))) if event.update_time <= read_time => {
                    self.process_event(&event, read_time).await?;
                }
                later => {
                    self.deferred_event = Some(later);
                    break;
                }
            }
        }
        Ok(())
    }

    /// Sends the changes of one database event to all targets. Returns the read time if there were
    /// any, the caller then has to complete them with [`Listener::send_snapshot`]. Queries that
    /// have to run again do so at `requery_time`, which covers all events until then at once.
    #[instrument(level = Level::DEBUG, skip_all, err(level = Level::DEBUG))]
    async fn process_event(
        &mut self,
        event: &DatabaseEvent,
        requery_time: Timestamp,
    ) -> Result<Option<Timestamp>> {
        // We rely on the fact that this function will complete before any other events are
        // processed. That's why we know for sure that the output stream is not used for
        // something else until we respond with our NO_CHANGE msg. That msg means that everything is
        // up to date until that point and this is (for now) the easiest way to make sure
        // that is actually the case. This is probably okay, but if it becomes a hotspot we
        // might look into optimizing later.
        let Some(database) = event.database.upgrade() else {
            return Ok(None);
        };
        if database.is_cleared() {
            return Ok(None);
        }

        let target_ids = self.targets.keys().copied().collect_vec();
        let mut read_time = None;
        for target_id in target_ids {
            let Some(target) = self.targets.get_mut(&target_id) else {
                continue;
            };
            let result = target
                .process_event(target_id, &database, event, requery_time)
                .await;
            match &result {
                Err(err) if is_cleared_retryable(&database, err) => return Ok(None),
                Ok((_, msgs)) if msgs.is_empty() => continue,
                _ => {}
            }
            read_time = read_time.max(self.deliver(target_id, result).await?);
        }
        Ok(read_time)
    }

    /// Sends the new state of a target, followed by CURRENT. Every version of a document that goes
    /// to the client passes here. A target that failed is removed from the stream.
    async fn deliver(
        &mut self,
        target_id: i32,
        result: Result<(Timestamp, Vec<ResponseType>)>,
    ) -> Result<Option<Timestamp>> {
        let (read_time, msgs) = match result {
            Ok(changes) => changes,
            Err(err) => {
                self.fail_target(target_id, err).await?;
                return Ok(None);
            }
        };
        for msg in msgs {
            self.send(msg).await?;
        }
        // Response: I've sent you the state of all documents now
        self.send_read_time(TargetChangeType::Current, vec![target_id], read_time)
            .await?;
        Ok(Some(read_time))
    }

    async fn reacquire_and_reset(&mut self, db_name: &RootRef) -> Result<()> {
        if self.targets.is_empty() {
            return Ok(());
        }
        let database = reacquire_database(
            self.project,
            &mut self.database_events,
            db_name,
            required_edition(&self.targets),
        )
        .await?;
        self.reset(database).await
    }

    /// Sends the full state of all targets, all at the same read time.
    async fn reset(&mut self, database: Arc<FirestoreDatabase>) -> Result<()> {
        let required_edition = required_edition(&self.targets);
        let (read_time, results) = retry_on_cleared(
            self.project,
            &mut self.database_events,
            database,
            required_edition,
            &mut self.targets,
            |targets, db| {
                Box::pin(async move {
                    let read_time = Timestamp::now();
                    let mut results = Vec::with_capacity(targets.len());
                    for (&target_id, target) in targets {
                        let result = target.reset(target_id, db, read_time).await;
                        match result {
                            Err(err) if is_cleared_retryable(db, &err) => return Err(err),
                            result => results.push((target_id, result)),
                        }
                    }
                    Ok((read_time, results))
                })
            },
        )
        .await?;
        for (target_id, result) in results {
            self.deliver(target_id, result).await?;
        }
        self.send_snapshot(read_time).await
    }

    /// Ends a single target because of an error, see [`SERVER_SDK_TARGET_ID`]. When the database
    /// was replaced too often the stream ends, clients then connect again.
    async fn fail_target(&mut self, target_id: i32, cause: GenericDatabaseError) -> Result<()> {
        self.forget_target(target_id);
        let from_server_sdk = target_id == SERVER_SDK_TARGET_ID
            && self.targets.is_empty()
            && !matches!(cause, GenericDatabaseError::PermissionDenied(_));
        if from_server_sdk || matches!(cause, GenericDatabaseError::Aborted(_)) {
            return Err(cause);
        }
        self.send_target_remove(target_id, Some(cause)).await
    }

    fn forget_target(&mut self, target_id: i32) {
        self.targets.remove(&target_id);
        if self.targets.is_empty() {
            self.database_events.clear();
            self.deferred_event = None;
        }
    }

    async fn resolve_resume_type(
        &self,
        target_id: i32,
        resume_type: Option<target::ResumeType>,
    ) -> Result<ResumeResolution> {
        match parse_resume_type(resume_type) {
            Ok(ParsedResumeType::FullSnapshot) => Ok(ResumeResolution::FullSnapshot),
            Ok(ParsedResumeType::ResumeAt(ts)) => Ok(ResumeResolution::ResumeAt(ts)),
            Ok(ParsedResumeType::FutureReadTime(time)) => {
                // Cloud emits ADD -> NO_CHANGE(read_time) -> REMOVE for valid future read_times
                // rather than rejecting before ADD.
                self.send(target_add(target_id)).await?;
                self.send(ResponseType::TargetChange(TargetChange {
                    // Without target ids it would move all targets to the future.
                    target_ids: if self.targets.is_empty() {
                        Vec::new()
                    } else {
                        vec![target_id]
                    },
                    read_time: Some(time),
                    resume_token: time.get_token().unwrap_or_default(),
                    ..TARGET_CHANGE_DEFAULT
                }))
                .await?;
                let cause = GenericDatabaseError::invalid_argument(
                    "The requested 'read_time' cannot be in the future.",
                );
                self.send_target_remove(target_id, Some(cause)).await?;
                Ok(ResumeResolution::Rejected)
            }
            Err(err) => {
                self.send_target_remove(target_id, Some(err)).await?;
                Ok(ResumeResolution::Rejected)
            }
        }
    }

    async fn send_target_remove(
        &self,
        target_id: i32,
        cause: Option<GenericDatabaseError>,
    ) -> Result<()> {
        self.send(ResponseType::TargetChange(TargetChange {
            target_change_type: TargetChangeType::Remove as _,
            target_ids: vec![target_id],
            cause: cause.map(Into::into),
            ..TARGET_CHANGE_DEFAULT
        }))
        .await
    }

    fn ensure_subscribed_to(&mut self, database: &FirestoreDatabase) {
        if !self.database_events.contains_key(&database.name) {
            self.database_events.insert(
                database.name.clone(),
                StreamNotifyClose::new(BroadcastStream::new(database.subscribe())),
            );
        }
    }

    /// Response: Oh, by the way, everything is up to date. 🤷🏼‍♂️
    async fn send_snapshot(&mut self, read_time: Timestamp) -> Result<()> {
        self.send_read_time(TargetChangeType::NoChange, Vec::new(), read_time)
            .await
    }

    async fn send_read_time(
        &mut self,
        target_change_type: TargetChangeType,
        target_ids: Vec<i32>,
        read_time: Timestamp,
    ) -> Result<()> {
        // Commits to different documents can report their events out of order, but clients ignore a
        // snapshot that is older than the previous one.
        self.last_read_time = self.last_read_time.max(read_time);
        self.send(ResponseType::TargetChange(TargetChange {
            target_change_type: target_change_type as _,
            target_ids,
            read_time: Some(self.last_read_time),
            resume_token: self
                .last_read_time
                .get_token()
                .expect("Timestamp should not be outside of common era"),
            ..TARGET_CHANGE_DEFAULT
        }))
        .await
    }

    #[instrument(level = Level::DEBUG, skip_all, fields(message = display(show_response_type(&response_type))), err(level = Level::DEBUG))]
    async fn send(&self, response_type: ResponseType) -> Result<()> {
        self.sender
            .send(Ok(ListenResponse {
                response_type: Some(response_type),
            }))
            .await
            .map_err(|_| GenericDatabaseError::cancelled("stream closed"))
    }

    #[instrument(level = Level::DEBUG, skip(self), err(level = Level::DEBUG))]
    async fn send_err(&self, err: GenericDatabaseError) -> Result<()> {
        self.sender
            .send(Err(err))
            .await
            .map_err(|_| GenericDatabaseError::cancelled("stream closed"))
    }
}

fn is_cleared_retryable(database: &FirestoreDatabase, err: &GenericDatabaseError) -> bool {
    database.is_cleared() && matches!(err, GenericDatabaseError::Aborted(_))
}

fn edition_mismatch_error(
    db_name: &RootRef,
    query_edition: DatabaseEdition,
    db_edition: DatabaseEdition,
) -> GenericDatabaseError {
    error!(
        database = %db_name,
        %query_edition,
        %db_edition,
        "Database {} edition changed from {} to {}; terminating query listener",
        db_name,
        query_edition,
        db_edition
    );
    GenericDatabaseError::failed_precondition(format!(
        "Database {} edition changed from {} to {}; re-create query listener",
        db_name, query_edition, db_edition
    ))
}

async fn reacquire_database(
    project: &'static FirestoreProject,
    database_events: &mut DatabaseEvents,
    db_name: &RootRef,
    required_edition: Option<DatabaseEdition>,
) -> Result<Arc<FirestoreDatabase>> {
    let database = match project
        .database_for_listener(db_name, required_edition)
        .await
    {
        Ok(database) => database,
        Err(default_edition) => {
            let query_edition = required_edition
                .expect("database_for_listener only returns Err when required_edition is Some");
            return Err(edition_mismatch_error(
                db_name,
                query_edition,
                default_edition,
            ));
        }
    };
    database_events.insert(
        database.name.clone(),
        StreamNotifyClose::new(BroadcastStream::new(database.subscribe())),
    );
    Ok(database)
}

async fn retry_on_cleared<State: Send, T>(
    project: &'static FirestoreProject,
    database_events: &mut DatabaseEvents,
    mut database: Arc<FirestoreDatabase>,
    required_edition: Option<DatabaseEdition>,
    state: &mut State,
    mut op: impl for<'a> FnMut(
        &'a mut State,
        &'a FirestoreDatabase,
    ) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>,
) -> Result<T> {
    let mut retries = 0;
    loop {
        match op(state, &database).await {
            Ok(res) => return Ok(res),
            Err(err) if is_cleared_retryable(&database, &err) && retries < MAX_RESET_RETRIES => {
                retries += 1;
                database =
                    reacquire_database(project, database_events, &database.name, required_edition)
                        .await?;
            }
            Err(err) => return Err(err),
        }
    }
}

fn required_edition(targets: &BTreeMap<i32, ListenerTarget>) -> Option<DatabaseEdition> {
    targets.values().find_map(ListenerTarget::required_edition)
}

fn parse_target(
    database: &FirestoreDatabase,
    target: Target,
    guard: Option<Guard>,
) -> Result<(ListenerTarget, Option<target::ResumeType>)> {
    let Target {
        target_id: _,
        once,
        // Asks for `ExistenceFilter.unchanged_names`, which a server may leave out.
        expected_count: _,
        target_type,
        resume_type,
    } = target;
    unimplemented_bool!(once);
    required_option!(target_type);

    let target = match target_type {
        target::TargetType::Query(target::QueryTarget { parent, query_type }) => {
            required_option!(query_type);
            let query_target::QueryType::StructuredQuery(query) = query_type;
            let parent: Ref = parent.parse()?;
            if parent.root() != &database.name {
                return Err(GenericDatabaseError::invalid_argument(format!(
                    "query parent {parent} does not belong to database {}",
                    database.name
                )));
            }
            let query = Query::from_structured(
                parent,
                query,
                ReadConsistency::Default,
                database.enterprise_edition(),
            )?;
            debug!(?query);
            ListenerTarget::QueryTarget(QueryTarget {
                guard,
                ..QueryTarget::new(query)
            })
        }
        target::TargetType::Documents(target::DocumentsTarget { documents }) => {
            let Ok(document) = documents.into_iter().exactly_one() else {
                unimplemented!("multiple documents inside a single listen target")
            };
            let name: DocumentRef = document.parse()?;
            if name.collection_ref.root_ref != database.name {
                return Err(GenericDatabaseError::invalid_argument(format!(
                    "document {name} does not belong to database {}",
                    database.name
                )));
            }
            let target = DocumentTarget {
                name,
                last_read_time: Default::default(),
            };
            ListenerTarget::DocumentTarget(target, guard)
        }
    };
    Ok((target, resume_type))
}

enum ListenerTarget {
    DocumentTarget(DocumentTarget, Option<Guard>),
    QueryTarget(QueryTarget),
}

impl ListenerTarget {
    fn required_edition(&self) -> Option<DatabaseEdition> {
        match self {
            ListenerTarget::DocumentTarget(..) => None,
            ListenerTarget::QueryTarget(target) => Some(DatabaseEdition::from_enterprise(
                target.query.enterprise_edition(),
            )),
        }
    }

    /// Returns the initial state of a new target, or only the changes since `resume_time`.
    async fn start(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        resume_time: Option<Timestamp>,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        if let ListenerTarget::QueryTarget(target) = self
            && let Some(guard) = &target.guard
        {
            guard.check_query(database, &target.query).await?;
        }
        match (self, resume_time) {
            (ListenerTarget::DocumentTarget(target, guard), _) => {
                target
                    .start(target_id, database, guard.as_ref(), resume_time)
                    .await
            }
            (ListenerTarget::QueryTarget(target), None) => {
                target.reset(target_id, database, Timestamp::now()).await
            }
            (ListenerTarget::QueryTarget(target), Some(prev_time)) => {
                target.resume(target_id, database, prev_time).await
            }
        }
    }

    async fn process_event(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        event: &DatabaseEvent,
        requery_time: Timestamp,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        match self {
            ListenerTarget::DocumentTarget(target, guard) => {
                let msgs = target
                    .process_event(target_id, database, guard.as_ref(), event)
                    .await?;
                Ok((event.update_time, msgs))
            }
            ListenerTarget::QueryTarget(target) => {
                target
                    .process_event(target_id, database, event, requery_time)
                    .await
            }
        }
    }

    async fn reset(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        read_time: Timestamp,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        match self {
            ListenerTarget::DocumentTarget(target, guard) => {
                target
                    .reset(target_id, database, guard.as_ref(), read_time)
                    .await
            }
            ListenerTarget::QueryTarget(target) => {
                target.reset(target_id, database, read_time).await
            }
        }
    }
}

struct DocumentTarget {
    name: DocumentRef,
    last_read_time: Timestamp,
}

impl DocumentTarget {
    async fn start(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        guard: Option<&Guard>,
        resume_time: Option<Timestamp>,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        // Determine the latest version at the pinned snapshot timestamp so concurrent writes after
        // `read_time` are delivered via the already-subscribed broadcast channel instead of
        // duplicating the initial snapshot.
        let read_time = Timestamp::now();
        let (update_time, msg) = self.read(target_id, database, guard, read_time).await?;
        // Only send if newer than the resume_token
        let is_known = resume_time
            .zip(update_time)
            .is_some_and(|(previous_time, update_time)| update_time <= previous_time);
        Ok((read_time, if is_known { vec![] } else { vec![msg] }))
    }

    /// Returns the version at `read_time` as message, with its update time if the document exists.
    async fn read(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        guard: Option<&Guard>,
        read_time: Timestamp,
    ) -> Result<(Option<Timestamp>, ResponseType)> {
        let doc = database
            .get_doc(&self.name, ReadConsistency::ReadTime(read_time))
            .await?;
        self.check(database, guard, doc.as_deref()).await?;
        self.last_read_time = read_time;
        Ok(match doc {
            // This is the current version, whether you like it or not.
            Some(d) => (
                Some(d.update_time),
                document_change(target_id, d.to_document()),
            ),
            None => (None, document_delete(target_id, &self.name, read_time)),
        })
    }

    /// Fails unless the caller may see this version. Every version goes to the client after this.
    async fn check(
        &self,
        database: &FirestoreDatabase,
        guard: Option<&Guard>,
        doc: Option<&StoredDocumentVersion>,
    ) -> Result<()> {
        let Some(guard) = guard else {
            return Ok(());
        };
        let mut budget = LookupBudget::single_document();
        guard
            .check_get(database, &self.name, doc, &mut budget)
            .await
    }

    async fn process_event(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        guard: Option<&Guard>,
        event: &DatabaseEvent,
    ) -> Result<Vec<ResponseType>> {
        let Some(update) = event.updates.get(&self.name) else {
            return Ok(vec![]);
        };
        let update_time = update.update_time();
        if self.last_read_time >= update_time {
            return Ok(vec![]);
        }
        let doc = update.stored_document();
        self.check(database, guard, doc.map(Arc::as_ref)).await?;
        self.last_read_time = update_time;

        Ok(vec![match doc {
            Some(d) => document_change(target_id, d.to_document()),
            None => document_delete(target_id, update.name(), update_time),
        }])
    }

    async fn reset(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        guard: Option<&Guard>,
        read_time: Timestamp,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        let (_, msg) = self.read(target_id, database, guard, read_time).await?;
        Ok((read_time, vec![target_reset(target_id), msg]))
    }
}

struct QueryTarget {
    query: Box<Query>,
    guard: Option<Guard>,
    reset_on_update: bool,
    last_reset_time: Timestamp,
    doctargets_by_name: HashMap<DocumentRef, DocumentTarget>,
}
impl QueryTarget {
    fn new(query: Box<Query>) -> Self {
        let reset_on_update = query.reset_on_update();
        Self {
            query,
            guard: None,
            reset_on_update,
            last_reset_time: Timestamp::default(),
            doctargets_by_name: Default::default(),
        }
    }

    fn ensure_matching_edition(&self, database: &FirestoreDatabase) -> Result<()> {
        let query_edition = DatabaseEdition::from_enterprise(self.query.enterprise_edition());
        let db_edition = database.settings().edition;
        if query_edition != db_edition {
            return Err(edition_mismatch_error(
                &database.name,
                query_edition,
                db_edition,
            ));
        }
        Ok(())
    }

    async fn process_event(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        event: &DatabaseEvent,
        requery_time: Timestamp,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        self.ensure_matching_edition(database)?;
        if event.update_time <= self.last_reset_time {
            return Ok((self.last_reset_time, vec![]));
        }

        if self.query.has_find_nearest() {
            Ok((
                event.update_time,
                self.process_find_nearest_event(target_id, event),
            ))
        } else {
            self.process_standard_event(target_id, database, event, requery_time)
                .await
        }
    }

    fn process_find_nearest_event(
        &mut self,
        target_id: i32,
        event: &DatabaseEvent,
    ) -> Vec<ResponseType> {
        let mut updates_to_apply = OrderedUpdates::Empty;
        for update in event.updates.values() {
            let name = update.name();
            let update_time = update.update_time();
            match update.stored_document() {
                Some(doc) => {
                    if self.query.matches_prefilters(doc) {
                        if let Some(target) = self.doctargets_by_name.get_mut(name) {
                            if target.last_read_time >= update_time {
                                continue;
                            }
                            target.last_read_time = update_time;
                        } else {
                            self.doctargets_by_name.insert(
                                name.clone(),
                                DocumentTarget {
                                    name: name.clone(),
                                    last_read_time: update_time,
                                },
                            );
                        }
                        updates_to_apply.push(
                            name,
                            document_change(target_id, self.query.project_base(doc)),
                        );
                    } else if let Some(target) = self.doctargets_by_name.get(name)
                        && target.last_read_time < update_time
                    {
                        self.doctargets_by_name.remove(name);
                        updates_to_apply.push(name, document_remove(target_id, name, update_time));
                    }
                }
                None => {
                    if let Some(target) = self.doctargets_by_name.get(name)
                        && target.last_read_time < update_time
                    {
                        self.doctargets_by_name.remove(name);
                        updates_to_apply.push(name, document_delete(target_id, name, update_time));
                    }
                }
            }
        }
        updates_to_apply.into_sorted_vec(std::convert::identity)
    }

    async fn process_standard_event(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        event: &DatabaseEvent,
        requery_time: Timestamp,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        let mut updates_to_apply = OrderedUpdates::Empty;
        let needs_reset = 'reset: {
            for update in event.updates.values() {
                let name = update.name();
                let doc = update.stored_document();
                let should_be_included =
                    matches!(doc, Some(doc) if self.query.includes_document(doc)?);
                let target = self.doctargets_by_name.get_mut(name);
                if should_be_included != target.is_some()
                    || self.query.affects_offset_window(&name.collection_ref)
                {
                    break 'reset true;
                }
                let Some(target) = target else {
                    continue;
                };
                if self.reset_on_update {
                    break 'reset true;
                }
                if target.last_read_time < update.update_time() {
                    target.last_read_time = update.update_time();
                    if let Some(doc) = doc {
                        updates_to_apply.push(name, doc);
                    }
                }
            }
            false
        };

        if needs_reset {
            let previous = self.doctargets_by_name.keys().cloned().collect_vec();
            let (read_time, mut msgs) = self.reset(target_id, database, requery_time).await?;

            // Client SDKs evaluate the query on their own cache as well. Without the new version
            // they show a document that left the query until they looked it up themselves.
            for name in previous.into_iter().sorted_unstable() {
                if self.doctargets_by_name.contains_key(&name) {
                    continue;
                }
                let doc = database
                    .get_doc(&name, ReadConsistency::ReadTime(read_time))
                    .await?;
                msgs.push(match doc {
                    Some(doc) => {
                        self.left_query(target_id, database, &doc, read_time)
                            .await?
                    }
                    None => document_delete(target_id, &name, read_time),
                });
            }
            Ok((read_time, msgs))
        } else {
            Ok((
                event.update_time,
                updates_to_apply.into_sorted_vec(|doc| {
                    document_change(target_id, self.query.project_base(doc))
                }),
            ))
        }
    }

    /// Reports a document that no longer matches. The rules that allowed the query say nothing
    /// about its new version, so a client only gets that when it may read the document itself.
    async fn left_query(
        &self,
        target_id: i32,
        database: &FirestoreDatabase,
        doc: &StoredDocumentVersion,
        read_time: Timestamp,
    ) -> Result<ResponseType> {
        if let Some(guard) = &self.guard {
            let mut budget = LookupBudget::single_document();
            match guard
                .check_get(database, &doc.name, Some(doc), &mut budget)
                .await
            {
                Err(GenericDatabaseError::PermissionDenied(_)) => {
                    return Ok(document_remove(target_id, &doc.name, read_time));
                }
                result => result?,
            }
        }
        Ok(document_removed_change(
            target_id,
            self.query.project_base(doc),
        ))
    }

    fn record_matches(&mut self, read_time: Timestamp, matches: &[QueryMatch]) {
        self.last_reset_time = read_time;
        self.doctargets_by_name.clear();
        for m in matches {
            self.doctargets_by_name.insert(
                m.version.name.clone(),
                DocumentTarget {
                    name: m.version.name.clone(),
                    last_read_time: read_time,
                },
            );
        }
    }

    fn build_reset_messages(&self, target_id: i32, matches: &[QueryMatch]) -> Vec<ResponseType> {
        let mut msgs = Vec::with_capacity(1 + matches.len());
        msgs.push(target_reset(target_id));
        for m in matches {
            msgs.push(document_change(target_id, self.query.project(m)));
        }
        msgs
    }

    fn apply_reset(
        &mut self,
        target_id: i32,
        read_time: Timestamp,
        matches: &[QueryMatch],
    ) -> (Timestamp, Vec<ResponseType>) {
        let msgs = self.build_reset_messages(target_id, matches);
        self.record_matches(read_time, matches);
        (read_time, msgs)
    }

    async fn reset(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        read_time: Timestamp,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        self.ensure_matching_edition(database)?;
        let (read_time, matches) = self.query.once_at(database, read_time).await?;
        Ok(self.apply_reset(target_id, read_time, &matches))
    }

    fn is_recoverable_historical_resume_error(err: &GenericDatabaseError) -> bool {
        !matches!(err, GenericDatabaseError::Aborted(_))
    }

    fn handle_historical_resume_error(
        &mut self,
        target_id: i32,
        read_time: Timestamp,
        current_matches: &[QueryMatch],
        err: GenericDatabaseError,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        // If historical evaluation fails (e.g. a deleted/mutated doc held an invalid
        // zero-magnitude Cosine vector at `prev_time`), fall back to RESET rather than killing
        // the stream after ADD; fatal Aborted errors still propagate without mutating state.
        if Self::is_recoverable_historical_resume_error(&err) {
            debug!(
                ?err,
                "historical query resume failed; falling back to RESET"
            );
            return Ok(self.apply_reset(target_id, read_time, current_matches));
        }
        Err(err)
    }

    async fn resume(
        &mut self,
        target_id: i32,
        database: &FirestoreDatabase,
        prev_time: Timestamp,
    ) -> Result<(Timestamp, Vec<ResponseType>)> {
        self.ensure_matching_edition(database)?;
        let read_time = Timestamp::now();
        let (_, current_matches) = self.query.once_at(database, read_time).await?;
        if self.query.has_limit_or_offset() {
            // Cloud unconditionally emits TargetChange(RESET) for limit/offset queries on resume
            // (even on zero changes or non-evicting additions), skipping historical evaluation.
            return Ok(self.apply_reset(target_id, read_time, &current_matches));
        }

        let prev_matches = match self.query.once_at(database, prev_time).await {
            Ok((_, matches)) => matches,
            Err(err) => {
                return self.handle_historical_resume_error(
                    target_id,
                    read_time,
                    &current_matches,
                    err,
                );
            }
        };

        let current_names: HashSet<&DocumentRef> =
            current_matches.iter().map(|m| &m.version.name).collect();
        let prev_names: HashSet<&DocumentRef> =
            prev_matches.iter().map(|m| &m.version.name).collect();

        let mut msgs = Vec::new();
        let mut emitted_doc_changes = 0usize;

        for m in &current_matches {
            if !prev_names.contains(&m.version.name) || m.version.update_time > prev_time {
                msgs.push(document_change(target_id, self.query.project(m)));
                emitted_doc_changes += 1;
            }
        }

        let mut any_deleted = false;
        if database.enterprise_edition() {
            for p in &prev_matches {
                if current_names.contains(&p.version.name) {
                    continue;
                }
                if let Some(existing_doc) = database
                    .get_doc(&p.version.name, ReadConsistency::ReadTime(read_time))
                    .await?
                {
                    // Enterprise signals filter exits on existing docs via
                    // DocumentChange(removed_target_ids) rather than DocumentRemove.
                    msgs.push(
                        self.left_query(target_id, database, &existing_doc, read_time)
                            .await?,
                    );
                    emitted_doc_changes += 1;
                } else {
                    any_deleted = true;
                }
            }
        }

        // Standard always emits ExistenceFilter (relying on SDK count reconciliation); Enterprise
        // emits it on deletions or zero-change resumes.
        if !database.enterprise_edition() || any_deleted || emitted_doc_changes == 0 {
            msgs.push(ResponseType::Filter(ExistenceFilter {
                target_id,
                count: i32::try_from(current_matches.len()).unwrap_or(i32::MAX),
                unchanged_names: None,
            }));
        }

        // Record matches only after all fallible reads succeed so errors never leave
        // `QueryTarget` partially mutated.
        self.record_matches(read_time, &current_matches);

        Ok((read_time, msgs))
    }
}

fn show_response_type(rt: &ResponseType) -> &'static str {
    match rt {
        ResponseType::TargetChange(_) => "TargetChange",
        ResponseType::DocumentChange(_) => "DocumentChange",
        ResponseType::DocumentDelete(_) => "DocumentDelete",
        ResponseType::DocumentRemove(_) => "DocumentRemove",
        ResponseType::Filter(_) => "Filter",
    }
}

#[cfg(test)]
mod tests;
