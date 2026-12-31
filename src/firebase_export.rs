//! Finds what a folder written by `firebase emulators:export` holds.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::Value;

const METADATA_FILE: &str = "firebase-export-metadata.json";
const FIRESTORE_SUFFIX: &str = ".overall_export_metadata";

/// The parts of an export that this emulator can load.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FirebaseExport {
    /// The `*.overall_export_metadata` file.
    pub(crate) firestore: Option<PathBuf>,
    /// The `storage_export` folder.
    pub(crate) storage:   Option<PathBuf>,
}

impl FirebaseExport {
    /// Accepts the export folder, its `firestore_export` folder, and the metadata file in there.
    /// Returns `None` for any other file.
    pub(crate) fn find(path: &Path) -> io::Result<Option<Self>> {
        let is_firestore = |name: Option<&OsStr>| {
            name.is_some_and(|name| name.to_string_lossy().ends_with(FIRESTORE_SUFFIX))
        };
        if !fs::metadata(path)?.is_dir() {
            return Ok(is_firestore(path.file_name()).then(|| Self {
                firestore: Some(path.to_owned()),
                storage:   None,
            }));
        }

        let metadata_file = path.join(METADATA_FILE);
        if metadata_file.exists() {
            let metadata: Value = serde_json::from_slice(&fs::read(&metadata_file)?)
                .map_err(|err| invalid(format!("{METADATA_FILE}: {err}")))?;
            return Ok(Some(Self {
                firestore: part(path, &metadata, "firestore", "metadata_file")?,
                storage:   part(path, &metadata, "storage", "path")?,
            }));
        }

        let mut files = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if is_firestore(Some(&entry.file_name())) {
                files.push(entry.path());
            }
        }
        match files.len() {
            0 => Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("the directory has no {METADATA_FILE} and no *{FIRESTORE_SUFFIX} file"),
            )),
            1 => Ok(Some(Self {
                firestore: files.pop(),
                storage:   None,
            })),
            _ => Err(invalid(format!(
                "the directory has more than one *{FIRESTORE_SUFFIX} file"
            ))),
        }
    }
}

/// The path under `key` of an emulator that the export has data of.
fn part(folder: &Path, metadata: &Value, emulator: &str, key: &str) -> io::Result<Option<PathBuf>> {
    match metadata.get(emulator) {
        None => Ok(None),
        Some(part) => match part.get(key).and_then(Value::as_str) {
            Some(path) => Ok(Some(folder.join(path))),
            None => Err(invalid(format!(
                "{METADATA_FILE}: '{emulator}' has no '{key}'"
            ))),
        },
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
