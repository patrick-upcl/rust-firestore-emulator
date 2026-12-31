//! Reads the Firestore part of a `firebase emulators:export` folder.
//!
//! An export is a `*.overall_export_metadata` file that names `*.export_metadata` files, which name
//! the `output-N` files with the documents. The overall file and the output files are
//! [LevelDB logs]. Every record of an output file is one document, as an App Engine `EntityProto`
//! ([`entity_bytes.proto`]).
//!
//! [LevelDB logs]: https://github.com/google/leveldb/blob/main/doc/log_format.md
//! [`entity_bytes.proto`]: https://github.com/GoogleCloudPlatform/appengine-java-standard/blob/main/protobuf/api/entity_bytes.proto

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader},
    path::{Component, Path, PathBuf},
};

use bytes::Bytes;
use googleapis::{
    FieldMap,
    google::{
        firestore::v1::{Value, value::ValueType},
        protobuf::Timestamp,
        r#type::LatLng,
    },
};
use prost::Message;

use crate::{
    config::DatabaseSettings,
    reference::{DocumentRef, RootRef},
    snapshot::{MAX_FRAME_BYTES, SnapshotError, codec::PreparedDatabase},
};

const BLOCK_LEN: usize = 32 * 1024;
const RECORD_HEADER_LEN: usize = 7;
/// Far above the 20 levels that Firestore allows, and low enough for the stack.
const MAX_DEPTH: usize = 100;
/// The first record of every overall metadata file.
const FORMAT_VERSION: &[u8] = b"3";
const VECTOR_FIELD: &str = "__vector__";

#[derive(Debug, thiserror::Error)]
pub enum FirestoreExportError {
    #[error("{}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
    #[error(transparent)]
    Import(#[from] SnapshotError),
}

/// What is wrong, without the file it is in.
type Result<T, E = String> = std::result::Result<T, E>;

pub(crate) fn read(
    metadata_file: &Path,
    settings: DatabaseSettings,
) -> Result<Vec<PreparedDatabase>, FirestoreExportError> {
    let mut databases = HashMap::new();
    for part in read_overall_metadata(metadata_file)? {
        let kind_file = sibling(metadata_file, &part.path)?;
        let mut count = 0;
        for output in read_kind_metadata(&kind_file)? {
            let output_file = sibling(&kind_file, &output)?;
            for_each_record(&output_file, |record| {
                count += 1;
                read_document(record, settings, &mut databases)
            })?;
        }
        // Finds missing records, which the checksums cannot.
        let expected = part.document_count.unwrap_or(0);
        if count != expected {
            return Err(invalid(
                &kind_file,
                format!("the output files hold {count} documents instead of {expected}"),
            ));
        }
    }
    Ok(databases.into_values().collect())
}

fn invalid(path: &Path, message: impl Into<String>) -> FirestoreExportError {
    FirestoreExportError::Invalid {
        path:    path.to_owned(),
        message: message.into(),
    }
}

fn read_overall_metadata(path: &Path) -> Result<Vec<ExportPart>, FirestoreExportError> {
    let mut version = None;
    let mut parts = Vec::new();
    for_each_record(path, |record| {
        if version.is_none() {
            if record != FORMAT_VERSION {
                return Err("not an export of a known version".to_owned());
            }
            version = Some(record);
            return Ok(());
        }
        let metadata = OverallMetadata::decode(record).map_err(|err| err.to_string())?;
        parts.extend(metadata.parts);
        Ok(())
    })?;
    if version.is_none() {
        return Err(invalid(path, "the file is empty"));
    }
    Ok(parts)
}

fn read_kind_metadata(path: &Path) -> Result<Vec<String>, FirestoreExportError> {
    let bytes = fs::read(path).map_err(|source| FirestoreExportError::Io {
        path: path.to_owned(),
        source,
    })?;
    let metadata =
        KindMetadata::decode(bytes.as_slice()).map_err(|err| invalid(path, err.to_string()))?;
    let outputs = metadata.outputs.into_iter();
    Ok(outputs.flat_map(|outputs| outputs.files).collect())
}

/// Resolves a path that `file` holds, relative to the folder of `file`. On Windows it is written
/// with backslashes.
fn sibling(file: &Path, relative: &str) -> Result<PathBuf, FirestoreExportError> {
    let relative = PathBuf::from(relative.replace('\\', "/"));
    let mut components = relative.components();
    if !components.all(|component| matches!(component, Component::Normal(_))) {
        let message = format!("'{}' is not inside the export", relative.display());
        return Err(invalid(file, message));
    }
    Ok(file.with_file_name(relative))
}

fn for_each_record(
    path: &Path,
    mut handle: impl FnMut(Bytes) -> Result<()>,
) -> Result<(), FirestoreExportError> {
    let file = File::open(path).map_err(|source| FirestoreExportError::Io {
        path: path.to_owned(),
        source,
    })?;
    let mut log = LogReader::new(BufReader::with_capacity(BLOCK_LEN, file));
    loop {
        match log.next_record() {
            Ok(Some(record)) => handle(record).map_err(|message| invalid(path, message))?,
            Ok(None) => return Ok(()),
            Err(source) => {
                return Err(FirestoreExportError::Io {
                    path: path.to_owned(),
                    source,
                });
            }
        }
    }
}

struct LogReader<R> {
    reader:     R,
    /// What is left of the current block.
    block_left: usize,
    offset:     u64,
}

impl<R: BufRead> LogReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            block_left: BLOCK_LEN,
            offset: 0,
        }
    }

    fn next_record(&mut self) -> io::Result<Option<Bytes>> {
        const FULL: u8 = 1;
        const FIRST: u8 = 2;
        const MIDDLE: u8 = 3;
        const LAST: u8 = 4;

        let mut record = Vec::new();
        let mut started = false;
        loop {
            if self.block_left < RECORD_HEADER_LEN {
                let mut trailer = [0; RECORD_HEADER_LEN];
                if !self.reader.fill_buf()?.is_empty() {
                    self.fill(&mut trailer[..self.block_left])?;
                }
                self.block_left = BLOCK_LEN;
            }
            if !started && self.reader.fill_buf()?.is_empty() {
                return Ok(None);
            }
            let start = self.offset;
            let damaged = |what: &str| {
                let message = format!("the file is damaged at byte {start}: {what}");
                io::Error::new(io::ErrorKind::InvalidData, message)
            };

            let mut header = [0; RECORD_HEADER_LEN];
            self.fill(&mut header)?;
            let [c0, c1, c2, c3, l0, l1, kind] = header;
            let len = usize::from(u16::from_le_bytes([l0, l1]));
            if len > self.block_left {
                return Err(damaged("a record is longer than its block"));
            }
            let from = record.len();
            if from + len > MAX_FRAME_BYTES {
                return Err(damaged("a record is too large"));
            }
            record.resize(from + len, 0);
            self.fill(&mut record[from..])?;
            if u32::from_le_bytes([c0, c1, c2, c3]) != masked_crc32c(kind, &record[from..]) {
                return Err(damaged("a checksum does not match"));
            }
            match (kind, started) {
                (FULL, false) | (LAST, true) => return Ok(Some(record.into())),
                (FIRST, false) | (MIDDLE, true) => started = true,
                _ => return Err(damaged("a part of a record is missing")),
            }
        }
    }

    fn fill(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.reader.read_exact(buf).map_err(|err| {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                io::Error::new(err.kind(), "the file ends in the middle of a record")
            } else {
                err
            }
        })?;
        self.block_left -= buf.len();
        self.offset += buf.len() as u64;
        Ok(())
    }
}

/// The checksum of a LevelDB log record: a CRC-32C, rotated and offset.
fn masked_crc32c(kind: u8, data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut bit = 0;
            while bit < 8 {
                // The Castagnoli polynomial, reflected.
                crc = (crc >> 1) ^ (0x82f6_3b78 * (crc & 1));
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    let update = |crc: u32, byte: &u8| (crc >> 8) ^ TABLE[usize::from(crc as u8 ^ byte)];
    let crc = !data.iter().fold(update(!0, &kind), update);
    crc.rotate_right(15).wrapping_add(0xa282_ead8)
}

fn read_document(
    record: Bytes,
    settings: DatabaseSettings,
    databases: &mut HashMap<RootRef, PreparedDatabase>,
) -> Result<()> {
    let entity = Entity::parse(record)?;
    let key = &entity.key;
    let path = key.path.elements.iter();
    let name = document_name(
        &key.app,
        key.name_space.as_deref(),
        key.database_id.as_deref(),
        path.map(|element| (&*element.kind, element.id, element.name.as_deref())),
    )?;
    let doc_ref: DocumentRef = name.parse().map_err(|err| format!("{err}"))?;
    let root = &doc_ref.collection_ref.root_ref;
    let database = databases
        .entry(root.clone())
        .or_insert_with(|| PreparedDatabase::new(root.clone(), settings));
    entity
        .into_fields(0)
        .and_then(|fields| {
            database
                .insert(doc_ref, fields)
                .map_err(|err| err.to_string())
        })
        .map_err(|message| format!("document '{name}': {message}"))
}

fn document_name<'a>(
    app: &str,
    name_space: Option<&str>,
    database_id: Option<&str>,
    path: impl Iterator<Item = (&'a str, Option<i64>, Option<&'a str>)>,
) -> Result<String> {
    use std::fmt::Write;

    if name_space.is_some_and(|name_space| !name_space.is_empty()) {
        return Err("Datastore namespaces are not supported".to_owned());
    }
    // `dev~` for the emulator, and a location such as `s~` or `e~` for Google Cloud.
    let project = app.split_once('~').map_or(app, |(_, project)| project);
    let database = database_id
        .filter(|id| !id.is_empty())
        .unwrap_or("(default)");
    let mut result = format!("projects/{project}/databases/{database}/documents");
    for (kind, id, name) in path {
        let id = match (id, name) {
            (None, Some(name)) => name.to_owned(),
            (Some(id), None) => format!("__id{id}__"),
            _ => return Err(format!("the key '{result}/{kind}' has no single ID")),
        };
        if kind.is_empty() || id.is_empty() || kind.contains('/') || id.contains('/') {
            return Err(format!("the key '{result}/{kind}/{id}' is not a document"));
        }
        let _infallible = write!(result, "/{kind}/{id}");
    }
    Ok(result)
}

impl Entity {
    /// Refuses data that these messages do not describe, because it would be lost.
    fn parse(bytes: Bytes) -> Result<Self> {
        let len = bytes.len();
        let entity = Self::decode(bytes).map_err(|err| err.to_string())?;
        if entity.encoded_len() == len {
            Ok(entity)
        } else {
            let path = entity.key.path.elements.iter();
            let key: Vec<_> = path
                .flat_map(|e| [Some(&e.kind), e.name.as_ref()])
                .collect();
            let key: Vec<_> = key.into_iter().flatten().map(String::as_str).collect();
            Err(format!(
                "'{}' holds a kind of data that this emulator does not know",
                key.join("/")
            ))
        }
    }

    fn into_fields(self, depth: usize) -> Result<FieldMap> {
        if depth > MAX_DEPTH {
            return Err("the maps are nested too deeply".to_owned());
        }
        let mut fields = FieldMap::new();
        let mut insert = |name: String, value| {
            if fields.contains_key(&name) {
                return Err(format!("field '{name}' occurs twice"));
            }
            fields.insert(name, value);
            Ok(())
        };
        // The elements of an array are properties with the same name, one after the other.
        let mut array: Option<(String, Vec<Value>)> = None;
        for property in self.properties.into_iter().chain(self.raw_properties) {
            let Property { name, multiple, .. } = &property;
            let (name, multiple) = (name.clone(), *multiple);
            let value = property
                .into_value(depth)
                .map_err(|message| format!("field '{name}': {message}"))?;
            match &mut array {
                Some((current, values)) if multiple && *current == name => values.push(value),
                _ => {
                    if let Some((name, values)) = array.take() {
                        insert(name, Value::array(values))?;
                    }
                    if multiple {
                        array = Some((name, vec![value]));
                    } else {
                        insert(name, value)?;
                    }
                }
            }
        }
        if let Some((name, values)) = array {
            insert(name, Value::array(values))?;
        }
        Ok(fields)
    }
}

impl Property {
    fn into_value(self, depth: usize) -> Result<Value> {
        /// From the enum `Meaning`, and what Firestore uses it for.
        const NONE: i32 = 0;
        const TIMESTAMP: i32 = 7;
        const GEO_POINT: i32 = 9;
        const BYTES: i32 = 14;
        const TEXT: i32 = 15;
        const MAP: i32 = 19;
        const EMPTY_ARRAY: i32 = 24;

        let meaning = self.meaning.unwrap_or(NONE);
        let value = match (meaning, self.value.into_kind()?) {
            (NONE, None) => Value::null(),
            (NONE, Some(ValueKind::Integer(value))) => Value::integer(value),
            (NONE, Some(ValueKind::Boolean(value))) => Value::boolean(value),
            (NONE, Some(ValueKind::Double(value))) => Value::double(value),
            (NONE, Some(ValueKind::Reference(value))) => Value::reference(value.into_name()?),
            (NONE | TEXT, Some(ValueKind::Bytes(value))) => Value::string(
                String::from_utf8(value.into()).map_err(|_| "the string is not UTF-8")?,
            ),
            (TIMESTAMP, Some(ValueKind::Integer(micros))) => Value::timestamp(Timestamp {
                seconds: micros.div_euclid(1_000_000),
                nanos:   (micros.rem_euclid(1_000_000) * 1000) as i32,
            }),
            (GEO_POINT, Some(ValueKind::Point(value))) => Value {
                value_type: Some(ValueType::GeoPointValue(LatLng {
                    latitude:  value.x,
                    longitude: value.y,
                })),
            },
            // A copy, because `value` keeps the whole record in memory.
            (BYTES, Some(ValueKind::Bytes(value))) => Value::bytes(Bytes::copy_from_slice(&value)),
            (MAP, Some(ValueKind::Bytes(value))) => {
                let mut fields = Entity::parse(value)?.into_fields(depth + 1)?;
                if fields.len() == 1 && fields.contains_key(VECTOR_FIELD) {
                    vector(fields.remove_value(VECTOR_FIELD))?
                } else {
                    Value::map(fields)
                }
            }
            (EMPTY_ARRAY, None) => Value::array(Vec::new()),
            (meaning, kind) => {
                let kind = kind.map_or("empty", |kind| kind.describe());
                return Err(format!("unknown value type ({kind}, meaning {meaning})"));
            }
        };
        Ok(value)
    }
}

fn vector(values: Option<Value>) -> Result<Value> {
    let values = values.and_then(Value::into_array).unwrap_or_default();
    let numbers: Option<Vec<f64>> = values
        .iter()
        .map(|value| match value.value_type {
            Some(ValueType::DoubleValue(number)) => Some(number),
            _ => None,
        })
        .collect();
    let numbers = numbers.ok_or("a vector may only hold doubles")?;
    Ok(Value::vector(numbers))
}

enum ValueKind {
    Integer(i64),
    Boolean(bool),
    Bytes(Bytes),
    Double(f64),
    Point(PointValue),
    Reference(ReferenceValue),
}

impl ValueKind {
    fn describe(&self) -> &'static str {
        match self {
            Self::Integer(_) => "integer",
            Self::Boolean(_) => "boolean",
            Self::Bytes(_) => "string",
            Self::Double(_) => "double",
            Self::Point(_) => "point",
            Self::Reference(_) => "reference",
        }
    }
}

impl PropertyValue {
    fn into_kind(self) -> Result<Option<ValueKind>> {
        let mut kinds = [
            self.integer.map(ValueKind::Integer),
            self.boolean.map(ValueKind::Boolean),
            self.bytes.map(ValueKind::Bytes),
            self.double.map(ValueKind::Double),
            self.point.map(ValueKind::Point),
            self.reference.map(ValueKind::Reference),
        ]
        .into_iter()
        .flatten();
        let kind = kinds.next();
        match kinds.next() {
            None => Ok(kind),
            Some(_) => Err("more than one value".to_owned()),
        }
    }
}

impl ReferenceValue {
    fn into_name(self) -> Result<String> {
        let path = self.path.iter();
        document_name(
            &self.app,
            self.name_space.as_deref(),
            self.database_id.as_deref(),
            path.map(|element| (&*element.kind, element.id, element.name.as_deref())),
        )
    }
}

// The metadata messages are not published. These are the parts that are needed, as found in exports
// of Google's emulator.

#[derive(Clone, PartialEq, prost::Message)]
struct OverallMetadata {
    #[prost(message, repeated, tag = "1")]
    parts: Vec<ExportPart>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ExportPart {
    #[prost(string, tag = "2")]
    path: String,
    #[prost(uint64, optional, tag = "3")]
    document_count: Option<u64>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KindMetadata {
    #[prost(message, repeated, tag = "2")]
    outputs: Vec<Outputs>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Outputs {
    #[prost(string, repeated, tag = "2")]
    files: Vec<String>,
}

// From `entity_bytes.proto`. Anything that is not described here makes `Entity::parse` fail.

#[derive(Clone, PartialEq, prost::Message)]
struct Entity {
    #[prost(message, required, tag = "13")]
    key: Reference,
    /// The start of the key, again.
    #[prost(bytes = "bytes", required, tag = "16")]
    entity_group: Bytes,
    #[prost(message, repeated, tag = "14")]
    properties: Vec<Property>,
    #[prost(message, repeated, tag = "15")]
    raw_properties: Vec<Property>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Reference {
    #[prost(string, required, tag = "13")]
    app: String,
    #[prost(message, required, tag = "14")]
    path: KeyPath,
    #[prost(string, optional, tag = "20")]
    name_space: Option<String>,
    #[prost(string, optional, tag = "23")]
    database_id: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KeyPath {
    #[prost(group, repeated, tag = "1")]
    elements: Vec<KeyElement>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KeyElement {
    #[prost(string, required, tag = "2")]
    kind: String,
    #[prost(int64, optional, tag = "3")]
    id:   Option<i64>,
    #[prost(string, optional, tag = "4")]
    name: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Property {
    #[prost(int32, optional, tag = "1")]
    meaning:  Option<i32>,
    #[prost(string, required, tag = "3")]
    name:     String,
    #[prost(bool, required, tag = "4")]
    multiple: bool,
    #[prost(message, required, tag = "5")]
    value:    PropertyValue,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PropertyValue {
    #[prost(int64, optional, tag = "1")]
    integer:   Option<i64>,
    #[prost(bool, optional, tag = "2")]
    boolean:   Option<bool>,
    #[prost(bytes = "bytes", optional, tag = "3")]
    bytes:     Option<Bytes>,
    #[prost(double, optional, tag = "4")]
    double:    Option<f64>,
    #[prost(group, optional, tag = "5")]
    point:     Option<PointValue>,
    #[prost(group, optional, tag = "12")]
    reference: Option<ReferenceValue>,
}

/// The latitude and the longitude.
#[derive(Clone, PartialEq, prost::Message)]
struct PointValue {
    #[prost(double, required, tag = "6")]
    x: f64,
    #[prost(double, required, tag = "7")]
    y: f64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ReferenceValue {
    #[prost(string, required, tag = "13")]
    app: String,
    #[prost(group, repeated, tag = "14")]
    path: Vec<PathElement>,
    #[prost(string, optional, tag = "20")]
    name_space: Option<String>,
    #[prost(string, optional, tag = "23")]
    database_id: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PathElement {
    #[prost(string, required, tag = "15")]
    kind: String,
    #[prost(int64, optional, tag = "16")]
    id:   Option<i64>,
    #[prost(string, optional, tag = "17")]
    name: Option<String>,
}

#[cfg(test)]
mod tests;
