use std::{future::Future, pin::Pin, sync::Arc};

use emulator_database::{
    FirestoreProject,
    read_consistency::ReadConsistency,
    reference::{DocumentRef, RootRef},
};
use emulator_rules::{Path, Value};
use emulator_storage::{Firestore, FirestoreResult};
use googleapis::{
    FieldMap,
    google::{
        firestore::v1::{self, value::ValueType},
        protobuf::Timestamp,
    },
};
use time::OffsetDateTime;

/// Lets Storage rules read the documents of the Firestore emulator in this process.
pub(crate) struct ProjectDocuments(pub(crate) &'static FirestoreProject);

impl Firestore for ProjectDocuments {
    fn get<'a>(
        &'a self,
        project: Option<&'a str>,
        path: &'a [Arc<str>],
    ) -> Pin<Box<dyn Future<Output = FirestoreResult> + Send + 'a>> {
        Box::pin(self.document(project, path))
    }
}

impl ProjectDocuments {
    async fn document(&self, project: Option<&str>, path: &[Arc<str>]) -> FirestoreResult {
        let database = path.get(1).map_or("", |id| id);
        let root = match project {
            Some(project) => RootRef::try_new(project, database).map_err(|err| err.to_string())?,
            // A bucket does not say which project it belongs to.
            None => {
                let mut roots = self.0.database_names().await;
                roots.retain(|root| *root.database_id == *database);
                match roots.len() {
                    0 => return Ok(None),
                    1 => roots.remove(0),
                    _ => {
                        return Err(format!(
                            "the caller has no token that names a project, and several projects \
                             have a Firestore database '{database}'."
                        ));
                    }
                }
            }
        };
        let name: DocumentRef = format!("projects/{}/{}", root.project_id, path.join("/"))
            .parse()
            .map_err(|err| format!("{err}"))?;
        let Some(database) = self.0.get_existing_database(&root).await else {
            return Ok(None);
        };
        // Reading at a time takes no locks, so that a transaction cannot hold up an upload.
        let document = database
            .get_doc(&name, ReadConsistency::ReadTime(Timestamp::now()))
            .await
            .map_err(|err| err.to_string())?;
        document
            .map(|document| fields(&document.fields))
            .transpose()
    }
}

fn fields(fields: &FieldMap) -> Result<Value, String> {
    let entries: Result<Vec<_>, String> = fields
        .iter()
        .map(|(name, field)| Ok((name.to_string(), value(field)?)))
        .collect();
    entries.map(Value::map)
}

fn value(value: &v1::Value) -> Result<Value, String> {
    let list = |items: &[v1::Value]| -> Result<_, String> {
        let items: Result<Vec<_>, _> = items.iter().map(self::value).collect();
        items.map(Value::list)
    };
    Ok(match &value.value_type {
        None | Some(ValueType::NullValue(_)) => Value::Null,
        Some(ValueType::BooleanValue(value)) => Value::Bool(*value),
        Some(ValueType::IntegerValue(value)) => Value::Int(*value),
        Some(ValueType::DoubleValue(value)) => Value::Float(*value),
        Some(ValueType::TimestampValue(value)) => {
            Value::Timestamp(OffsetDateTime::try_from(*value).map_err(|err| err.to_string())?)
        }
        Some(ValueType::StringValue(value)) => value.as_str().into(),
        Some(ValueType::BytesValue(value)) => Value::Bytes(value.as_ref().into()),
        Some(ValueType::ReferenceValue(name)) => {
            // Paths in rules start at `databases`.
            Value::Path(Path::new(name.split('/').skip(2)))
        }
        Some(ValueType::GeoPointValue(value)) => Value::LatLng {
            latitude:  value.latitude,
            longitude: value.longitude,
        },
        Some(ValueType::ArrayValue(array)) => list(&array.values)?,
        Some(ValueType::MapValue(map)) => match (map.as_fields(), map.as_vector_arc()) {
            (Some(map), _) => fields(map)?,
            (None, vector) => Value::map([
                ("__type__", "__vector__".into()),
                (
                    "value",
                    Value::list(vector.into_iter().flat_map(|v| v.iter().map(|&n| n.into()))),
                ),
            ]),
        },
        Some(
            ValueType::FieldReferenceValue(_)
            | ValueType::VariableReferenceValue(_)
            | ValueType::FunctionValue(_)
            | ValueType::PipelineValue(_),
        ) => return Err("the document holds a value that cannot be stored.".to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use emulator_database::{FirestoreConfig, FirestoreProject, reference::DocumentRef};
    use emulator_rules::{
        LookupBudget, LookupResult, Method, Outcome, Path, Request, RequestPath, Ruleset, Service,
        Value,
    };
    use googleapis::{
        FieldMap, fields,
        google::{
            firestore::v1::{self, value::ValueType},
            protobuf::Timestamp,
            r#type::LatLng,
        },
    };
    use time::OffsetDateTime;

    use super::ProjectDocuments;

    async fn project(documents: &[(&str, FieldMap)]) -> ProjectDocuments {
        let project = FirestoreProject::new(FirestoreConfig::default());
        let project: &'static FirestoreProject = Box::leak(Box::new(project));
        for (name, fields) in documents {
            let name: DocumentRef = name.parse().unwrap();
            let database = project.database(&name.collection_ref.root_ref).await;
            let update = database.update_doc(&name, fields.clone(), None, None, None);
            update.await.unwrap();
        }
        ProjectDocuments(project)
    }

    fn path(path: &str) -> Vec<std::sync::Arc<str>> {
        path.split('/').map(Into::into).collect()
    }

    #[tokio::test]
    async fn finds_the_project() {
        let user = "databases/(default)/documents/users/alice";
        let one = project(&[(&format!("projects/p1/{user}"), fields!({ "a": 1 }))]).await;
        for (project, name, found) in [
            (Some("p1"), user, true),
            (None, user, true),
            (Some("p2"), user, false),
            (None, "databases/other/documents/users/alice", false),
            (None, "databases/(default)/documents/users/bob", false),
        ] {
            let document = one.document(project, &path(name)).await.unwrap();
            assert_eq!(document.is_some(), found, "{project:?} {name}");
        }

        let two = project(&[
            (&format!("projects/p1/{user}"), fields!({ "a": 1 })),
            (&format!("projects/p2/{user}"), fields!({ "a": 1 })),
        ])
        .await;
        assert!(two.document(None, &path(user)).await.is_err());
        assert!(two.document(Some("p2"), &path(user)).await.is_ok());
        // Claims come from clients.
        assert!(two.document(Some("a/b c"), &path(user)).await.is_err());
    }

    #[tokio::test]
    async fn rules_see_every_type() {
        let name = "projects/p/databases/(default)/documents/users/alice";
        let point = LatLng {
            latitude:  1.5,
            longitude: -2.5,
        };
        let point = v1::Value {
            value_type: Some(ValueType::GeoPointValue(point)),
        };
        let time = Timestamp {
            seconds: 1_600_000_000,
            nanos:   0,
        };
        let fields = fields!({
            "null": (v1::Value::null()),
            "bool": true,
            "int": 7,
            "float": 7.5,
            "string": "text",
            "bytes": (v1::Value::bytes(b"abc".to_vec())),
            "time": (v1::Value::timestamp(time)),
            "ref": (v1::Value::reference(name.to_owned())),
            "point": (point),
            "list": [1, "a"],
            "map": { "a": { "b": 1 } },
        });
        let documents = project(&[(name, fields)]).await;
        let lookup = path("databases/(default)/documents/users/alice");
        let data = documents.document(Some("p"), &lookup).await.unwrap();
        let data = data.unwrap();

        for condition in [
            "d.null == null",
            "d.bool == true",
            "d.int is int && d.int == 7",
            "d.float is float && d.float == 7.5",
            "d.string == 'text'",
            "d.bytes == b'abc'",
            "d.time == timestamp.value(1600000000000)",
            "d.ref == /databases/(default)/documents/users/alice",
            "d.point.latitude() == 1.5 && d.point.longitude() == -2.5",
            "d.list == [1, 'a']",
            "d.map.a.b == 1",
            "d.keys().size() == 11",
        ] {
            let rules = format!(
                "service firebase.storage {{ match /b/{{b}}/o/{{name}} {{ function data() {{
                   return firestore.get(/databases/(default)/documents/users/alice).data; }}
                   function check(d) {{ return {condition}; }}
                   allow get: if check(data()); }} }}"
            );
            let rules = Ruleset::parse(Service::Storage, &rules).unwrap();
            let request = Request {
                method: Method::Get,
                path: RequestPath::exact(&Path::new(["b", "b", "o", "x"])),
                auth: Value::Null,
                time: OffsetDateTime::UNIX_EPOCH,
                resource: Value::Null,
                new_resource: Value::Null,
                query: Value::Null,
            };
            let found = |_: &_| LookupResult::Found(data.clone());
            let outcome = rules.evaluate(&request, &found, &mut LookupBudget::storage());
            assert!(
                matches!(&outcome, Outcome::Decided(decision) if decision.allowed),
                "{condition}: {outcome:?}"
            );
        }
    }
}
