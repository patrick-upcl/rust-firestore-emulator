//! ProtoJSON for the `Write` and `Listen` streams: requests are only read, responses only written.

use std::collections::HashMap;

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    ser::{Error as _, SerializeMap},
};

use super::{
    Base64Bytes, DecodedBytes, ProtoInt32, UnsupportedMessageObject, commit::at_most_one,
    deserialize_null_default,
};
use crate::google::{
    firestore::v1::{
        BitSequence, BloomFilter, DocumentChange, DocumentDelete, DocumentRemove, ExistenceFilter,
        ListenRequest, ListenResponse, RequestOptions, StructuredQuery, Target, TargetChange,
        Write, WriteRequest, WriteResponse, listen_request,
        listen_response::ResponseType,
        target::{DocumentsTarget, QueryTarget, ResumeType, TargetType, query_target},
        target_change::TargetChangeType,
    },
    protobuf::{Int32Value, Timestamp},
    rpc::Status,
};

impl<'de> Deserialize<'de> for WriteRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct WriteRequestDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            database: String,
            #[serde(deserialize_with = "deserialize_null_default")]
            stream_id: String,
            #[serde(deserialize_with = "deserialize_null_default")]
            writes: Vec<Write>,
            stream_token: Option<DecodedBytes>,
            #[serde(deserialize_with = "deserialize_null_default")]
            labels: HashMap<String, String>,
            request_options: Option<UnsupportedMessageObject>,
        }
        let helper = WriteRequestDe::deserialize(deserializer)?;
        Ok(Self {
            database: helper.database,
            stream_id: helper.stream_id,
            writes: helper.writes,
            stream_token: helper.stream_token.map_or_else(Vec::new, |t| t.0.to_vec()),
            labels: helper.labels,
            request_options: helper.request_options.map(|_| RequestOptions::default()),
        })
    }
}

impl Serialize for WriteResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if !self.stream_id.is_empty() {
            map.serialize_entry("streamId", &self.stream_id)?;
        }
        if !self.stream_token.is_empty() {
            map.serialize_entry("streamToken", &Base64Bytes(&self.stream_token))?;
        }
        if !self.write_results.is_empty() {
            map.serialize_entry("writeResults", &self.write_results)?;
        }
        if let Some(time) = &self.commit_time {
            map.serialize_entry("commitTime", time)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ListenRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct ListenRequestDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            database: String,
            add_target: Option<Target>,
            remove_target: Option<ProtoInt32>,
            #[serde(deserialize_with = "deserialize_null_default")]
            labels: HashMap<String, String>,
            request_options: Option<UnsupportedMessageObject>,
        }
        let helper = ListenRequestDe::deserialize(deserializer)?;
        let target_change = at_most_one(
            "ListenRequest cannot specify both 'addTarget' and 'removeTarget'",
            [
                helper
                    .add_target
                    .map(listen_request::TargetChange::AddTarget),
                helper
                    .remove_target
                    .map(|id| listen_request::TargetChange::RemoveTarget(id.0)),
            ],
        )?;
        Ok(Self {
            database: helper.database,
            labels: helper.labels,
            request_options: helper.request_options.map(|_| RequestOptions::default()),
            target_change,
        })
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct DocumentsTargetDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            documents: Vec<String>,
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct QueryTargetDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            parent: String,
            structured_query: Option<StructuredQuery>,
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct TargetDe {
            query: Option<QueryTargetDe>,
            documents: Option<DocumentsTargetDe>,
            resume_token: Option<DecodedBytes>,
            read_time: Option<Timestamp>,
            target_id: Option<ProtoInt32>,
            #[serde(deserialize_with = "deserialize_null_default")]
            once: bool,
            expected_count: Option<ProtoInt32>,
        }
        let helper = TargetDe::deserialize(deserializer)?;
        let target_type = at_most_one(
            "Target cannot specify both 'query' and 'documents'",
            [
                helper.query.map(|query| {
                    TargetType::Query(QueryTarget {
                        parent:     query.parent,
                        query_type: query
                            .structured_query
                            .map(query_target::QueryType::StructuredQuery),
                    })
                }),
                helper.documents.map(|target| {
                    TargetType::Documents(DocumentsTarget {
                        documents: target.documents,
                    })
                }),
            ],
        )?;
        let resume_type = at_most_one(
            "Target cannot specify both 'resumeToken' and 'readTime'",
            [
                helper
                    .resume_token
                    .map(|token| ResumeType::ResumeToken(token.0.to_vec())),
                helper.read_time.map(ResumeType::ReadTime),
            ],
        )?;
        Ok(Self {
            target_id: helper.target_id.map_or(0, |id| id.0),
            once: helper.once,
            expected_count: helper.expected_count.map(|n| Int32Value { value: n.0 }),
            target_type,
            resume_type,
        })
    }
}

impl Serialize for ListenResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match &self.response_type {
            Some(ResponseType::TargetChange(change)) => {
                map.serialize_entry("targetChange", change)?;
            }
            Some(ResponseType::DocumentChange(change)) => {
                map.serialize_entry("documentChange", change)?;
            }
            Some(ResponseType::DocumentDelete(delete)) => {
                map.serialize_entry("documentDelete", delete)?;
            }
            Some(ResponseType::DocumentRemove(remove)) => {
                map.serialize_entry("documentRemove", remove)?;
            }
            Some(ResponseType::Filter(filter)) => map.serialize_entry("filter", filter)?,
            None => {}
        }
        map.end()
    }
}

impl Serialize for TargetChange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Cause<'a>(&'a Status);
        impl Serialize for Cause<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("code", &self.0.code)?;
                map.serialize_entry("message", &self.0.message)?;
                map.end()
            }
        }

        let mut map = serializer.serialize_map(None)?;
        let kind = TargetChangeType::try_from(self.target_change_type).map_err(S::Error::custom)?;
        if kind != TargetChangeType::NoChange {
            map.serialize_entry("targetChangeType", kind.as_str_name())?;
        }
        serialize_non_empty(&mut map, "targetIds", &self.target_ids)?;
        if let Some(cause) = &self.cause {
            map.serialize_entry("cause", &Cause(cause))?;
        }
        if !self.resume_token.is_empty() {
            map.serialize_entry("resumeToken", &Base64Bytes(&self.resume_token))?;
        }
        if let Some(time) = &self.read_time {
            map.serialize_entry("readTime", time)?;
        }
        map.end()
    }
}

impl Serialize for DocumentChange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if let Some(document) = &self.document {
            map.serialize_entry("document", document)?;
        }
        serialize_non_empty(&mut map, "targetIds", &self.target_ids)?;
        serialize_non_empty(&mut map, "removedTargetIds", &self.removed_target_ids)?;
        map.end()
    }
}

impl Serialize for DocumentDelete {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_gone(
            serializer,
            &self.document,
            &self.removed_target_ids,
            self.read_time.as_ref(),
        )
    }
}

impl Serialize for DocumentRemove {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_gone(
            serializer,
            &self.document,
            &self.removed_target_ids,
            self.read_time.as_ref(),
        )
    }
}

impl Serialize for ExistenceFilter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("targetId", &self.target_id)?;
        map.serialize_entry("count", &self.count)?;
        if let Some(names) = &self.unchanged_names {
            map.serialize_entry("unchangedNames", names)?;
        }
        map.end()
    }
}

impl Serialize for BloomFilter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if let Some(bits) = &self.bits {
            map.serialize_entry("bits", bits)?;
        }
        map.serialize_entry("hashCount", &self.hash_count)?;
        map.end()
    }
}

impl Serialize for BitSequence {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("bitmap", &Base64Bytes(&self.bitmap))?;
        map.serialize_entry("padding", &self.padding)?;
        map.end()
    }
}

fn serialize_non_empty<M: SerializeMap>(
    map: &mut M,
    key: &str,
    ids: &[i32],
) -> Result<(), M::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    map.serialize_entry(key, ids)
}

fn serialize_gone<S: Serializer>(
    serializer: S,
    document: &str,
    removed_target_ids: &[i32],
    read_time: Option<&Timestamp>,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("document", document)?;
    serialize_non_empty(&mut map, "removedTargetIds", removed_target_ids)?;
    if let Some(time) = read_time {
        map.serialize_entry("readTime", time)?;
    }
    map.end()
}
