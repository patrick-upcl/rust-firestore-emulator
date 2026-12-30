use googletest::prelude::*;

use super::{documents, firestore, path, request};
use crate::{
    Decision, Lookup, LookupBudget, LookupResult, Method, Outcome, Request, RequestPath, Ruleset,
    Service, Value, auth, document,
};

fn allowed(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Decided(Decision { allowed: true, .. }))
}

fn write_request() -> Request {
    let mut request = request(Method::Update, "stories/s1");
    let story = path("databases/(default)/documents/stories/s1");
    request.auth = auth("alice", Value::map([("admin", true.into())]));
    request.resource = document(&story, Value::map([("title", "old".into())]));
    request.new_resource = document(&story, Value::map([("title", "new".into())]));
    request
}

/// Runs a condition for a write by alice, who has a document in `users`.
fn check(condition: &str) -> bool {
    let rules = firestore(&format!(
        "match /stories/{{id}} {{ allow write: if {condition}; }}"
    ));
    let documents = documents([("users/alice", Value::map([("role", "editor".into())]))]);
    let mut budget = LookupBudget::single_document();
    allowed(&rules.evaluate(&write_request(), &documents, &mut budget))
}

// https://firebase.google.com/docs/firestore/security/rules-conditions#access_other_documents and
// https://firebase.google.com/docs/reference/rules/rules.firestore
#[googletest::gtest]
fn reads_other_documents() {
    for (condition, expected) in [
        (
            "exists(/databases/$(database)/documents/users/$(request.auth.uid))",
            true,
        ),
        ("exists(/databases/$(database)/documents/users/bob)", false),
        (
            "get(/databases/$(database)/documents/users/$(request.auth.uid)).data.role == 'editor'",
            true,
        ),
        (
            "get(/databases/$(database)/documents/users/alice).id == 'alice'",
            true,
        ),
        (
            "get(/databases/$(database)/documents/users/bob) == null",
            true,
        ),
        (
            "get(/databases/$(database)/documents/users/bob).data.role != 'x'",
            false,
        ),
        (
            "existsAfter(/databases/$(database)/documents/users/alice)",
            true,
        ),
        (
            "getAfter(/databases/$(database)/documents/users/bob) == null",
            true,
        ),
        // Not documents of this database: an error, not a missing document.
        ("!exists(/databases/other/documents/users/alice)", false),
        ("!exists(/databases/$(database)/documents/users)", false),
        ("!exists(/users/alice)", false),
        ("!exists('users/alice')", false),
        (
            "resource['__name__'] == /databases/(default)/documents/stories/$(resource.id)",
            true,
        ),
        (
            "resource.data.title == 'old' && request.resource.data.title == 'new'",
            true,
        ),
        (
            "request.resource.data.diff(resource.data).affectedKeys().hasOnly(['title'])",
            true,
        ),
        ("request.auth.token.admin", true),
    ] {
        expect_that!(check(condition), eq(expected), "{condition}");
    }
}

#[googletest::gtest]
fn asks_for_documents_that_are_not_loaded() {
    let rules = firestore(
        "match /stories/{id} {
           allow write: if exists(/databases/$(database)/documents/a/b) || true;
         }",
    );
    let mut budget = LookupBudget::single_document();
    let pending = |_: &Lookup| LookupResult::Pending;
    // Not absorbed by `|| true`: the caller must get the chance to load the document.
    let Outcome::NeedsDocument(lookup) = rules.evaluate(&write_request(), &pending, &mut budget)
    else {
        panic!("expected a lookup");
    };
    expect_that!(
        lookup.segments.join("/"),
        eq("databases/(default)/documents/a/b")
    );
    expect_false!(lookup.after);
    let missing = |_: &Lookup| LookupResult::Missing;
    expect_true!(allowed(&rules.evaluate(
        &write_request(),
        &missing,
        &mut budget
    )));
}

fn exists_calls(documents: std::ops::Range<usize>) -> String {
    let calls: Vec<_> = documents
        .map(|i| format!("!exists(/databases/$(database)/documents/a/d{i})"))
        .collect();
    calls.join(" && ")
}

// https://firebase.google.com/docs/firestore/security/rules-structure#security_rule_limits
#[googletest::gtest]
fn limits_lookups_per_request() {
    expect_true!(check(&exists_calls(0..10)));
    expect_false!(check(&exists_calls(0..11)));
    // An exceeded limit denies, whatever else the condition says.
    expect_false!(check(&format!("({}) || true", exists_calls(0..11))));
    // The same document again is free.
    expect_true!(check(&format!(
        "{} && {}",
        exists_calls(0..10),
        exists_calls(0..10)
    )));
}

#[googletest::gtest]
fn limits_lookups_per_batch() {
    let evaluate = |rules: &Ruleset, budget: &mut LookupBudget| {
        allowed(&rules.evaluate(&write_request(), &documents([]), budget))
    };
    let rules = |calls| {
        firestore(&format!(
            "match /stories/{{id}} {{ allow write: if {}; }}",
            exists_calls(calls)
        ))
    };
    let mut budget = LookupBudget::multi_document();
    expect_true!(evaluate(&rules(0..10), &mut budget));
    expect_true!(evaluate(&rules(10..20), &mut budget));
    expect_true!(evaluate(&rules(0..10), &mut budget));
    expect_false!(evaluate(&rules(20..21), &mut budget));
    expect_false!(evaluate(&rules(0..11), &mut LookupBudget::multi_document()));
}

// https://firebase.google.com/docs/storage/security/rules-conditions#enhance_with_firestore
#[googletest::gtest]
fn storage_reads_firestore() {
    let rules = Ruleset::parse(
        Service::Storage,
        "service firebase.storage { match /b/{bucket}/o { match /users/{club}/{file} {
           allow get: if club in
             \
         firestore.get(/databases/(default)/documents/users/$(request.auth.uid)).data.memberships;
           allow delete: if !firestore.exists(/databases/(default)/documents/a/1)
             && !firestore.exists(/databases/(default)/documents/a/2)
             && !firestore.exists(/databases/(default)/documents/a/3);
         } } }",
    )
    .unwrap();
    let documents = documents([(
        "users/alice",
        Value::map([("memberships", Value::list(["chess".into()]))]),
    )]);
    let mut request = write_request();
    for (method, object, expected) in [
        (Method::Get, "users/chess/a", true),
        (Method::Get, "users/golf/a", false),
        // More than the two documents that a Storage rule may read.
        (Method::Delete, "users/chess/a", false),
    ] {
        request.method = method;
        request.path = RequestPath::exact(&path(&format!("b/bucket/o/{object}")));
        let outcome = rules.evaluate(&request, &documents, &mut LookupBudget::storage());
        expect_that!(allowed(&outcome), eq(expected), "{object}");
    }
}
