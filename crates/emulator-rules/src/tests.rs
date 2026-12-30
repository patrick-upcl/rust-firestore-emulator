mod expressions;
mod hostile;
mod lookups;
mod queries;
mod structure;

use std::collections::BTreeMap;

use time::macros::datetime;

use crate::{
    Decision, Lookup, LookupBudget, LookupResult, Method, Outcome, Path, Request, RequestPath,
    Ruleset, Service, Value,
};

fn path(text: &str) -> Path {
    Path::new(text.trim_start_matches('/').split('/'))
}

/// `rules_version` 2 rules for Firestore; `body` is relative to the database's documents.
fn firestore_source(body: &str) -> String {
    format!(
        "rules_version = '2';\nservice cloud.firestore {{ match /databases/{{database}}/documents \
         {{\n{body}\n}} }}"
    )
}

fn firestore(body: &str) -> Ruleset {
    let source = firestore_source(body);
    Ruleset::parse(Service::Firestore, &source).unwrap_or_else(|err| panic!("{err}\n{source}"))
}

/// A signed-out request for a path below the documents of the default database.
fn request(method: Method, document: &str) -> Request {
    Request {
        method,
        path: RequestPath::exact(&path(&format!("databases/(default)/documents/{document}"))),
        auth: Value::Null,
        time: datetime!(2026-01-02 03:04:05.006 UTC),
        resource: Value::Null,
        new_resource: Value::Null,
        query: Value::Null,
    }
}

fn no_documents(_: &Lookup) -> LookupResult {
    LookupResult::Missing
}

fn decide(rules: &Ruleset, request: &Request) -> Decision {
    match rules.evaluate(request, &no_documents, &mut LookupBudget::single_document()) {
        Outcome::Decided(decision) => decision,
        Outcome::NeedsDocument(lookup) => panic!("unexpected lookup {lookup:?}"),
    }
}

fn allows(rules: &Ruleset, method: Method, document: &str) -> bool {
    decide(rules, &request(method, document)).allowed
}

/// Evaluates one condition: `"true"`, `"false"` or `"error"`.
fn outcome_of(condition: &str) -> String {
    let rules = firestore(&format!("match /t/{{id}} {{ allow get: if {condition}; }}"));
    let reason = decide(&rules, &request(Method::Get, "t/x")).reason;
    reason.split(' ').next().unwrap_or_default().to_owned()
}

fn load_error(source: &str) -> String {
    match Ruleset::parse(Service::Firestore, source) {
        Ok(_) => "loaded".to_owned(),
        Err(err) => err.to_string(),
    }
}

/// Documents by path below the default database.
fn documents(
    documents: impl IntoIterator<Item = (&'static str, Value)>,
) -> impl Fn(&Lookup) -> LookupResult {
    let documents: BTreeMap<_, _> = documents.into_iter().collect();
    move |lookup| {
        documents
            .get(&*lookup.segments[3..].join("/"))
            .map_or(LookupResult::Missing, |data| {
                LookupResult::Found(data.clone())
            })
    }
}
