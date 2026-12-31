//! Imports of invented `storage_export` folders.

#![allow(unused_crate_dependencies)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use axum::{
    Router,
    http::{Method, StatusCode},
};
use common::{Documents, get, put, send, send_with_auth};
use googletest::prelude::*;
use rstest::rstest;
use serde_json::{Value, json};

#[allow(dead_code)]
mod common;

/// A new `storage_export` folder, which is removed at the end.
struct Export(PathBuf);

impl Export {
    fn new(test: &str) -> Self {
        let name = format!("storage-import-{test}-{}", std::process::id());
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    /// Writes the data `hello` with metadata that is right for it, changed by `changes`.
    fn add(&self, file: &str, changes: Value) {
        let mut metadata = json!({
            "name": "hello.txt",
            "bucket": "bucket",
            "contentType": "text/plain",
            "metageneration": 1,
            "generation": 1_700_000_000_123_u64,
            "storageClass": "STANDARD",
            "etag": "any",
            "downloadTokens": [],
            "timeCreated": "2023-11-14T22:13:20.123Z",
            "updated": "2023-11-14T22:13:21.456Z",
            "size": 5,
            "md5Hash": "XUFAKrxLKna5cZ2REBfFkg==",
            "crc32c": "any",
        });
        for (key, value) in changes.as_object().unwrap() {
            metadata[key] = value.clone();
        }
        self.write(&format!("blobs/{file}"), "hello");
        self.write(&format!("metadata/{file}.json"), &metadata.to_string());
    }

    fn write(&self, file: &str, content: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn router(&self) -> Router {
        let objects = emulator_storage::import(&self.0).unwrap();
        emulator_storage::router(Documents::default(), objects)
    }

    fn error(&self) -> String {
        emulator_storage::import(&self.0).unwrap_err().to_string()
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[gtest]
#[tokio::test]
async fn an_imported_object_has_its_data_and_metadata() {
    let export = Export::new("metadata");
    export.add(
        "a",
        json!({
            "metageneration": 3,
            "cacheControl": "no-cache",
            "contentLanguage": null,
            "customMetadata": {
                "owner": "alice", "count": 7, "gone": null,
                "firebaseStorageDownloadTokens": "three",
            },
            "downloadTokens": ["one", "two"],
        }),
    );
    let router = export.router();

    let mut stored = get(&router, "/v0/b/bucket/o/hello.txt").await.json();
    stored.as_object_mut().unwrap().remove("etag");
    expect_eq!(
        stored,
        json!({
            "name": "hello.txt",
            "bucket": "bucket",
            "contentType": "text/plain",
            "cacheControl": "no-cache",
            "crc32c": "mnG7TA==",
            "downloadTokens": "one,two,three",
            "generation": "1700000000123",
            "md5Hash": "XUFAKrxLKna5cZ2REBfFkg==",
            "metadata": {"owner": "alice", "count": "7"},
            "metageneration": "3",
            "size": "5",
            "storageClass": "STANDARD",
            "timeCreated": "2023-11-14T22:13:20.123Z",
            "updated": "2023-11-14T22:13:21.456Z",
        })
    );

    for (token, status) in [
        ("one", StatusCode::OK),
        ("two", StatusCode::OK),
        ("three", StatusCode::OK),
        ("one,two", StatusCode::FORBIDDEN),
        ("", StatusCode::FORBIDDEN),
    ] {
        let uri = format!("/v0/b/bucket/o/hello.txt?alt=media&token={token}");
        let reply = send_with_auth(&router, None, Method::GET, &uri, &[], "").await;
        expect_eq!(reply.status, status, "{token}");
        if status == StatusCode::OK {
            expect_eq!(&reply.body[..], b"hello");
        }
    }

    // A new version of the object is newer than the imported one.
    let replaced = put(&router, "hello.txt", "new").await.json();
    let generation: u64 = replaced["generation"].as_str().unwrap().parse().unwrap();
    expect_gt!(generation, 1_700_000_000_123);
}

#[gtest]
#[tokio::test]
async fn an_object_without_a_download_token_gets_one() {
    let export = Export::new("token");
    export.add("a", json!({}));
    let stored = get(&export.router(), "/v0/b/bucket/o/hello.txt").await;
    expect_eq!(
        stored.json()["downloadTokens"].as_str().map(str::len),
        Some(36)
    );
}

#[gtest]
#[tokio::test]
async fn every_file_layout_of_the_firebase_cli_can_be_loaded() {
    let export = Export::new("layout");
    export.add("5f0c", json!({"name": "a/new"}));
    export.add("bucket%2Fa%2Fflat.txt", json!({"name": "a/flat.txt"}));
    export.add("bucket/a/nested.txt", json!({"name": "a/nested.txt"}));
    export.add("windows", json!({"name": "a\\b\\windows"}));
    export.add("backslash", json!({"name": "a/b\\c"}));
    export.add("folder", json!({"name": "a/"}));
    export.write("metadata/.DS_Store", "");
    export.write("blobs/left-over", "");

    let objects = emulator_storage::import(&export.0).unwrap();
    expect_eq!(objects.count(), 6);
    expect_eq!(
        objects.blobs_without_metadata(),
        [export.0.join("blobs/left-over")]
    );
    let router = emulator_storage::router(Documents::default(), objects);
    let listing = send(&router, Method::GET, "/v0/b/bucket/o", &[], "").await;
    let names: Vec<_> = listing.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect();
    expect_eq!(
        names,
        [
            "a/",
            "a/b/windows",
            "a/b\\c",
            "a/flat.txt",
            "a/nested.txt",
            "a/new"
        ]
    );
}

#[gtest]
fn an_export_without_objects_is_empty() {
    let export = Export::new("empty");
    export.write("buckets.json", r#"{"buckets": []}"#);
    expect_eq!(emulator_storage::import(&export.0).unwrap().count(), 0);
}

#[rstest]
#[case::size(json!({"size": 4}), "the data is damaged: it has 5 bytes")]
#[case::md5(json!({"md5Hash": "AAAA"}), "expected 5 bytes and AAAA")]
#[case::unknown_field(json!({"color": "red"}), "unknown field 'color'")]
#[case::unsupported_field(json!({"storageClass": "ARCHIVE"}), "the metadata 'storageClass'")]
#[case::type_of_a_field(json!({"contentType": 5}), "'contentType' must be a string")]
#[case::missing_field(json!({"updated": null}), "invalid type: null")]
#[case::time(json!({"updated": "yesterday"}), "invalid time 'yesterday'")]
#[case::bucket(json!({"bucket": "a/b"}), "Invalid bucket name")]
#[case::name(json!({"name": ""}), "the object has no name")]
fn damaged_metadata_is_an_error_that_names_the_file(
    #[case] changes: Value,
    #[case] expected: &str,
) {
    let thread = std::thread::current();
    let case = thread.name().unwrap().rsplit("::").next().unwrap();
    let export = Export::new(case);
    export.add("a", changes);
    let error = export.error();
    let file = export.0.join("metadata/a.json").display().to_string();
    assert!(error.starts_with(&file), "{error}");
    assert!(error.contains(expected), "{error}");
}

#[gtest]
fn damaged_folders_are_an_error_that_names_the_file() {
    let export = Export::new("folders");
    export.add("a", json!({}));
    fs::remove_file(export.0.join("blobs/a")).unwrap();
    expect_that!(export.error(), contains_substring("blobs/a: "));

    export.add("a", json!({}));
    export.add("b", json!({}));
    let error = export.error();
    expect_that!(error, contains_substring("b.json: "));
    expect_that!(error, contains_substring("a second object 'hello.txt'"));

    export.write("metadata/b.json", "{");
    expect_that!(export.error(), contains_substring("b.json: EOF"));

    fs::remove_file(export.0.join("metadata/b.json")).unwrap();
    export.write("metadata/other", "");
    expect_that!(
        export.error(),
        contains_substring("other: not a .json file")
    );

    fs::remove_dir_all(&export.0).unwrap();
    expect_that!(
        export.error(),
        contains_substring(export.0.display().to_string())
    );
}
