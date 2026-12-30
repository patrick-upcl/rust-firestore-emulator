//! Firebase Security Rules: decides what a [`Caller`] may do. Without loaded rules, and for
//! [`Caller::Owner`], nothing here runs.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, PoisonError},
};

pub use emulator_rules::{Caller, LoadError, LookupBudget};
use emulator_rules::{
    Filter as Fact, FilterOp, Lookup, LookupResult, Method, Outcome, Path, Request, RequestPath,
    Ruleset, Service, Undetermined, Value, document, query_resource,
};
use googleapis::{
    FieldMap,
    google::{
        firestore::v1::{
            self, Document, DocumentMask, Precondition, StructuredQuery, Write, WriteResult,
            structured_aggregation_query::Aggregation, value::ValueType, write,
        },
        protobuf::Timestamp,
        rpc,
    },
};
use time::OffsetDateTime;

use crate::{
    FirestoreDatabase, FirestoreProject, GenericDatabaseError,
    document::StoredDocumentVersion,
    error::Result,
    field_path::FieldReference,
    query::{CompositeOperator, FieldFilter, FieldOperator, Filter, Query, UnaryOperator},
    read_consistency::ReadConsistency,
    reference::{CollectionRef, DocumentRef, Ref, RootRef, generate_auto_id},
    transaction::TransactionId,
};

/// The most cases of one query that are judged one by one, as many as a query can have on Cloud
/// Firestore Standard Edition.
const MAX_QUERY_CASES: usize = 30;

#[derive(Debug, Default)]
pub(crate) struct LoadedRules {
    default:    Option<Arc<Ruleset>>,
    by_project: HashMap<String, Arc<Ruleset>>,
}

impl FirestoreProject {
    /// Replaces the rules for the databases of one Google Cloud project.
    pub fn load_rules(
        &self,
        project_id: &str,
        source: &str,
    ) -> std::result::Result<(), Box<LoadError>> {
        let ruleset = Arc::new(Ruleset::parse(Service::Firestore, source)?);
        let mut rules = self.rules.write().unwrap_or_else(PoisonError::into_inner);
        rules.by_project.insert(project_id.to_owned(), ruleset);
        Ok(())
    }

    /// Sets the rules for every project that has none of its own.
    pub fn load_default_rules(&self, source: &str) -> std::result::Result<(), Box<LoadError>> {
        let ruleset = Arc::new(Ruleset::parse(Service::Firestore, source)?);
        let mut rules = self.rules.write().unwrap_or_else(PoisonError::into_inner);
        rules.default = Some(ruleset);
        Ok(())
    }

    /// Returns the rules that apply to a caller, `None` when it has full access.
    pub(crate) fn guard(&self, caller: &Caller, root: &RootRef) -> Result<Option<Guard>> {
        let rules = self.rules.read().unwrap_or_else(PoisonError::into_inner);
        let ruleset = rules
            .by_project
            .get(&*root.project_id)
            .or(rules.default.as_ref());
        match (ruleset, caller) {
            (None, _) | (_, Caller::Owner) => Ok(None),
            (Some(ruleset), Caller::Client { auth, .. }) => Ok(Some(Guard {
                ruleset: Arc::clone(ruleset),
                auth:    auth.clone(),
            })),
            (Some(_), Caller::Unknown) => Err(GenericDatabaseError::Unauthenticated(
                "the authorization is neither 'Bearer owner' nor a Firebase ID token".to_owned(),
            )),
        }
    }

    /// Fails when rules apply and the credentials of the caller cannot be read.
    pub fn check_credentials(&self, caller: &Caller, root: &RootRef) -> Result<()> {
        self.guard(caller, root).map(drop)
    }

    /// Fails for clients: rules do not cover the operation.
    pub fn require_owner(&self, caller: &Caller, root: &RootRef, operation: &str) -> Result<()> {
        match self.guard(caller, root)? {
            None => Ok(()),
            Some(_) => Err(owner_only(operation)),
        }
    }

    /// Opens a database for a caller. The entry point for every transport.
    pub async fn access(&'static self, caller: &Caller, root: &RootRef) -> Result<Access> {
        let guard = self.guard(caller, root)?;
        Ok(Access {
            database: self.database(root).await,
            guard,
        })
    }
}

/// A database as one caller may use it.
#[derive(Debug)]
pub struct Access {
    database: Arc<FirestoreDatabase>,
    guard:    Option<Guard>,
}

impl Access {
    pub fn name(&self) -> &RootRef {
        &self.database.name
    }

    pub fn enterprise_edition(&self) -> bool {
        self.database.enterprise_edition()
    }

    /// The database itself, for everything that rules do not cover. Refuses clients.
    pub fn owner(&self, operation: &str) -> Result<&Arc<FirestoreDatabase>> {
        match &self.guard {
            None => Ok(&self.database),
            Some(_) => Err(owner_only(operation)),
        }
    }

    /// Client SDKs run transactions without an id, by preconditions. An id would let a client hold
    /// locks, or end the transaction of someone else.
    fn check_consistency(&self, consistency: ReadConsistency) -> Result<()> {
        match consistency {
            ReadConsistency::Default | ReadConsistency::ReadTime(_) => Ok(()),
            ReadConsistency::Transaction(_) => self.owner("a transaction id").map(drop),
        }
    }

    pub async fn get_read_time(&self, consistency: ReadConsistency) -> Result<Timestamp> {
        self.check_consistency(consistency)?;
        self.database.get_read_time(consistency).await
    }

    /// Use one `budget` for all documents of a request.
    pub async fn get_doc(
        &self,
        name: &DocumentRef,
        consistency: ReadConsistency,
        budget: &mut LookupBudget,
    ) -> Result<Option<Arc<StoredDocumentVersion>>> {
        self.check_consistency(consistency)?;
        let doc = self.database.get_doc(name, consistency).await?;
        if let Some(guard) = &self.guard {
            guard
                .check_get(&self.database, name, doc.as_deref(), budget)
                .await?;
        }
        Ok(doc)
    }

    pub async fn run_query(&self, query: &mut Query) -> Result<(Timestamp, Vec<Document>)> {
        self.check_consistency(query.consistency())?;
        if let Some(guard) = &self.guard {
            guard.check_query(&self.database, query).await?;
        }
        self.database.run_query(query).await
    }

    pub async fn run_aggregation_query(
        &self,
        parent: Ref,
        query: StructuredQuery,
        aggregations: Vec<Aggregation>,
        consistency: ReadConsistency,
    ) -> Result<(Timestamp, HashMap<String, v1::Value>)> {
        self.check_consistency(consistency)?;
        if let Some(guard) = &self.guard {
            let query = Query::from_structured(
                parent.clone(),
                query.clone(),
                consistency,
                self.enterprise_edition(),
            )?;
            guard.check_query(&self.database, &query).await?;
        }
        self.database
            .run_aggregation_query(parent, query, aggregations, consistency)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn list_docs(
        &self,
        parent: Ref,
        collection_id: String,
        page_size: i32,
        page_token: String,
        order_by: String,
        mask: Option<DocumentMask>,
        show_missing: bool,
        consistency: ReadConsistency,
    ) -> Result<(Vec<Document>, String)> {
        self.check_consistency(consistency)?;
        if let Some(guard) = &self.guard {
            let path = collection_path(&parent, &collection_id, false)?;
            let limit = usize::try_from(page_size).ok().filter(|&size| size > 0);
            let query = query_variable(limit, 0, !order_by.is_empty());
            guard
                .check_list(&self.database, &[path], &[vec![]], &query)
                .await?;
        }
        self.database
            .list_docs(
                parent,
                collection_id,
                page_size,
                page_token,
                order_by,
                mask,
                show_missing,
                consistency,
            )
            .await
    }

    pub async fn commit(
        &self,
        writes: Vec<Write>,
        transaction: Option<TransactionId>,
    ) -> Result<(Timestamp, Vec<WriteResult>)> {
        let Some(guard) = &self.guard else {
            return self.database.commit(writes, transaction).await;
        };
        if transaction.is_some() {
            return Err(owner_only("a transaction id"));
        }
        self.database
            .commit_non_transactional(writes, Some(guard))
            .await
    }

    /// Rules judge each write on its own.
    pub async fn batch_write(
        &self,
        writes: Vec<Write>,
    ) -> Result<(Vec<WriteResult>, Vec<rpc::Status>)> {
        self.database
            .batch_write_as(writes, self.guard.as_ref())
            .await
    }

    pub async fn create_doc(
        &self,
        parent: &CollectionRef,
        document_id: &str,
        fields: FieldMap,
        mask: Option<DocumentMask>,
    ) -> Result<Document> {
        let document = self
            .database
            .create_doc_with_id_gen(
                parent,
                document_id,
                fields,
                mask,
                self.guard.as_ref(),
                generate_auto_id,
            )
            .await?;
        Ok(self.without_secrets(document).await)
    }

    pub async fn update_doc(
        &self,
        name: &DocumentRef,
        fields: FieldMap,
        update_mask: Option<DocumentMask>,
        current_document: Option<Precondition>,
        mask: Option<DocumentMask>,
    ) -> Result<Document> {
        let document = self
            .database
            .update_doc_as(
                name,
                fields,
                update_mask,
                current_document,
                mask,
                self.guard.as_ref(),
            )
            .await?;
        Ok(self.without_secrets(document).await)
    }

    /// Whoever may write a document may not always read it, so its fields are only returned to a
    /// client that could `get` them.
    async fn without_secrets(&self, mut document: Document) -> Document {
        if self.guard.is_some() {
            let written = document.update_time.unwrap_or_else(Timestamp::now);
            let may_read = match document.name.parse() {
                Ok(name) => {
                    let mut budget = LookupBudget::single_document();
                    self.get_doc(&name, ReadConsistency::ReadTime(written), &mut budget)
                        .await
                        .is_ok()
                }
                Err(_) => false,
            };
            if !may_read {
                document.fields = FieldMap::default();
            }
        }
        document
    }

    pub async fn delete_doc(
        &self,
        name: &DocumentRef,
        current_document: Option<Precondition>,
    ) -> Result<()> {
        let write = Write {
            operation: Some(write::Operation::Delete(name.to_string())),
            current_document,
            ..Default::default()
        };
        self.database
            .write_with_version(write, self.guard.as_ref())
            .await
            .map(drop)
    }
}

/// What one write of a commit does.
#[derive(Debug)]
pub(crate) struct Change {
    pub(crate) name:      DocumentRef,
    /// The document as this write finds it, after the writes before it.
    pub(crate) before:    Option<Arc<StoredDocumentVersion>>,
    pub(crate) after:     Option<Arc<StoredDocumentVersion>>,
    /// Only checks a precondition.
    pub(crate) is_verify: bool,
}

/// Reads a document from before (`false`) or after (`true`) a commit. `None` when it cannot be
/// read without waiting.
type ReadNow<'a> = dyn Fn(&DocumentRef, bool) -> Option<Option<Arc<StoredDocumentVersion>>> + 'a;

/// The rules that apply to a client.
#[derive(Clone, Debug)]
pub(crate) struct Guard {
    ruleset: Arc<Ruleset>,
    /// The `request.auth` variable.
    auth:    Value,
}

impl Guard {
    /// Fails unless the rules allow to read this version of a document, or to learn that it does
    /// not exist.
    pub(crate) async fn check_get(
        &self,
        database: &FirestoreDatabase,
        name: &DocumentRef,
        doc: Option<&StoredDocumentVersion>,
        budget: &mut LookupBudget,
    ) -> Result<()> {
        let path = resource_path(&name.to_string());
        let resource = match doc {
            Some(doc) => document(&path, fields(&doc.fields)?),
            None => Value::Null,
        };
        let request = Request {
            method: Method::Get,
            path: RequestPath::exact(&path),
            auth: self.auth.clone(),
            time: OffsetDateTime::now_utc(),
            resource,
            new_resource: Value::Null,
            query: Value::Null,
        };
        self.decide(database, &request, budget).await
    }

    /// Fails unless the rules allow every write of a commit. Returns `false` when `read` could not
    /// answer, so that nothing is decided.
    ///
    /// A `verify` counts as `get`. Client SDKs send it in a transaction for documents that they
    /// read but do not write, and its result tells whether the document changed.
    pub(crate) fn check_writes(
        &self,
        root: &RootRef,
        commit_time: Timestamp,
        changes: &[Change],
        read: &ReadNow<'_>,
    ) -> Result<bool> {
        let time = OffsetDateTime::try_from(commit_time)
            .map_err(|err| GenericDatabaseError::internal(err.to_string()))?;
        let mut budget = LookupBudget::multi_document();
        let mut documents = Documents::default();
        for change in changes {
            let path = resource_path(&change.name.to_string());
            let resource = |doc: &Option<Arc<StoredDocumentVersion>>| match doc {
                Some(doc) => Ok(document(&path, fields(&doc.fields)?)),
                None => Ok::<_, GenericDatabaseError>(Value::Null),
            };
            let (method, new_resource) = match (&change.before, &change.after) {
                _ if change.is_verify => (Method::Get, Value::Null),
                (_, None) => (Method::Delete, Value::Null),
                (None, after) => (Method::Create, resource(after)?),
                (Some(_), after) => (Method::Update, resource(after)?),
            };
            let request = Request {
                method,
                path: RequestPath::exact(&path),
                auth: self.auth.clone(),
                time,
                resource: resource(&change.before)?,
                new_resource,
                query: Value::Null,
            };
            while let Some((lookup, name)) =
                self.evaluate(root, &request, &documents, &mut budget)?
            {
                let Some(document) = read(&name, lookup.after) else {
                    return Ok(false);
                };
                add_document(&mut documents, lookup, document.as_deref())?;
            }
        }
        Ok(true)
    }

    /// Fails unless the rules allow every document that the query could return.
    pub(crate) async fn check_query(
        &self,
        database: &FirestoreDatabase,
        query: &Query,
    ) -> Result<()> {
        let paths = query
            .from()
            .iter()
            .map(|from| collection_path(query.parent(), &from.collection_id, from.all_descendants))
            .collect::<Result<Vec<_>>>()?;
        let cases = query.filter().map_or_else(nothing_known, cases);
        let variable = query_variable(query.limit(), query.offset(), !query.order_by().is_empty());
        self.check_list(database, &paths, &cases, &variable).await
    }

    async fn check_list(
        &self,
        database: &FirestoreDatabase,
        paths: &[RequestPath],
        cases: &[Vec<Fact>],
        query: &Value,
    ) -> Result<()> {
        if paths.is_empty() || cases.is_empty() {
            return Err(denied("the query names no collection."));
        }
        let mut budget = LookupBudget::single_document();
        for path in paths {
            for facts in cases {
                let request = Request {
                    method: Method::List,
                    path: path.clone(),
                    auth: self.auth.clone(),
                    time: OffsetDateTime::now_utc(),
                    resource: query_resource(facts),
                    new_resource: Value::Null,
                    query: query.clone(),
                };
                self.decide(database, &request, &mut budget).await?;
            }
        }
        Ok(())
    }

    async fn decide(
        &self,
        database: &FirestoreDatabase,
        request: &Request,
        budget: &mut LookupBudget,
    ) -> Result<()> {
        let mut documents = Documents::default();
        while let Some((lookup, name)) =
            self.evaluate(&database.name, request, &documents, budget)?
        {
            // Reading at a time takes no locks.
            let now = ReadConsistency::ReadTime(Timestamp::now());
            let document = database.get_doc(&name, now).await?;
            add_document(&mut documents, lookup, document.as_deref())?;
        }
        Ok(())
    }

    /// Fails unless the rules allow the request, or returns a document that they need first.
    fn evaluate(
        &self,
        root: &RootRef,
        request: &Request,
        documents: &Documents,
        budget: &mut LookupBudget,
    ) -> Result<Option<(Lookup, DocumentRef)>> {
        let loaded = |lookup: &Lookup| {
            let document = documents.get(lookup).cloned();
            document.unwrap_or(LookupResult::Pending)
        };
        match self.ruleset.evaluate(request, &loaded, budget) {
            Outcome::Decided(decision) if decision.allowed => Ok(None),
            Outcome::Decided(decision) => Err(denied(&decision.reason)),
            Outcome::NeedsDocument(lookup) => {
                let name = lookup_name(&lookup, root)?;
                Ok(Some((lookup, name)))
            }
        }
    }
}

type Documents = BTreeMap<Lookup, LookupResult>;

fn add_document(
    documents: &mut Documents,
    lookup: Lookup,
    document: Option<&StoredDocumentVersion>,
) -> Result<()> {
    let result = match document {
        Some(document) => LookupResult::Found(fields(&document.fields)?),
        None => LookupResult::Missing,
    };
    documents.insert(lookup, result);
    Ok(())
}

fn denied(reason: &str) -> GenericDatabaseError {
    GenericDatabaseError::PermissionDenied(format!("Missing or insufficient permissions: {reason}"))
}

fn owner_only(operation: &str) -> GenericDatabaseError {
    denied(&format!(
        "clients cannot use {operation}, only 'Authorization: Bearer owner' can."
    ))
}

/// The document that a condition asks for.
fn lookup_name(lookup: &Lookup, root: &RootRef) -> Result<DocumentRef> {
    let path = lookup.segments.join("/");
    let name = format!("projects/{}/{path}", root.project_id).parse::<DocumentRef>();
    name.ok()
        .filter(|name| name.collection_ref.root_ref == *root)
        .ok_or_else(|| denied(&format!("the rules read '/{path}', outside the database.")))
}

/// Paths in rules start at `databases`, resource names with the project.
fn resource_path(name: &str) -> Path {
    Path::new(name.split('/').skip(2))
}

fn collection_path(parent: &Ref, id: &str, all_descendants: bool) -> Result<RequestPath> {
    if id.is_empty() || id.contains('/') {
        return Err(denied("rules decide about one collection id."));
    }
    let parent = parent.to_string();
    Ok(if all_descendants {
        RequestPath::collection_group(&resource_path(&parent), id)
    } else {
        RequestPath::collection(&resource_path(&format!("{parent}/{id}")))
    })
}

/// The `request.query` variable, without what the client did not set.
fn query_variable(limit: Option<usize>, offset: usize, is_ordered: bool) -> Value {
    let int = |value: usize| Value::Int(i64::try_from(value).unwrap_or(i64::MAX));
    let limit = limit.map(|limit| ("limit", int(limit)));
    let offset = (offset > 0).then(|| ("offset", int(offset)));
    // The documentation does not say what the value looks like, so that every use of it denies.
    let order_by = is_ordered.then(|| ("orderBy", Value::Undetermined(Undetermined::default())));
    Value::map([limit, offset, order_by].into_iter().flatten())
}

fn nothing_known() -> Vec<Vec<Fact>> {
    vec![vec![]]
}

/// Splits a filter into cases. Every matching document belongs to a case, and all facts of a case
/// hold for its documents.
fn cases(filter: &Filter) -> Vec<Vec<Fact>> {
    let cases = match filter {
        Filter::Composite(composite) => {
            let parts = composite.filters.iter().map(cases);
            match composite.op {
                CompositeOperator::Or => parts.flatten().take(MAX_QUERY_CASES + 1).collect(),
                CompositeOperator::And => parts.fold(nothing_known(), |known, part| {
                    if known.len() * part.len() > MAX_QUERY_CASES {
                        return known;
                    }
                    let both = known
                        .iter()
                        .flat_map(|left| part.iter().map(|right| [&left[..], &right[..]].concat()));
                    both.collect()
                }),
            }
        }
        Filter::Field(filter) => field_cases(filter),
        Filter::Unary(filter) => match (&filter.field, filter.op) {
            (FieldReference::FieldPath(field), UnaryOperator::IsNull) => vec![vec![Fact {
                field: field.segments().to_vec(),
                op:    FilterOp::Equal,
                value: Value::Null,
            }]],
            _ => nothing_known(),
        },
    };
    // shortcut: with too many cases the filter proves nothing, which may deny a query of Enterprise
    // Edition that Cloud allows. Raise the limit when that comes up.
    if cases.is_empty() || cases.len() > MAX_QUERY_CASES {
        return nothing_known();
    }
    cases
}

fn field_cases(filter: &FieldFilter) -> Vec<Vec<Fact>> {
    let FieldReference::FieldPath(field) = &filter.field else {
        return nothing_known();
    };
    let fact = |op, operand: &v1::Value| match value(operand) {
        Ok(value) if !operand.is_nan() => vec![Fact {
            field: field.segments().to_vec(),
            op,
            value,
        }],
        _ => vec![],
    };
    let any_of = |op| {
        let operands = filter.value.as_array().unwrap_or_default().iter();
        operands
            .take(MAX_QUERY_CASES + 1)
            .map(|operand| fact(op, operand))
            .collect()
    };
    match filter.op {
        FieldOperator::Equal => vec![fact(FilterOp::Equal, &filter.value)],
        FieldOperator::LessThan => vec![fact(FilterOp::LessThan, &filter.value)],
        FieldOperator::LessThanOrEqual => vec![fact(FilterOp::LessThanOrEqual, &filter.value)],
        FieldOperator::GreaterThan => vec![fact(FilterOp::GreaterThan, &filter.value)],
        FieldOperator::GreaterThanOrEqual => {
            vec![fact(FilterOp::GreaterThanOrEqual, &filter.value)]
        }
        FieldOperator::ArrayContains => vec![fact(FilterOp::ArrayContains, &filter.value)],
        FieldOperator::In => any_of(FilterOp::Equal),
        FieldOperator::ArrayContainsAny => any_of(FilterOp::ArrayContains),
        FieldOperator::NotEqual | FieldOperator::NotIn => nothing_known(),
    }
}

/// The fields of a document as a [`Value::Map`].
pub fn fields(fields: &FieldMap) -> Result<Value> {
    let entries: Result<Vec<_>> = fields
        .iter()
        .map(|(name, field)| Ok((name.to_string(), value(field)?)))
        .collect();
    entries.map(Value::map)
}

fn value(value: &v1::Value) -> Result<Value> {
    let list = |items: &[v1::Value]| -> Result<_> {
        let items: Result<Vec<_>> = items.iter().map(self::value).collect();
        items.map(Value::list)
    };
    Ok(match &value.value_type {
        None | Some(ValueType::NullValue(_)) => Value::Null,
        Some(ValueType::BooleanValue(value)) => Value::Bool(*value),
        Some(ValueType::IntegerValue(value)) => Value::Int(*value),
        Some(ValueType::DoubleValue(value)) => Value::Float(*value),
        Some(ValueType::TimestampValue(value)) => Value::Timestamp(
            OffsetDateTime::try_from(*value)
                .map_err(|err| GenericDatabaseError::internal(err.to_string()))?,
        ),
        Some(ValueType::StringValue(value)) => value.as_str().into(),
        Some(ValueType::BytesValue(value)) => Value::Bytes(value.as_ref().into()),
        Some(ValueType::ReferenceValue(name)) => Value::Path(resource_path(name)),
        Some(ValueType::GeoPointValue(value)) => Value::LatLng {
            latitude:  value.latitude,
            longitude: value.longitude,
        },
        Some(ValueType::ArrayValue(array)) => list(&array.values)?,
        Some(ValueType::MapValue(map)) => match (map.as_fields(), map.as_vector_arc()) {
            (Some(map), _) => fields(map)?,
            (None, vector) => Value::map([
                ("__type__", "__vector__".into()),
                (
                    "value",
                    Value::list(vector.into_iter().flat_map(|v| v.iter().map(|&n| n.into()))),
                ),
            ]),
        },
        Some(
            ValueType::FieldReferenceValue(_)
            | ValueType::VariableReferenceValue(_)
            | ValueType::FunctionValue(_)
            | ValueType::PipelineValue(_),
        ) => {
            return Err(GenericDatabaseError::internal(
                "a document holds a value that cannot be stored",
            ));
        }
    })
}
