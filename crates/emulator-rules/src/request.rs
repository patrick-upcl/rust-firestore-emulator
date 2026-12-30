use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use time::OffsetDateTime;

use crate::{
    Path, Value,
    value::{Map, Undetermined},
};

/// The operation a request performs. `read` and `write` only exist in rules text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    List,
    Create,
    Update,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::List => "list",
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

/// Everything a condition can see about one operation.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    pub path: RequestPath,
    /// `Null` when signed out, otherwise see [`auth`].
    pub auth: Value,
    /// For a Firestore write this must be the commit time that server timestamps get.
    pub time: OffsetDateTime,
    /// The `resource` variable: the stored document or file, `Null` when there is none. See
    /// [`document`] and [`query_resource`].
    pub resource: Value,
    /// The `request.resource` variable: the state after a write, `Null` for reads and deletes.
    pub new_resource: Value,
    /// `request.query` (Firestore) or `request.params` (Storage). Leave out what the client did
    /// not set.
    pub query: Value,
}

/// Builds `request.auth` from the user id and the token claims.
pub fn auth(uid: &str, token: Value) -> Value {
    Value::map([("uid", uid.into()), ("token", token)])
}

/// Builds a Firestore `resource` value from a document's path and fields.
pub fn document(path: &Path, data: Value) -> Value {
    let id = path.segments.last().cloned().unwrap_or_else(|| "".into());
    Value::map([
        ("__name__", Value::Path(path.clone())),
        ("data", data),
        ("id", Value::String(id)),
    ])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Segment {
    Known(Arc<str>),
    /// Exactly one segment, of any value.
    AnyOne,
    /// Zero or more segments, of any value.
    AnyDepth,
}

/// The path of an operation, or for a query the shape of all paths it could return.
#[derive(Clone, Debug)]
pub struct RequestPath(pub(crate) Vec<Segment>);

impl RequestPath {
    /// One document, file, or Storage prefix.
    pub fn exact(path: &Path) -> Self {
        Self(path.segments.iter().cloned().map(Segment::Known).collect())
    }

    /// The documents directly in one collection, given the collection's path.
    pub fn collection(collection: &Path) -> Self {
        let mut path = Self::exact(collection);
        path.0.push(Segment::AnyOne);
        path
    }

    /// The documents in every collection called `id` at any depth below `parent`.
    pub fn collection_group(parent: &Path, id: &str) -> Self {
        let mut path = Self::exact(parent);
        path.0.extend([
            Segment::AnyDepth,
            Segment::Known(id.into()),
            Segment::AnyOne,
        ]);
        path
    }
}

/// How a query filter compares a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterOp {
    Equal,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
    ArrayContains,
}

/// One filter that every document in the query's result satisfies.
///
/// Leave out filters with other operators. Turn `in`, `array-contains-any` and `or` into a
/// disjunction, and evaluate the rules once for each branch.
#[derive(Clone, Debug)]
pub struct Filter {
    /// The field path, one item per segment.
    pub field: Vec<String>,
    pub op:    FilterOp,
    pub value: Value,
}

/// Builds the `resource` of a Firestore `list` request, of which only the filtered fields are
/// known.
pub fn query_resource(filters: &[Filter]) -> Value {
    #[derive(Default)]
    struct Node {
        equal:    Option<Value>,
        bounds:   Undetermined,
        children: BTreeMap<Arc<str>, Node>,
    }

    fn build(node: Node) -> Value {
        if let Some(value) = node.equal {
            value
        } else if node.children.is_empty() {
            Value::Undetermined(node.bounds)
        } else {
            open_map(node.children)
        }
    }

    fn open_map(children: BTreeMap<Arc<str>, Node>) -> Value {
        let entries = children.into_iter().map(|(k, n)| (k, build(n))).collect();
        Value::Map(Map::open(entries))
    }

    let mut root = Node::default();
    for Filter { field, op, value } in filters {
        let node = field.iter().fold(&mut root, |node, name| {
            node.children.entry(name.as_str().into()).or_default()
        });
        let bound = |inclusive| Some((Arc::new(value.clone()), inclusive));
        // With several bounds on one side the last is as true as the others.
        match op {
            FilterOp::Equal => node.equal = Some(equal_to(value)),
            FilterOp::LessThan => node.bounds.upper = bound(false),
            FilterOp::LessThanOrEqual => node.bounds.upper = bound(true),
            FilterOp::GreaterThan => node.bounds.lower = bound(false),
            FilterOp::GreaterThanOrEqual => node.bounds.lower = bound(true),
            FilterOp::ArrayContains => node.bounds.contains.push(equal_to(value)),
        }
    }
    let data = open_map(root.children);
    Value::Map(Map::open(BTreeMap::from([("data".into(), data)])))
}

/// What is known about a stored value that a query found equal to `value`: `1` also finds `1.0`,
/// so of a number only its magnitude is known.
fn equal_to(value: &Value) -> Value {
    match value {
        Value::Int(_) | Value::Float(_) => {
            let bound = Some((Arc::new(value.clone()), true));
            Value::Undetermined(Undetermined {
                lower:    bound.clone(),
                upper:    bound,
                contains: Vec::new(),
            })
        }
        Value::List(items) => Value::List(items.iter().map(equal_to).collect()),
        Value::Map(map) => Value::Map(Map {
            entries: Arc::new(
                map.entries
                    .iter()
                    .map(|(k, v)| (k.clone(), equal_to(v)))
                    .collect(),
            ),
            open:    map.open,
        }),
        other => other.clone(),
    }
}

/// A document that a condition reads with `get()`, `exists()`, `getAfter()` or `existsAfter()`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Lookup {
    /// Full resource name segments: `databases`, database id, `documents`, then the document.
    pub segments: Arc<[Arc<str>]>,
    /// `true` for the state after the current commit.
    pub after:    bool,
}

/// The answer to a [`Lookup`].
#[derive(Clone, Debug)]
pub enum LookupResult {
    /// The document's fields, as a [`Value::Map`].
    Found(Value),
    Missing,
    /// Not loaded yet: evaluation stops with [`crate::Outcome::NeedsDocument`].
    Pending,
}

/// Gives conditions access to other documents. Must not block; answer
/// [`LookupResult::Pending`] instead.
pub trait Documents {
    fn lookup(&self, lookup: &Lookup) -> LookupResult;
}

impl<F: Fn(&Lookup) -> LookupResult> Documents for F {
    fn lookup(&self, lookup: &Lookup) -> LookupResult {
        self(lookup)
    }
}

/// Counts distinct documents read during one client request.
///
/// Limits: <https://firebase.google.com/docs/firestore/security/rules-structure#security_rule_limits>
#[derive(Clone, Debug)]
pub struct LookupBudget {
    per_operation: usize,
    per_request: usize,
    seen: BTreeSet<Lookup>,
}

impl LookupBudget {
    /// A single-document request or a query.
    pub fn single_document() -> Self {
        Self::new(10, 10)
    }

    /// A multi-document read, a transaction, or a batched write. Use one budget for all its
    /// operations.
    pub fn multi_document() -> Self {
        Self::new(10, 20)
    }

    /// A Cloud Storage request.
    pub fn storage() -> Self {
        Self::new(2, 2)
    }

    fn new(per_operation: usize, per_request: usize) -> Self {
        Self {
            per_operation,
            per_request,
            seen: BTreeSet::new(),
        }
    }

    /// Registers a lookup; `false` when that exceeds a limit.
    pub(crate) fn admit(&mut self, operation: &mut BTreeSet<Lookup>, lookup: &Lookup) -> bool {
        operation.insert(lookup.clone());
        self.seen.insert(lookup.clone());
        operation.len() <= self.per_operation && self.seen.len() <= self.per_request
    }
}
