# emulator-rules

## Overview
Standalone engine for [Firebase Security Rules](https://firebase.google.com/docs/rules/rules-language), written from the public documentation and shared by Cloud Firestore and Cloud Storage. It loads rules text into a checked `Ruleset` and decides single operations. It performs no I/O, holds no locks, and depends on no other workspace crate. Design: [docs/designs/security-rules-web-sdk-and-storage.md](../../docs/designs/security-rules-web-sdk-and-storage.md).

```rust
use emulator_rules::{
    LookupBudget, LookupResult, Method, Outcome, Path, Request, RequestPath, Ruleset, Service,
    Value, auth, document,
};

let rules = Ruleset::parse(
    Service::Firestore,
    "rules_version = '2';
     service cloud.firestore {
       match /databases/{database}/documents/notes/{note} {
         allow get: if resource.data.owner == request.auth.uid;
       }
     }",
)?;

let path = Path::new(["databases", "(default)", "documents", "notes", "n1"]);
let request = Request {
    method: Method::Get,
    path: RequestPath::exact(&path),
    auth: auth("alice", Value::map([("sub", "alice".into())])),
    time: time::OffsetDateTime::now_utc(),
    resource: document(&path, Value::map([("owner", "alice".into())])),
    new_resource: Value::Null,
    query: Value::Null,
};
let no_documents = |_: &_| LookupResult::Missing;
let outcome = rules.evaluate(&request, &no_documents, &mut LookupBudget::single_document());
assert!(matches!(outcome, Outcome::Decided(decision) if decision.allowed));
# Ok::<(), emulator_rules::LoadError>(())
```

## Not Supported
Refused when the rules are loaded, with line and column:

- `hashing.*`, `is constraint`, and `bind()` on anything but a path literal.
- In regular expressions: `\C`, `\B`, octal escapes, and Unicode *scripts* such as `\p{Greek}` (general categories work). RE2 itself has no look-around and no back-references.
- Properties of `request`, and of a Firestore `resource`, that the documentation does not list.

In queries, only `==`, `<`, `<=`, `>`, `>=` and `array-contains` filters prove something to a rule. Conditions that need `!=` or `not-in` deny.

## Subdirectories & Boundaries
- `src`: [./src/README.md](./src/README.md) - Parser, checker, evaluator, and RE2 translation.
