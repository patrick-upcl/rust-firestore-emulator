use googletest::prelude::*;
use rstest::rstest;

use super::{allows, decide, firestore, load_error, path, request};
use crate::{LoadError, Method, RequestPath, Ruleset, Service, Value};

const METHODS: [Method; 5] = [
    Method::Get,
    Method::List,
    Method::Create,
    Method::Update,
    Method::Delete,
];

/// Puts `body` on line 2.
fn wrap(version: u8, body: &str) -> String {
    format!(
        "rules_version = '{version}'; service cloud.firestore {{ match \
         /databases/{{db}}/documents {{\n{body}\n}} }}"
    )
}

// https://firebase.google.com/docs/firestore/security/rules-structure#granular_operations
#[googletest::gtest]
#[rstest]
#[case("read", [true, true, false, false, false])]
#[case("write", [false, false, true, true, true])]
#[case("get", [true, false, false, false, false])]
#[case("list", [false, true, false, false, false])]
#[case("create", [false, false, true, false, false])]
#[case("update", [false, false, false, true, false])]
#[case("delete", [false, false, false, false, true])]
#[case("get, delete", [true, false, false, false, true])]
fn methods(#[case] allowed: &str, #[case] expected: [bool; 5]) {
    let rules = firestore(&format!("match /a/{{b}} {{ allow {allowed}; }}"));
    expect_that!(METHODS.map(|m| allows(&rules, m, "a/b")), eq(expected));
}

#[test]
fn denies_without_a_matching_statement() {
    let rules = firestore("match /a/{b} { allow read; }");
    let decision = decide(&rules, &request(Method::Get, "x/y"));
    assert!(!decision.allowed);
    assert_eq!(decision.reason, "no matching allow statement for 'get'");
}

#[test]
fn reasons_name_statement_and_failing_expression() {
    let rules = firestore(
        "match /a/{b} {\n  allow get: if false;\n  allow get: if 1 == 1 && request.auth.uid == \
         b;\n}",
    );
    assert_eq!(
        decide(&rules, &request(Method::Get, "a/b")).reason,
        "false for 'get' @ L4:3, error for 'get' @ L5:3: L5:39 A null has no property 'uid'."
    );
}

// https://firebase.google.com/docs/firestore/security/rules-structure#overlapping_match_statements
#[test]
fn any_matching_statement_can_allow() {
    let rules = firestore(
        "match /cities/{city} { allow read, write: if false; }
         match /cities/{document=**} { allow read, write: if true; }",
    );
    assert!(allows(&rules, Method::Get, "cities/SF"));
}

// https://firebase.google.com/docs/firestore/security/rules-structure#hierarchical_data
#[googletest::gtest]
fn rules_do_not_cascade() {
    let rules = firestore(
        "match /cities/{city} { allow read; match /landmarks/{landmark} { allow write; } }",
    );
    expect_true!(allows(&rules, Method::Get, "cities/SF"));
    expect_false!(allows(&rules, Method::Get, "cities/SF/landmarks/tower"));
    expect_true!(allows(&rules, Method::Create, "cities/SF/landmarks/tower"));
    expect_false!(allows(&rules, Method::Get, "cities"));
}

// https://firebase.google.com/docs/firestore/security/rules-structure#recursive_wildcards
#[googletest::gtest]
#[rstest]
#[case::v1_below(1, "/cities/{document=**}", "cities/SF", true)]
#[case::v1_deep(1, "/cities/{document=**}", "cities/SF/landmarks/tower", true)]
#[case::v1_not_empty(1, "/cities/{city}/{document=**}", "cities/SF", false)]
#[case::v1_subcollection(1, "/cities/{city}/{document=**}", "cities/SF/landmarks/tower", true)]
#[case::v2_empty(2, "/cities/{city}/{document=**}", "cities/SF", true)]
#[case::v2_group_root(2, "/{path=**}/songs/{song}", "songs/a", true)]
#[case::v2_group_nested(2, "/{path=**}/songs/{song}", "artists/x/songs/a", true)]
#[case::v2_group_deeper(2, "/{path=**}/songs/{song}", "songs/a/lines/b", false)]
#[case::v2_group_twice(2, "/{path=**}/songs/{song}", "songs/a/songs/b", true)]
fn recursive_wildcards(
    #[case] version: u8,
    #[case] pattern: &str,
    #[case] document: &str,
    #[case] expected: bool,
) {
    let source = wrap(version, &format!("match {pattern} {{ allow read; }}"));
    let rules = Ruleset::parse(Service::Firestore, &source).unwrap();
    expect_that!(allows(&rules, Method::Get, document), eq(expected));
}

#[googletest::gtest]
fn wildcard_values() {
    let rules = firestore(
        "match /cities/{city}/{rest=**} {
           allow get: if city == 'SF' && rest == /landmarks/tower && rest[1] == 'tower';
           allow update: if rest == path('a/b');
         }",
    );
    expect_true!(allows(&rules, Method::Get, "cities/SF/landmarks/tower"));
    expect_false!(allows(&rules, Method::Get, "cities/LA/landmarks/tower"));
    expect_false!(allows(&rules, Method::Update, "cities/SF"));
}

#[googletest::gtest]
fn functions_see_the_scope_they_are_defined_in() {
    let rules = firestore(
        "function later() { return isX(database); }
         function isX(v) { return v == 'x'; }
         match /a/{id} {
           function idIs(id2) { let same = id == id2; return same && isDefault(); }
           function isDefault() { return database == '(default)'; }
           allow get: if idIs('b');
           allow create: if later();
           match /c/{id} { allow get: if id == 'd' && idIs('b'); }
         }",
    );
    expect_true!(allows(&rules, Method::Get, "a/b"));
    expect_false!(allows(&rules, Method::Get, "a/c"));
    expect_false!(allows(&rules, Method::Create, "a/b"));
    expect_true!(allows(&rules, Method::Get, "a/b/c/d"));
}

/// The documentation places functions in the service; before the service is common in practice.
#[test]
fn functions_outside_match_statements() {
    let source = "function outer() { return true; } service cloud.firestore {
        function inner() { return outer(); } match /{a=**} { allow read: if inner(); } }";
    let rules = Ruleset::parse(Service::Firestore, source).unwrap();
    assert!(allows(&rules, Method::Get, "a/b"));
}

#[test]
fn accepts_comments_missing_semicolons_and_version_1_by_default() {
    let source = "// comment\nservice cloud.firestore { /* a\nb */ match /a/{b} {
        function yes() { return true }
        allow read: if yes() // no semicolon
        allow write
    } }";
    Ruleset::parse(Service::Firestore, source).unwrap();
}

/// `request.resource` exists "on write requests only".
/// <https://firebase.google.com/docs/reference/rules/rules.firestore.Request#resource>
#[googletest::gtest]
fn new_resource_is_only_there_for_writes() {
    let rules = firestore("match /a/{b} { allow read, write: if request.resource == null; }");
    expect_false!(allows(&rules, Method::Get, "a/b"));
    expect_true!(allows(&rules, Method::Delete, "a/b"));
}

fn storage(version: u8, object: &str, method: Method, body: &str) -> bool {
    let source = format!(
        "rules_version = '{version}'; service firebase.storage {{ match /b/{{bucket}}/o {{ {body} \
         }} }}"
    );
    let rules = Ruleset::parse(Service::Storage, &source).unwrap();
    let mut request = request(method, "");
    request.path = RequestPath::exact(&path(&format!("b/my-bucket/o/{object}")));
    request.new_resource = Value::map([("size", 5.into()), ("contentType", "image/png".into())]);
    request.query = Value::map([("userId", "me".into())]);
    decide(&rules, &request).allowed
}

// https://firebase.google.com/docs/storage/security/rules-conditions
#[googletest::gtest]
fn storage_rules() {
    let body = "match /images/{image} {
        allow write: if request.resource.size < 5 * 1024 * 1024
            && request.resource.contentType.matches('image/.*')
            && image.size() < 32 && bucket == 'my-bucket' && request.params.userId == 'me';
        allow read;
    }";
    expect_true!(storage(2, "images/a.png", Method::Create, body));
    expect_false!(storage(2, "other/a.png", Method::Create, body));
    // "list Security Rules operations [...] are only available in [...] Version 2":
    // https://firebase.google.com/docs/storage/security/core-syntax#granular_operations
    expect_true!(storage(2, "images/a", Method::List, body));
    expect_true!(storage(1, "images/a", Method::Get, body));
    expect_false!(storage(1, "images/a", Method::List, body));
}

#[googletest::gtest]
#[rstest]
#[case::method("match /a/{b} { allow raed; }", "L2:22 Unknown method 'raed'.")]
#[case::variable(
    "match /a/{b} { allow read: if nope; }",
    "L2:31 Unknown variable 'nope'."
)]
#[case::function("match /a/{b} { allow read: if f(); }", "L2:31 Unknown function 'f'.")]
#[case::built_in_method(
    "match /a/{b} { allow read: if b.startsWith('a'); }",
    "L2:33 Unknown method 'startsWith'."
)]
#[case::type_name(
    "match /a/{b} { allow read: if b is text; }",
    "L2:33 Unknown type 'text'."
)]
#[case::property(
    "match /a/{b} { allow read: if request.user == 1; }",
    "L2:38 Unknown property 'user' of 'request'."
)]
#[case::resource_property(
    "match /a/{b} { allow read: if request.resource.name == 1; }",
    "L2:47 Unknown property 'name' of 'resource'."
)]
#[case::arguments(
    "function f(a) { return a; } match /a/{b} { allow read: if f(); }",
    "L2:59 'f' takes 1 argument(s), found 0."
)]
#[case::method_arguments(
    "match /a/{b} { allow read: if b.size(1) == 1; }",
    "L2:33 'size' takes 0 argument(s), found 1."
)]
#[case::invalid_pattern(
    // The language page uses this pattern in an example, but it is not valid RE2.
    "match /a/{b} { allow read: if b.matches('*.png'); }",
    "L2:41 Invalid regular expression '*.png': nothing to repeat before '*'"
)]
#[case::hashing(
    "match /a/{b} { allow read: if hashing.md5(b) == b'a'; }",
    "L2:39 'hashing.md5' is not supported by this emulator."
)]
#[case::other_service(
    "match /a/{b} { allow read: if firestore.exists(/a/b); }",
    "L2:41 'firestore.exists' is only available in 'service firebase.storage'."
)]
#[case::recursion(
    "function f() { return g(); } function g() { return f(); } match /a/{b} { allow read: if f(); \
     }",
    "L2:52 Recursive call of 'f' is not allowed."
)]
#[case::duplicate_function(
    "function f() { return 1; } function f() { return 2; }",
    "L2:37 Function 'f' is already defined."
)]
#[case::built_in_name("function get(a) { return a; }", "L2:10 'get' is a built-in function.")]
#[case::duplicate_let(
    "function f(a) { let a = 1; return a; }",
    "L2:17 Duplicate variable 'a'."
)]
#[case::two_recursive_wildcards(
    "match /{a=**}/b/{c=**} { allow read; }",
    "L2:7 Only one recursive wildcard per match statement is allowed."
)]
#[case::empty_match("match /a/{b} { }", "L2:14 The match body is empty.")]
#[case::relative_path(
    "match a/{b} { allow read; }",
    "L2:7 Unexpected 'a', expected a path that starts with '/'."
)]
#[case::missing_return(
    "function f() { let a = 1; }",
    "L2:27 Unexpected '}', expected 'return'."
)]
#[case::missing_colon(
    "match /a/{b} { allow read if true; }",
    "L2:27 Unexpected 'if', expected ';'."
)]
#[case::escape(
    "match /a/{b} { allow read: if b == '\\d'; }",
    "L2:37 Unknown escape sequence '\\d'."
)]
#[case::loose_bind(
    "match /a/{b} { allow read: if path(b).bind({}) == /a; }",
    "L2:39 'bind' is only supported directly on a path."
)]
#[case::number("match /a/{b} { allow read: if b == 1x; }", "L2:36 Invalid number.")]
#[case::assignment(
    "match /a/{b} { allow read: if b = 1; }",
    "L2:33 Unexpected '=', expected ';'."
)]
fn refuses_with_a_position(#[case] body: &str, #[case] expected: &str) {
    expect_that!(load_error(&wrap(2, body)), eq(expected));
}

#[googletest::gtest]
#[rstest]
#[case::empty("", "L1:1 Unexpected end of file, expected 'service'.")]
#[case::unknown_version("rules_version = '3';", "L1:17 Unknown rules version '3'.")]
#[case::wrong_service(
    "service firebase.storage { }",
    "L1:9 Expected 'service cloud.firestore', found 'firebase.storage'."
)]
#[case::two_services(
    "service cloud.firestore { } service cloud.firestore { }",
    "L1:29 Only one service per ruleset is allowed."
)]
#[case::trailing(
    "service cloud.firestore { } }",
    "L1:29 Unexpected '}', expected the end of the file."
)]
#[case::allow_outside_match(
    "service cloud.firestore {\n allow read; }",
    "L2:2 Unexpected 'allow', expected 'match', 'function' or '}'."
)]
#[case::open_comment("service cloud.firestore { /* }", "L1:27 Unterminated comment.")]
#[case::let_in_version_1(
    "service cloud.firestore { function f() { let a = 1; return a; } }",
    "L1:42 'let' needs rules_version = '2'."
)]
#[case::wildcard_in_version_1(
    "service cloud.firestore { match /{a=**}/b { allow read; } }",
    "L1:33 In rules version 1 a recursive wildcard must be the last part of a match statement."
)]
fn refuses_the_file(#[case] source: &str, #[case] expected: &str) {
    expect_that!(load_error(source), eq(expected));
}

#[test]
fn storage_version_1_has_no_list() {
    let source = "service firebase.storage { match /b/{b}/o { allow list; } }";
    let LoadError { line, column, .. } = Ruleset::parse(Service::Storage, source).unwrap_err();
    assert_eq!((line, column), (1, 45));
}
