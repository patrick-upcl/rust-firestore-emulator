//! Reads the `storage_export` folder that `firebase emulators:export` writes. The format is the one
//! of `src/emulator/storage/files.ts` in <https://github.com/firebase/firebase-tools>.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::{Map, Value};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    check_bucket,
    object::{CONTENT_FIELDS, NOT_IMPLEMENTED, Object, TOKENS_KEY, UserMetadata, checksums},
    random_token,
    store::Store,
};

type Result<T, E = String> = std::result::Result<T, E>;

/// Objects to start with. The default is none.
#[derive(Debug, Default)]
pub struct Objects {
    pub(crate) store: Store,
    count: usize,
    blobs_without_metadata: Vec<PathBuf>,
}

impl Objects {
    pub fn count(&self) -> usize {
        self.count
    }

    /// Data files that no metadata file belongs to, so that no object can be made of them.
    pub fn blobs_without_metadata(&self) -> &[PathBuf] {
        &self.blobs_without_metadata
    }
}

/// One file of the `metadata` folder.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    name: String,
    bucket: String,
    size: u64,
    md5_hash: String,
    generation: u64,
    metageneration: u32,
    time_created: String,
    updated: String,
    #[serde(default)]
    download_tokens: Vec<String>,
    custom_metadata: Option<Map<String, Value>>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// Loads every object of a `storage_export` folder. Errors name the file.
pub fn import(folder: &Path) -> io::Result<Objects> {
    // Checked here, because folders that are missing in it only mean that there are no objects.
    fs::read_dir(folder).map_err(|err| at(folder, err))?;
    let blobs_folder = folder.join("blobs");
    let metadata_folder = folder.join("metadata");
    let mut blobs = BTreeSet::new();
    walk(&blobs_folder, &mut blobs)?;
    let mut metadata = BTreeSet::new();
    walk(&metadata_folder, &mut metadata)?;

    let mut objects = Objects::default();
    for file in metadata {
        let invalid = |message| at(&file, io::Error::new(io::ErrorKind::InvalidData, message));
        let blob = file
            .strip_prefix(&metadata_folder)
            .ok()
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .map(|path| blobs_folder.join(path.with_extension("")))
            .ok_or_else(|| invalid("not a .json file".to_owned()))?;
        let json = fs::read(&file).map_err(|err| at(&file, err))?;
        let metadata = serde_json::from_slice(&json).map_err(|err| invalid(err.to_string()))?;
        let data = fs::read(&blob).map_err(|err| at(&blob, err))?;
        blobs.remove(&blob);

        let object = object(metadata, data.into()).map_err(invalid)?;
        if objects.store.get(&object.bucket, &object.name).is_some() {
            return Err(invalid(format!("a second object '{}'", object.name)));
        }
        objects.store.insert(object);
        objects.count += 1;
    }
    objects.blobs_without_metadata = blobs.into_iter().collect();
    Ok(objects)
}

/// Collects the files in `folder` and below. Older versions of the Firebase CLI made subfolders.
fn walk(folder: &Path, files: &mut BTreeSet<PathBuf>) -> io::Result<()> {
    let entries = match fs::read_dir(folder) {
        // Neither the Firebase CLI nor Git keeps a folder without files.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries.map_err(|err| at(folder, err))?,
    };
    for entry in entries {
        let entry = entry.map_err(|err| at(folder, err))?;
        let path = entry.path();
        if fs::metadata(&path).map_err(|err| at(&path, err))?.is_dir() {
            walk(&path, files)?;
        } else if !matches!(entry.file_name().to_str(), Some(".DS_Store" | ".gitkeep")) {
            files.insert(path);
        }
    }
    Ok(())
}

fn at(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

fn object(metadata: Metadata, data: Bytes) -> Result<Object> {
    let Metadata {
        name,
        bucket,
        size,
        md5_hash: expected_md5,
        generation,
        metageneration,
        time_created,
        updated,
        mut download_tokens,
        custom_metadata,
        mut rest,
    } = metadata;
    check_bucket(&bucket).map_err(|err| err.message)?;
    if name.is_empty() {
        return Err("the object has no name".to_owned());
    }
    let (md5_hash, crc32c) = checksums(&data);
    if data.len() as u64 != size || md5_hash != expected_md5 {
        return Err(format!(
            "the data is damaged: it has {} bytes and the MD5 hash {md5_hash}, expected {size} \
             bytes and {expected_md5}",
            data.len()
        ));
    }

    // Both are derived from the data and the versions.
    rest.remove("crc32c");
    rest.remove("etag");
    let known = |field: &str| CONTENT_FIELDS.contains(&field) || NOT_IMPLEMENTED.contains(&field);
    if let Some(field) = rest.keys().find(|field| !known(field)) {
        return Err(format!("unknown field '{field}'"));
    }
    if let Some(mut custom) = custom_metadata {
        // Server SDKs choose download tokens this way.
        if let Some(Value::String(tokens)) = custom.remove(TOKENS_KEY) {
            download_tokens.extend(tokens.split(',').map(str::to_owned));
        }
        // The Firebase CLI hands out other types as JSON, too.
        for value in custom.values_mut() {
            if !matches!(value, Value::Null | Value::String(_)) {
                *value = value.to_string().into();
            }
        }
        rest.insert("metadata".to_owned(), custom.into());
    }
    let mut user = UserMetadata::default();
    user.patch(&rest).map_err(|err| err.message)?;

    download_tokens.retain(|token| !token.is_empty());
    if download_tokens.is_empty() {
        download_tokens.push(random_token().map_err(|err| err.message)?);
    }
    Ok(Object {
        // Exports from Windows can have the separators of its paths.
        name: match name.find(['/', '\\']) {
            Some(first) if name[first..].starts_with('\\') => name.replace('\\', "/"),
            _ => name,
        },
        bucket,
        data,
        user,
        md5_hash,
        crc32c,
        generation: i64::try_from(generation).map_err(|err| format!("generation: {err}"))?,
        metageneration: metageneration.into(),
        time_created: parse_time(&time_created)?,
        updated: parse_time(&updated)?,
        download_tokens: download_tokens.join(","),
    })
}

fn parse_time(value: &str) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).map_err(|err| format!("invalid time '{value}': {err}"))
}
