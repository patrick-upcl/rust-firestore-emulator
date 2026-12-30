use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::Arc,
};

use axum::http::{HeaderMap, StatusCode, header};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use emulator_rules::{
    Lookup, LookupBudget, LookupResult, Method, Outcome, Path, Request, RequestPath, Ruleset,
    Service, Value, auth,
};
use serde::Deserialize;
use time::OffsetDateTime;

use crate::{
    Emulator,
    error::{Error, Result},
    object::Object,
};

/// The answer of [`Firestore::get`]. An error refuses the request.
pub type FirestoreResult = std::result::Result<Option<Value>, String>;

/// Reads the documents that rules ask for with `firestore.get()` and `firestore.exists()`.
pub trait Firestore: Send + Sync + 'static {
    /// Returns the fields of a document as a [`Value::Map`], or `None` when it does not exist.
    ///
    /// `path` is what the rule names: `databases`, a database id, `documents`, and then the
    /// document. `project` is the project that issued the caller's token.
    fn get<'a>(
        &'a self,
        project: Option<&'a str>,
        path: &'a [Arc<str>],
    ) -> Pin<Box<dyn Future<Output = FirestoreResult> + Send + 'a>>;
}

/// Who sends a request.
#[derive(Clone, Debug)]
pub(crate) enum Caller {
    /// Has full access.
    Owner,
    Client {
        /// The `request.auth` variable.
        auth:    Value,
        project: Option<String>,
    },
}

impl Caller {
    /// Reads the `Authorization` header. The signature and expiry of a token are not checked.
    pub(crate) fn from_headers(headers: &HeaderMap) -> Result<Self> {
        let Some(credentials) = headers.get(header::AUTHORIZATION) else {
            return Ok(Self::Client {
                auth:    Value::Null,
                project: None,
            });
        };
        let token = credentials.to_str().ok().and_then(|credentials| {
            let (scheme, token) = credentials.split_once(' ')?;
            let known = ["Firebase", "Bearer"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s));
            known.then_some(token.trim())
        });
        if token == Some("owner") {
            return Ok(Self::Owner);
        }
        token.and_then(Self::from_token).ok_or_else(|| {
            Error::new(
                StatusCode::UNAUTHORIZED,
                "The Authorization header holds neither 'owner' nor a Firebase ID token.",
            )
        })
    }

    fn from_token(token: &str) -> Option<Self> {
        let mut parts = token.split('.');
        let (Some(_), Some(payload), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let payload = BASE64_URL_SAFE_NO_PAD.decode(payload).ok()?;
        let payload: serde_json::Value = serde_json::from_slice(&payload).ok()?;
        let claim = |name| payload.get(name)?.as_str().filter(|text| !text.is_empty());
        Some(Self::Client {
            auth:    auth(claim("sub")?, json_value(&payload)),
            project: claim("aud").map(str::to_owned),
        })
    }
}

fn json_value(json: &serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(value) => Value::Bool(*value),
        serde_json::Value::Number(value) => match value.as_i64() {
            Some(value) => Value::Int(value),
            None => value.as_f64().map_or(Value::Null, Value::Float),
        },
        serde_json::Value::String(value) => value.as_str().into(),
        serde_json::Value::Array(items) => Value::list(items.iter().map(json_value)),
        serde_json::Value::Object(entries) => {
            Value::map(entries.iter().map(|(k, v)| (k.as_str(), json_value(v))))
        }
    }
}

fn string_map<'a>(entries: impl IntoIterator<Item = (&'a String, &'a String)>) -> Value {
    Value::map(
        entries
            .into_iter()
            .map(|(k, v)| (k.as_str(), v.as_str().into())),
    )
}

/// The `resource` variable: <https://firebase.google.com/docs/reference/security/storage#resource>.
fn resource(object: &Object) -> Value {
    let int = |value: usize| Value::Int(i64::try_from(value).unwrap_or(i64::MAX));
    let mut fields = vec![
        ("bucket", object.bucket.as_str().into()),
        ("crc32c", object.crc32c.as_str().into()),
        ("etag", object.etag().into()),
        ("generation", object.generation.into()),
        ("md5Hash", object.md5_hash.as_str().into()),
        ("metadata", string_map(&object.user.custom)),
        ("metageneration", object.metageneration.into()),
        ("name", object.name.as_str().into()),
        ("size", int(object.data.len())),
        ("timeCreated", object.time_created.into()),
        ("updated", object.updated.into()),
    ];
    let content = object.user.content.iter();
    fields.extend(content.map(|(&field, value)| (field, value.as_str().into())));
    Value::map(fields)
}

/// The loaded rules.
#[derive(Debug, Default)]
pub(crate) struct Rules {
    default:   Option<Arc<Ruleset>>,
    by_bucket: BTreeMap<String, Arc<Ruleset>>,
}

/// The body of `PUT /internal/setRules`.
#[derive(Debug, Deserialize)]
pub(crate) struct SetRules {
    rules: RulesFiles,
}

#[derive(Debug, Deserialize)]
struct RulesFiles {
    files: Vec<RulesFile>,
}

#[derive(Debug, Deserialize)]
struct RulesFile {
    #[serde(default)]
    name:     String,
    content:  String,
    /// The bucket the rules are for; every bucket without its own rules when left out.
    resource: Option<String>,
}

impl Rules {
    /// Parses a complete set of rules, which replaces the loaded ones.
    pub(crate) fn load(body: &[u8]) -> std::result::Result<Self, String> {
        let SetRules { rules } =
            serde_json::from_slice(body).map_err(|err| format!("Invalid request body: {err}"))?;
        if rules.files.is_empty() {
            return Err("'rules.files' is empty.".to_owned());
        }
        let mut loaded = Self::default();
        for file in rules.files {
            let ruleset = Ruleset::parse(Service::Storage, &file.content)
                .map_err(|err| format!("Error compiling rules:\n{}: {err}", file.name))?;
            let replaced = match file.resource {
                Some(bucket) => loaded.by_bucket.insert(bucket, Arc::new(ruleset)),
                None => loaded.default.replace(Arc::new(ruleset)),
            };
            if replaced.is_some() {
                return Err("Two files have rules for the same bucket.".to_owned());
            }
        }
        Ok(loaded)
    }

    fn for_bucket(&self, bucket: &str) -> Option<Arc<Ruleset>> {
        self.by_bucket
            .get(bucket)
            .or(self.default.as_ref())
            .cloned()
    }
}

/// One operation that rules decide.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Operation<'a> {
    pub(crate) method: Method,
    pub(crate) bucket: &'a str,
    /// The object, or for `list` the folder.
    pub(crate) path: &'a str,
    pub(crate) resource: Option<&'a Object>,
    pub(crate) new_resource: Option<&'a Object>,
    pub(crate) params: &'a HashMap<String, String>,
}

impl Emulator {
    /// Fails unless the rules allow the operation.
    pub(crate) async fn authorize(&self, caller: &Caller, operation: Operation<'_>) -> Result<()> {
        let Caller::Client { auth, project } = caller else {
            return Ok(());
        };
        let denied = |reason: &str| {
            Error::new(
                StatusCode::FORBIDDEN,
                format!("Permission denied: {reason}"),
            )
        };
        let ruleset = self.rules().for_bucket(operation.bucket);
        let ruleset = ruleset.ok_or_else(|| {
            denied(
                "no Storage rules are loaded for this bucket. Load them with PUT \
                 /internal/setRules and the body \
                 {\"rules\":{\"files\":[{\"name\":\"storage.rules\",\"content\":\"...\"}]}}, or \
                 send 'Authorization: Firebase owner'.",
            )
        })?;

        let path = ["b", operation.bucket, "o"].into_iter().chain(
            operation
                .path
                .split('/')
                .filter(|_| !operation.path.is_empty()),
        );
        let request = Request {
            method: operation.method,
            path: RequestPath::exact(&Path::new(path)),
            auth: auth.clone(),
            time: OffsetDateTime::now_utc(),
            resource: operation.resource.map_or(Value::Null, resource),
            new_resource: operation.new_resource.map_or(Value::Null, resource),
            query: string_map(operation.params),
        };
        let mut budget = LookupBudget::storage();
        let mut documents = BTreeMap::<Lookup, LookupResult>::new();
        loop {
            let loaded = |lookup: &Lookup| {
                let document = documents.get(lookup).cloned();
                document.unwrap_or(LookupResult::Pending)
            };
            let outcome = ruleset.evaluate(&request, &loaded, &mut budget);
            match outcome {
                Outcome::Decided(decision) if decision.allowed => return Ok(()),
                Outcome::Decided(decision) => return Err(denied(&decision.reason)),
                Outcome::NeedsDocument(lookup) => {
                    let document = self.firestore.get(project.as_deref(), &lookup.segments);
                    let result = match document.await {
                        Ok(Some(fields)) => LookupResult::Found(fields),
                        Ok(None) => LookupResult::Missing,
                        Err(message) => return Err(denied(&message)),
                    };
                    documents.insert(lookup, result);
                }
            }
        }
    }
}
