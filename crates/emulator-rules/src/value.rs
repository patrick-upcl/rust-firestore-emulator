use std::{collections::BTreeMap, sync::Arc};

use time::{Duration, OffsetDateTime};

/// A value of the rules language.
#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(Arc<str>),
    Bytes(Arc<[u8]>),
    Timestamp(OffsetDateTime),
    Duration(Duration),
    LatLng {
        latitude:  f64,
        longitude: f64,
    },
    /// Also the representation of a Firestore reference field.
    Path(Path),
    List(Arc<[Value]>),
    Map(Map),
    Set(Set),
    MapDiff(MapDiff),
    /// Something a query leaves open. Every use that is not provable from the query is an error.
    Undetermined(Undetermined),
}

impl Value {
    pub fn list(items: impl IntoIterator<Item = Value>) -> Self {
        Self::List(items.into_iter().collect())
    }

    pub fn map<K: Into<Arc<str>>>(entries: impl IntoIterator<Item = (K, Value)>) -> Self {
        Self::Map(entries.into_iter().collect())
    }

    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::String(_) => "string",
            Self::Bytes(_) => "bytes",
            Self::Timestamp(_) => "timestamp",
            Self::Duration(_) => "duration",
            Self::LatLng { .. } => "latlng",
            Self::Path(_) => "path",
            Self::List(_) => "list",
            Self::Map(_) => "map",
            Self::Set(_) => "set",
            Self::MapDiff(_) => "map_diff",
            Self::Undetermined(_) => "value that the query does not determine",
        }
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.into())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value.into())
    }
}

impl From<OffsetDateTime> for Value {
    fn from(value: OffsetDateTime) -> Self {
        Self::Timestamp(value)
    }
}

/// A map with string keys, iterated in key order.
#[derive(Clone, Debug, Default)]
pub struct Map {
    pub(crate) entries: Arc<BTreeMap<Arc<str>, Value>>,
    /// `true` when entries other than the listed ones may exist (documents in a query).
    pub(crate) open:    bool,
}

impl Map {
    pub(crate) fn open(entries: BTreeMap<Arc<str>, Value>) -> Self {
        Self {
            entries: Arc::new(entries),
            open:    true,
        }
    }
}

impl<K: Into<Arc<str>>> FromIterator<(K, Value)> for Map {
    fn from_iter<T: IntoIterator<Item = (K, Value)>>(iter: T) -> Self {
        Self {
            entries: Arc::new(iter.into_iter().map(|(k, v)| (k.into(), v)).collect()),
            open:    false,
        }
    }
}

/// A path such as `/databases/(default)/documents/cities/SF`.
#[derive(Clone, Debug)]
pub struct Path {
    pub(crate) segments: Arc<[Arc<str>]>,
    /// Name to segment index, filled by `bind()`.
    pub(crate) names:    Arc<BTreeMap<Arc<str>, usize>>,
}

impl Path {
    pub fn new<S: Into<Arc<str>>>(segments: impl IntoIterator<Item = S>) -> Self {
        Self {
            segments: segments.into_iter().map(Into::into).collect(),
            names:    Arc::default(),
        }
    }

    pub fn segments(&self) -> &[Arc<str>] {
        &self.segments
    }
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.segments.iter().try_for_each(|s| write!(f, "/{s}"))
    }
}

/// Unique values, only created by the rules language itself.
#[derive(Clone, Debug)]
pub struct Set(pub(crate) Arc<[Value]>);

/// The result of `map.diff(other)`, only created by the rules language itself.
#[derive(Clone, Debug)]
pub struct MapDiff {
    pub(crate) new: Map,
    pub(crate) old: Map,
}

/// What a query proves about a value.
#[derive(Clone, Debug, Default)]
pub struct Undetermined {
    /// The value is at least (`>=`, or `>` when `false`) this.
    pub(crate) lower:    Option<(Arc<Value>, bool)>,
    /// The value is at most (`<=`, or `<` when `false`) this.
    pub(crate) upper:    Option<(Arc<Value>, bool)>,
    /// The value is a list with at least these elements.
    pub(crate) contains: Vec<Value>,
}
