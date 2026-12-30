//! ProtoJSON for `BatchGetDocuments` and `Commit`: requests are only read, responses only written.

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, Error as _},
    ser::SerializeMap,
};

use super::{
    Base64Bytes, DecodedBytes, ParsedConsistency, UnsupportedMessageObject,
    deserialize_null_default, parse_consistency_selector,
};
use crate::{
    field_map::FieldMap,
    google::{
        firestore::v1::{
            ArrayValue, BatchGetDocumentsRequest, BatchGetDocumentsResponse, CommitRequest,
            CommitResponse, Document, DocumentMask, DocumentTransform, Precondition,
            RequestOptions, TransactionOptions, Value, Write, WriteResult,
            batch_get_documents_request, batch_get_documents_response,
            document_transform::{
                FieldTransform,
                field_transform::{ServerValue, TransformType},
            },
            write,
        },
        protobuf::Timestamp,
    },
};

/// Returns the only one of `options` that is set.
pub(super) fn at_most_one<T, E: de::Error>(
    message: &str,
    options: impl IntoIterator<Item = Option<T>>,
) -> Result<Option<T>, E> {
    let mut set = options.into_iter().flatten();
    match (set.next(), set.next()) {
        (_, Some(_)) => Err(E::custom(message)),
        (one, None) => Ok(one),
    }
}

impl<'de> Deserialize<'de> for BatchGetDocumentsRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct BatchGetDocumentsRequestDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            database: String,
            #[serde(deserialize_with = "deserialize_null_default")]
            documents: Vec<String>,
            mask: Option<DocumentMask>,
            transaction: Option<DecodedBytes>,
            new_transaction: Option<UnsupportedMessageObject>,
            read_time: Option<Timestamp>,
            request_options: Option<UnsupportedMessageObject>,
        }
        use batch_get_documents_request::ConsistencySelector;

        let helper = BatchGetDocumentsRequestDe::deserialize(deserializer)?;
        let consistency_selector = parse_consistency_selector(
            "BatchGetDocumentsRequest",
            helper.read_time,
            helper.transaction,
            helper.new_transaction,
        )?
        .map(|selector| match selector {
            ParsedConsistency::ReadTime(time) => ConsistencySelector::ReadTime(time),
            ParsedConsistency::Transaction(id) => ConsistencySelector::Transaction(id),
            ParsedConsistency::NewTransaction => {
                ConsistencySelector::NewTransaction(TransactionOptions::default())
            }
        });
        Ok(Self {
            database: helper.database,
            documents: helper.documents,
            mask: helper.mask,
            request_options: helper.request_options.map(|_| RequestOptions::default()),
            consistency_selector,
        })
    }
}

impl Serialize for BatchGetDocumentsResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match &self.result {
            Some(batch_get_documents_response::Result::Found(doc)) => {
                map.serialize_entry("found", doc)?;
            }
            Some(batch_get_documents_response::Result::Missing(name)) => {
                map.serialize_entry("missing", name)?;
            }
            None => {}
        }
        if !self.transaction.is_empty() {
            map.serialize_entry("transaction", &Base64Bytes(&self.transaction))?;
        }
        if let Some(time) = &self.read_time {
            map.serialize_entry("readTime", time)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for CommitRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct CommitRequestDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            database: String,
            #[serde(deserialize_with = "deserialize_null_default")]
            writes: Vec<Write>,
            transaction: Option<DecodedBytes>,
            request_options: Option<UnsupportedMessageObject>,
        }
        let helper = CommitRequestDe::deserialize(deserializer)?;
        Ok(Self {
            database: helper.database,
            writes: helper.writes,
            transaction: helper.transaction.map_or_else(Vec::new, |id| id.0.to_vec()),
            request_options: helper.request_options.map(|_| RequestOptions::default()),
        })
    }
}

impl Serialize for CommitResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if !self.write_results.is_empty() {
            map.serialize_entry("writeResults", &self.write_results)?;
        }
        if let Some(time) = &self.commit_time {
            map.serialize_entry("commitTime", time)?;
        }
        map.end()
    }
}

impl Serialize for WriteResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if let Some(time) = &self.update_time {
            map.serialize_entry("updateTime", time)?;
        }
        if !self.transform_results.is_empty() {
            map.serialize_entry("transformResults", &self.transform_results)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Write {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// `Document` itself ignores unknown fields, which would hide mistakes in written data.
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct UpdateDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            name: String,
            #[serde(deserialize_with = "deserialize_null_default")]
            fields: FieldMap,
            create_time: Option<Timestamp>,
            update_time: Option<Timestamp>,
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct WriteDe {
            update: Option<UpdateDe>,
            delete: Option<String>,
            verify: Option<String>,
            transform: Option<DocumentTransform>,
            update_mask: Option<DocumentMask>,
            #[serde(deserialize_with = "deserialize_null_default")]
            update_transforms: Vec<FieldTransform>,
            current_document: Option<Precondition>,
        }
        let helper = WriteDe::deserialize(deserializer)?;
        let operation = at_most_one(
            "Write cannot specify more than one operation",
            [
                helper.update.map(|doc| {
                    write::Operation::Update(Document {
                        name: doc.name,
                        fields: doc.fields,
                        create_time: doc.create_time,
                        update_time: doc.update_time,
                    })
                }),
                helper.delete.map(write::Operation::Delete),
                helper.verify.map(write::Operation::Verify),
                helper.transform.map(write::Operation::Transform),
            ],
        )?;
        Ok(Self {
            update_mask: helper.update_mask,
            update_transforms: helper.update_transforms,
            current_document: helper.current_document,
            operation,
        })
    }
}

impl<'de> Deserialize<'de> for DocumentTransform {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct DocumentTransformDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            document: String,
            #[serde(deserialize_with = "deserialize_null_default")]
            field_transforms: Vec<FieldTransform>,
        }
        let helper = DocumentTransformDe::deserialize(deserializer)?;
        Ok(Self {
            document: helper.document,
            field_transforms: helper.field_transforms,
        })
    }
}

impl<'de> Deserialize<'de> for FieldTransform {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum ServerValueDe {
            Name(String),
            Number(i32),
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default, deny_unknown_fields)]
        struct FieldTransformDe {
            #[serde(deserialize_with = "deserialize_null_default")]
            field_path: String,
            set_to_server_value: Option<ServerValueDe>,
            increment: Option<Value>,
            maximum: Option<Value>,
            minimum: Option<Value>,
            append_missing_elements: Option<ArrayValue>,
            remove_all_from_array: Option<ArrayValue>,
        }
        let helper = FieldTransformDe::deserialize(deserializer)?;
        let server_value = helper
            .set_to_server_value
            .map(|value| {
                match value {
                    ServerValueDe::Name(name) => ServerValue::from_str_name(&name),
                    ServerValueDe::Number(number) => ServerValue::try_from(number).ok(),
                }
                .ok_or_else(|| D::Error::custom("unknown setToServerValue"))
            })
            .transpose()?;
        let transform_type = at_most_one(
            "FieldTransform cannot specify more than one transform",
            [
                server_value.map(|value| TransformType::SetToServerValue(value as i32)),
                helper.increment.map(TransformType::Increment),
                helper.maximum.map(TransformType::Maximum),
                helper.minimum.map(TransformType::Minimum),
                helper
                    .append_missing_elements
                    .map(TransformType::AppendMissingElements),
                helper
                    .remove_all_from_array
                    .map(TransformType::RemoveAllFromArray),
            ],
        )?;
        Ok(Self {
            field_path: helper.field_path,
            transform_type,
        })
    }
}
