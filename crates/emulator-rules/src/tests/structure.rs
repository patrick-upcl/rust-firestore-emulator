use googletest::prelude::*;
use rstest::rstest;

use super::load_error;
use crate::{LoadError, Ruleset, Service};

/// Puts `body` on line 2.
fn wrap(version: u8, body: &str) -> String {
    format!(
        "rules_version = '{version}'; service cloud.firestore {{ match \
         /databases/{{db}}/documents {{\n{body}\n}} }}"
    )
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
