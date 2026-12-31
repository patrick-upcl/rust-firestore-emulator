use std::sync::atomic::{AtomicU32, Ordering};

use googletest::prelude::*;
use rstest::rstest;

use super::{Result, *};
use crate::{FirestoreConfig, FirestoreProject, read_consistency::ReadConsistency};

/// The first record of the overall metadata, as Google's emulator writes it.
const VERSION_RECORD: [u8; 8] = [0xb8, 0x6d, 0x44, 0x4e, 1, 0, 1, b'3'];

// The entities are built by hand, so that these tests do not only show that the messages above
// can read what they wrote.

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value > 0x7f {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
    bytes
}

fn number(field: u64, value: i64) -> Vec<u8> {
    [varint(field << 3), varint(value as u64)].concat()
}

fn double(field: u64, value: f64) -> Vec<u8> {
    [varint(field << 3 | 1), value.to_le_bytes().to_vec()].concat()
}

fn bytes(field: u64, value: impl AsRef<[u8]>) -> Vec<u8> {
    let value = value.as_ref();
    [
        varint(field << 3 | 2),
        varint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}

fn group(field: u64, content: &[Vec<u8>]) -> Vec<u8> {
    [
        varint(field << 3 | 3),
        content.concat(),
        varint(field << 3 | 4),
    ]
    .concat()
}

fn property(meaning: i64, name: &str, multiple: bool, value: Vec<u8>) -> Vec<u8> {
    let meaning = if meaning == 0 {
        vec![]
    } else {
        number(1, meaning)
    };
    let content = [
        meaning,
        bytes(3, name),
        number(4, multiple.into()),
        bytes(5, value),
    ];
    // Google's emulator writes only empty arrays as indexed properties.
    let field = if content[0] == number(1, 24) { 14 } else { 15 };
    bytes(field, content.concat())
}

fn path(segments: &str) -> Vec<u8> {
    let segments: Vec<_> = segments.split('/').collect();
    let elements = segments
        .chunks(2)
        .map(|pair| group(1, &[bytes(2, pair[0]), bytes(4, pair[1])]));
    elements.collect::<Vec<_>>().concat()
}

fn entity_with_key(key: Vec<u8>, properties: &[Vec<u8>]) -> Vec<u8> {
    [bytes(13, key), properties.concat(), bytes(16, [])].concat()
}

fn entity(segments: &str, properties: &[Vec<u8>]) -> Vec<u8> {
    let key = [bytes(13, "dev~demo"), bytes(14, path(segments))].concat();
    entity_with_key(key, properties)
}

fn map(properties: &[Vec<u8>]) -> Vec<u8> {
    let key = [bytes(13, []), bytes(14, [])].concat();
    bytes(3, entity_with_key(key, properties))
}

fn reference(app: &str, segments: &str) -> Vec<u8> {
    let segments: Vec<_> = segments.split('/').collect();
    let elements = segments
        .chunks(2)
        .map(|pair| group(14, &[bytes(15, pair[0]), bytes(17, pair[1])]));
    let content: Vec<_> = [bytes(13, app)].into_iter().chain(elements).collect();
    group(12, &content)
}

fn log(records: &[Vec<u8>]) -> Vec<u8> {
    let mut log = Vec::new();
    for record in records {
        let mut rest = record.as_slice();
        let mut first = true;
        loop {
            let mut left = BLOCK_LEN - log.len() % BLOCK_LEN;
            if left < RECORD_HEADER_LEN {
                log.resize(log.len() + left, 0);
                left = BLOCK_LEN;
            }
            let (part, after) = rest.split_at(rest.len().min(left - RECORD_HEADER_LEN));
            let kind = match (first, after.is_empty()) {
                (true, true) => 1,
                (true, false) => 2,
                (false, false) => 3,
                (false, true) => 4,
            };
            log.extend(masked_crc32c(kind, part).to_le_bytes());
            log.extend((part.len() as u16).to_le_bytes());
            log.push(kind);
            log.extend(part);
            (rest, first) = (after, false);
            if rest.is_empty() {
                break;
            }
        }
    }
    log
}

struct Export(PathBuf);

impl Export {
    /// Writes an export with the given `output-N` files, whose metadata names `count` documents.
    fn new(outputs: &[Vec<u8>], count: i64) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("firestore-export-{}-{id}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        fs::create_dir_all(folder.join("all/kinds")).unwrap();

        let files = (0..outputs.len()).map(|i| bytes(2, format!("output-{i}")));
        let files: Vec<_> = [bytes(1, [])].into_iter().chain(files).collect();
        let kinds = [bytes(1, bytes(1, "test")), bytes(2, files.concat())].concat();
        fs::write(folder.join("all/kinds/all.export_metadata"), kinds).unwrap();
        for (i, output) in outputs.iter().enumerate() {
            fs::write(folder.join(format!("all/kinds/output-{i}")), output).unwrap();
        }
        let export = Self(folder);
        // The way it is written on Windows.
        export.write_overall(r"all\kinds\all.export_metadata", count);
        export
    }

    fn write_overall(&self, kinds: &str, count: i64) {
        let part = [bytes(2, kinds), number(3, count), number(4, 0)].concat();
        let log = log(&[b"3".to_vec(), bytes(1, part)]);
        assert_eq!(log[..8], VERSION_RECORD);
        fs::write(self.metadata_file(), log).unwrap();
    }

    fn metadata_file(&self) -> PathBuf {
        self.0.join("test.overall_export_metadata")
    }

    async fn import(&self) -> Result<&'static FirestoreProject, FirestoreExportError> {
        let project = Box::leak(Box::new(FirestoreProject::new(FirestoreConfig::default())));
        project
            .import_firestore_export(&self.metadata_file())
            .await?;
        Ok(project)
    }

    async fn error(&self) -> String {
        self.import().await.err().unwrap().to_string()
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

async fn get(project: &'static FirestoreProject, name: &str) -> FieldMap {
    let name: DocumentRef = name.parse().unwrap();
    let database = project.database(&name.collection_ref.root_ref).await;
    let doc = database
        .get_doc(&name, ReadConsistency::Default)
        .await
        .unwrap();
    doc.unwrap_or_else(|| panic!("{name} was not imported"))
        .fields
        .clone()
}

const DOCUMENTS: &str = "projects/demo/databases/(default)/documents";

#[gtest]
#[tokio::test]
async fn reads_every_value_type() {
    let coordinates = group(5, &[double(6, 52.5), double(7, -0.25)]);
    let doc = entity(
        "types/all",
        &[
            property(24, "emptyArray", false, vec![]),
            property(0, "null", false, vec![]),
            property(0, "false", false, number(2, 0)),
            property(0, "true", false, number(2, 1)),
            property(0, "integer", false, number(1, i64::MIN)),
            property(0, "double", false, double(4, 0.1)),
            property(0, "negativeZero", false, double(4, -0.0)),
            property(0, "nan", false, double(4, f64::NAN)),
            property(0, "string", false, bytes(3, "Zoë")),
            property(15, "text", false, bytes(3, "long")),
            property(14, "bytes", false, bytes(3, [0, 0xff])),
            property(7, "before1970", false, number(1, -1)),
            property(9, "geoPoint", false, coordinates.clone()),
            property(0, "reference", false, reference("e~other", "a/b/c/d")),
            property(0, "array", true, vec![]),
            property(0, "array", true, number(1, 1)),
            property(7, "array", true, number(1, 1_500_000)),
            property(19, "array", true, map(&[])),
            property(0, "oneElement", true, bytes(3, "x")),
            property(
                19,
                "map",
                false,
                map(&[
                    property(24, "emptyArray", false, vec![]),
                    property(
                        19,
                        "nested",
                        false,
                        map(&[property(0, "a.b", false, number(1, 7))]),
                    ),
                ]),
            ),
            property(
                19,
                "vector",
                false,
                map(&[
                    property(0, VECTOR_FIELD, true, double(4, 1.5)),
                    property(0, VECTOR_FIELD, true, double(4, 0.0)),
                ]),
            ),
        ],
    );
    let project = Export::new(&[log(&[doc])], 1).import().await.unwrap();
    let mut fields = get(project, &format!("{DOCUMENTS}/types/all")).await;

    let nan = fields.remove_value("nan").unwrap();
    expect_true!(nan.is_nan());
    let zero = fields.remove_value("negativeZero").unwrap();
    expect_true!(zero.as_double().unwrap().is_sign_negative());
    let geo_point = Value {
        value_type: Some(ValueType::GeoPointValue(LatLng {
            latitude:  52.5,
            longitude: -0.25,
        })),
    };
    let time = |seconds, nanos| Value::timestamp(Timestamp { seconds, nanos });
    let nested = Value::map([("a.b".to_owned(), Value::integer(7))]);
    let expected = [
        ("emptyArray", Value::array(vec![])),
        ("null", Value::null()),
        ("false", Value::boolean(false)),
        ("true", Value::boolean(true)),
        ("integer", Value::integer(i64::MIN)),
        ("double", Value::double(0.1)),
        ("string", Value::string("Zoë")),
        ("text", Value::string("long")),
        ("bytes", Value::bytes(vec![0, 0xff])),
        ("before1970", time(-1, 999_999_000)),
        ("geoPoint", geo_point),
        (
            "reference",
            Value::reference("projects/other/databases/(default)/documents/a/b/c/d".to_owned()),
        ),
        (
            "array",
            Value::array(vec![
                Value::null(),
                Value::integer(1),
                time(1, 500_000_000),
                Value::map(FieldMap::new()),
            ]),
        ),
        ("oneElement", Value::array(vec![Value::string("x")])),
        (
            "map",
            Value::map([
                ("emptyArray".to_owned(), Value::array(vec![])),
                ("nested".to_owned(), nested),
            ]),
        ),
        ("vector", Value::vector([1.5, 0.0])),
    ];
    expect_eq!(
        fields,
        FieldMap::from(expected.map(|(name, value)| (name.to_owned(), value)))
    );
}

#[gtest]
#[tokio::test]
async fn reads_all_files_subcollections_and_databases() {
    // Longer than two blocks. The one after it starts in the middle of a block.
    let long = "x".repeat(2 * BLOCK_LEN + 5);
    let first = log(&[
        entity("a/long", &[property(0, "text", false, bytes(3, &long))]),
        entity("a/empty", &[]),
    ]);
    let key = |elements| [bytes(13, "s~demo"), elements, bytes(23, "second")].concat();
    let second = log(&[
        entity(
            "a/missing/b/child",
            &[property(0, "n", false, number(1, 1))],
        ),
        entity_with_key(key(bytes(14, path("a/named"))), &[]),
    ]);
    let project = Export::new(&[first, second], 4).import().await.unwrap();

    let doc = get(project, &format!("{DOCUMENTS}/a/long")).await;
    expect_that!(doc.get("text").unwrap().as_string(), some(eq(&*long)));
    expect_true!(
        get(project, &format!("{DOCUMENTS}/a/empty"))
            .await
            .is_empty()
    );
    let doc = get(project, &format!("{DOCUMENTS}/a/missing/b/child")).await;
    expect_that!(doc.get("n").unwrap().as_integer(), some(eq(1)));
    let second = "projects/demo/databases/second/documents";
    expect_true!(get(project, &format!("{second}/a/named")).await.is_empty());
}

#[gtest]
#[rstest]
#[case::unknown_meaning(
    property(99, "f", false, number(1, 1)),
    "unknown value type (integer, meaning 99)"
)]
#[case::wrong_meaning(
    property(7, "f", false, bytes(3, "x")),
    "unknown value type (string, meaning 7)"
)]
#[case::two_values(
    property(0, "f", false, [number(1, 1), number(2, 1)].concat()),
    "more than one value"
)]
#[case::not_utf8(property(0, "f", false, bytes(3, [0xff])), "the string is not UTF-8")]
#[case::vector_of_integers(
    property(19, "f", false, map(&[property(0, VECTOR_FIELD, true, number(1, 1))])),
    "a vector may only hold doubles"
)]
#[case::twice(
    [property(0, "f", false, vec![]), property(0, "f", false, vec![])].concat(),
    "field 'f' occurs twice"
)]
#[case::reserved_name(
    property(0, "__f__", false, vec![]),
    "the name __f__ is reserved"
)]
#[tokio::test]
async fn a_value_it_cannot_read_names_the_document(#[case] fields: Vec<u8>, #[case] reason: &str) {
    let doc = entity("a/b", &[fields]);
    let error = Export::new(&[log(&[doc])], 1).error().await;
    expect_that!(
        error,
        contains_substring(format!("output-0: document '{DOCUMENTS}/a/b': "))
    );
    expect_that!(error, contains_substring(reason));
}

#[gtest]
#[rstest]
#[case::numeric_id(
    [bytes(13, "dev~demo"), bytes(14, group(1, &[bytes(2, "a"), number(3, 42)]))],
    "a/__id42__"
)]
#[case::namespace(
    [bytes(13, "dev~demo"), [bytes(14, path("a/b")), bytes(20, "n")].concat()],
    "namespaces are not supported"
)]
#[case::slash(
    [bytes(13, "dev~demo"), bytes(14, group(1, &[bytes(2, "a"), bytes(4, "b/c/d")]))],
    "'projects/demo/databases/(default)/documents/a/b/c/d' is not a document"
)]
#[tokio::test]
async fn keys_that_firestore_does_not_have_are_refused(
    #[case] key: [Vec<u8>; 2],
    #[case] reason: &str,
) {
    let doc = entity_with_key(key.concat(), &[]);
    let error = Export::new(&[log(&[doc])], 1).error().await;
    expect_that!(error, contains_substring(reason));
}

#[gtest]
#[rstest]
// A user, which Datastore has and Firestore has not.
#[case::value(entity("a/b", &[property(0, "f", false, group(8, &[bytes(9, "x")]))]))]
#[case::property(entity("a/b", &[bytes(15, [property(0, "f", false, vec![]), number(6, 0)].concat())]))]
#[case::entity([entity("a/b", &[]), number(99, 0)].concat())]
#[tokio::test]
async fn unknown_data_is_not_dropped(#[case] entity: Vec<u8>) {
    let error = Export::new(&[log(&[entity])], 1).error().await;
    expect_that!(
        error,
        contains_substring("'a/b' holds a kind of data that this emulator does not know")
    );
}

#[gtest]
#[tokio::test]
async fn damaged_files_are_refused() {
    let docs = [entity("a/1", &[]), entity("a/2", &[])];
    let good = log(&docs);

    let mut flipped = good.clone();
    flipped[20] ^= 1;
    let error = Export::new(&[flipped], 2).error().await;
    expect_that!(
        error,
        contains_substring("output-0") // The cause says where in the file.
    );

    for (output, expected) in [
        (&good[..good.len() - 1], "output-0"),
        (&good[..good.len() / 2], "hold 1 documents instead of 2"),
        (&[][..], "hold 0 documents instead of 2"),
    ] {
        let error = Export::new(&[output.to_vec()], 2).error().await;
        expect_that!(error, contains_substring(expected));
    }

    let twice = [docs[0].clone(), docs[0].clone()];
    let error = Export::new(&[log(&twice)], 2).error().await;
    expect_that!(error, contains_substring("duplicate document"));

    let export = Export::new(&[log(&docs)], 2);
    fs::remove_file(export.0.join("all/kinds/output-0")).unwrap();
    expect_that!(export.error().await, contains_substring("output-0"));

    export.write_overall("../all.export_metadata", 2);
    expect_that!(
        export.error().await,
        contains_substring("'../all.export_metadata' is not inside the export")
    );
}

#[gtest]
fn the_log_reader_says_where_a_file_is_damaged() {
    let good = log(&[b"first".to_vec(), b"second".to_vec()]);
    let read = |log: &[u8]| {
        let mut reader = LogReader::new(log);
        drop(reader.next_record().unwrap());
        reader.next_record().err().unwrap().to_string()
    };
    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 1;
    expect_that!(
        read(&flipped),
        eq("the file is damaged at byte 12: a checksum does not match")
    );
    expect_that!(
        read(&good[..good.len() - 1]),
        eq("the file ends in the middle of a record")
    );
}

#[gtest]
#[tokio::test]
async fn maps_nested_too_deeply_are_refused() {
    let mut value = map(&[]);
    for _ in 0..=MAX_DEPTH {
        value = map(&[property(19, "m", false, value)]);
    }
    let doc = entity("a/b", &[property(19, "m", false, value)]);
    let error = Export::new(&[log(&[doc])], 1).error().await;
    expect_that!(error, contains_substring("nested too deeply"));
}

#[gtest]
#[tokio::test]
async fn a_failed_import_changes_nothing() {
    let export = Export::new(&[log(&[entity("a/1", &[])])], 2);
    let project = Box::leak(Box::new(FirestoreProject::new(FirestoreConfig::default())));
    let result = project
        .import_firestore_export(&export.metadata_file())
        .await;
    expect_true!(result.is_err());
    expect_that!(project.database_names().await, is_empty());
}
