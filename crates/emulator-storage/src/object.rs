use std::collections::BTreeMap;

use axum::body::Bytes;
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, macros::format_description};

use crate::error::{Error, Result};

/// The content headers a client may set, by their JSON name.
pub(crate) const CONTENT_FIELDS: [&str; 5] = [
    "cacheControl",
    "contentDisposition",
    "contentEncoding",
    "contentLanguage",
    "contentType",
];

/// What a client may also set in Cloud Storage. Ignoring it would hide that it has no effect.
pub(crate) const NOT_IMPLEMENTED: [&str; 7] = [
    "acl",
    "contexts",
    "customTime",
    "eventBasedHold",
    "retention",
    "storageClass",
    "temporaryHold",
];

/// The custom metadata in which server SDKs choose download tokens, separated by commas.
pub(crate) const TOKENS_KEY: &str = "firebaseStorageDownloadTokens";

/// Limit for the metadata of one object, in bytes.
pub(crate) const MAX_METADATA: usize = 64 * 1024;

/// The metadata a client may set.
#[derive(Clone, Debug, Default)]
pub(crate) struct UserMetadata {
    /// Only has keys of [`CONTENT_FIELDS`].
    pub(crate) content: BTreeMap<&'static str, String>,
    pub(crate) custom:  BTreeMap<String, String>,
}

impl UserMetadata {
    /// Applies a metadata JSON object: `null` removes a value, and what is not named stays.
    pub(crate) fn patch(&mut self, json: &Map<String, Value>) -> Result<()> {
        for field in NOT_IMPLEMENTED {
            let value = json.get(field).unwrap_or(&Value::Null);
            if !matches!(value, Value::Null | Value::Bool(false)) && value != "STANDARD" {
                return Err(Error::not_implemented(format!("the metadata '{field}'")));
            }
        }
        for field in CONTENT_FIELDS {
            if let Some(value) = json.get(field) {
                patch_entry(&mut self.content, field, value)?;
            }
        }
        match json.get("metadata") {
            None => {}
            Some(Value::Null) => self.custom.clear(),
            Some(Value::Object(custom)) => {
                // Every upload gets a token of its own.
                if custom.get(TOKENS_KEY).is_some_and(|value| !value.is_null()) {
                    return Err(Error::not_implemented(format!(
                        "the metadata '{TOKENS_KEY}'"
                    )));
                }
                for (key, value) in custom {
                    patch_entry(&mut self.custom, key.clone(), value)?;
                }
            }
            Some(_) => return Err(Error::bad_request("'metadata' must be an object.")),
        }
        let content = self.content.values().map(String::len).sum::<usize>();
        let custom = self.custom.iter().map(|(k, v)| k.len() + v.len());
        if content + custom.sum::<usize>() > MAX_METADATA {
            return Err(Error::bad_request("The metadata is too large."));
        }
        Ok(())
    }
}

fn patch_entry<K>(map: &mut BTreeMap<K, String>, key: K, value: &Value) -> Result<()>
where
    K: Ord + std::fmt::Display,
{
    match value {
        Value::Null => drop(map.remove(&key)),
        Value::String(value) => drop(map.insert(key, value.clone())),
        _ => return Err(Error::bad_request(format!("'{key}' must be a string."))),
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct Object {
    pub(crate) bucket: String,
    pub(crate) name: String,
    pub(crate) data: Bytes,
    pub(crate) user: UserMetadata,
    pub(crate) md5_hash: String,
    pub(crate) crc32c: String,
    pub(crate) generation: i64,
    pub(crate) metageneration: i64,
    pub(crate) time_created: OffsetDateTime,
    pub(crate) updated: OffsetDateTime,
    /// Separated by commas. Only imported objects can have several.
    pub(crate) download_tokens: String,
}

impl Object {
    pub(crate) fn etag(&self) -> String {
        BASE64_STANDARD.encode(format!("{}/{}", self.generation, self.metageneration))
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut json = json!({
            "bucket": self.bucket,
            "crc32c": self.crc32c,
            "downloadTokens": self.download_tokens,
            "etag": self.etag(),
            "generation": self.generation.to_string(),
            "md5Hash": self.md5_hash,
            "metageneration": self.metageneration.to_string(),
            "name": self.name,
            "size": self.data.len().to_string(),
            "storageClass": "STANDARD",
            "timeCreated": rfc3339(self.time_created),
            "updated": rfc3339(self.updated),
        });
        for (field, value) in &self.user.content {
            json[field] = json!(value);
        }
        if !self.user.custom.is_empty() {
            json["metadata"] = json!(self.user.custom);
        }
        json
    }
}

fn rfc3339(time: OffsetDateTime) -> String {
    time.format(format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    ))
    .unwrap_or_default()
}

/// The base64 forms of the MD5 and (big-endian) CRC-32C checksums.
pub(crate) fn checksums(data: &[u8]) -> (String, String) {
    (
        BASE64_STANDARD.encode(md5::compute(data).0),
        BASE64_STANDARD.encode(crc32c(data).to_be_bytes()),
    )
}

fn crc32c(data: &[u8]) -> u32 {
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
    !data.iter().fold(!0, |crc, byte| {
        (crc >> 8) ^ TABLE[usize::from(crc as u8 ^ byte)]
    })
}

#[cfg(test)]
mod tests {
    use super::crc32c;

    #[test]
    fn crc32c_matches_the_published_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }
}
