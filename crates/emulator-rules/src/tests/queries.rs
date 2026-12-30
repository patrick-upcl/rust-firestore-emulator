//! <https://firebase.google.com/docs/firestore/security/rules-query>

use googletest::prelude::*;
use rstest::rstest;

use super::{decide, firestore, path, request};
use crate::{Filter, FilterOp, Method, RequestPath, Ruleset, Value, auth, query_resource};

const DOCUMENTS: &str = "databases/(default)/documents";

fn filter(field: &str, op: FilterOp, value: Value) -> Filter {
    Filter {
        field: field.split('.').map(str::to_owned).collect(),
        op,
        value,
    }
}

fn list(rules: &Ruleset, target: RequestPath, filters: &[Filter]) -> bool {
    let mut request = request(Method::List, "");
    request.path = target;
    request.auth = auth("me", Value::map([("sub", "me".into())]));
    request.resource = query_resource(filters);
    request.query = Value::map([("limit", 10.into())]);
    decide(rules, &request).allowed
}

fn collection(name: &str) -> RequestPath {
    RequestPath::collection(&path(&format!("{DOCUMENTS}/{name}")))
}

fn group(id: &str) -> RequestPath {
    RequestPath::collection_group(&path(DOCUMENTS), id)
}

/// Lists a collection for which `condition` is the only rule.
fn check(condition: &str, filters: &[Filter]) -> bool {
    let rules = firestore(&format!(
        "match /t/{{id}} {{ allow list: if {condition}; }}"
    ));
    list(&rules, collection("t"), filters)
}

#[googletest::gtest]
fn the_filter_has_to_prove_the_condition() {
    let condition = "request.auth != null && request.auth.uid == resource.data.author";
    expect_false!(check(condition, &[]));
    expect_true!(check(
        condition,
        &[filter("author", FilterOp::Equal, "me".into())]
    ));
    expect_false!(check(
        condition,
        &[filter("author", FilterOp::Equal, "you".into())]
    ));

    let condition = "resource.data.published == true || request.auth.uid == resource.data.author";
    expect_true!(check(
        condition,
        &[filter("published", FilterOp::Equal, true.into())]
    ));
    expect_false!(check(
        condition,
        &[filter("published", FilterOp::Equal, false.into())]
    ));
}

// "Evaluating constraints on queries"
#[googletest::gtest]
fn query_properties() {
    expect_true!(check("request.query.limit <= 10", &[]));
    expect_false!(check("request.query.limit < 10", &[]));
    expect_false!(check("request.query.offset == 0", &[]));
}

// Rule and values from "OR queries"; the caller evaluates each branch.
#[googletest::gtest]
#[rstest]
#[case(FilterOp::Equal, 1, false)]
#[case(FilterOp::Equal, 6, true)]
#[case(FilterOp::GreaterThan, 5, true)]
#[case(FilterOp::GreaterThan, 4, false)]
#[case(FilterOp::GreaterThanOrEqual, 5, false)]
#[case(FilterOp::GreaterThanOrEqual, 6, true)]
#[case(FilterOp::LessThan, 5, false)]
#[case(FilterOp::LessThan, 9, false)]
fn ranges(#[case] op: FilterOp, #[case] value: i64, #[case] expected: bool) {
    let filters = [filter("x", op, value.into())];
    expect_that!(check("resource.data.x > 5", &filters), eq(expected));
    expect_that!(check("5 < resource.data.x", &filters), eq(expected));
}

#[googletest::gtest]
fn two_sided_range() {
    let filters = [
        filter("x", FilterOp::GreaterThanOrEqual, 1.into()),
        filter("x", FilterOp::LessThan, 5.into()),
    ];
    for (condition, expected) in [
        ("resource.data.x >= 1 && resource.data.x < 5", true),
        ("resource.data.x > 1", false),
        ("resource.data.x <= 5", true),
        ("resource.data.x <= 4", false),
        ("resource.data.x != 5", true),
        ("resource.data.x != 4", false),
        ("resource.data.x != 0", true),
        ("resource.data.x != 'a'", true),
        ("resource.data.x is number", true),
        ("!(resource.data.x is string)", true),
        ("resource.data.x is int", false),
        ("!(resource.data.x is int)", false),
    ] {
        expect_that!(check(condition, &filters), eq(expected), "{condition}");
    }
}

/// What a query leaves open must deny in every form, also negated and in containers.
#[googletest::gtest]
#[rstest]
#[case("resource.data.secret == false")]
#[case("resource.data.secret != true")]
#[case("!(resource.data.secret == true)")]
#[case("!(resource.data.secret in [true])")]
#[case("!('secret' in resource.data)")]
#[case("!resource.data.keys().hasAny(['secret'])")]
#[case("resource.data.get('secret', false) == false")]
#[case("resource.data.get(['secret', 'x'], false) == false")]
#[case("resource.data.size() == 1")]
#[case("resource.data != {}")]
#[case("[resource.data.secret] != [true]")]
#[case("{'a': resource.data.secret} != {'a': true}")]
#[case("!([resource.data.secret].hasAny([true]))")]
#[case("!({'a': 1}.diff({'a': resource.data.secret}).affectedKeys().hasAny(['a']))")]
#[case("!resource.data.diff({}).affectedKeys().hasAny(['secret'])")]
#[case("!({}.diff(resource.data).affectedKeys().hasAny(['secret']))")]
#[case(
    "[resource.data.secret].toSet().size() == 1 && [1, resource.data.secret].toSet().size() == 2"
)]
#[case("!(resource.data.secret is string)")]
#[case("!resource.data.secret.matches('x')")]
#[case("resource.data.secret == resource.data.secret")]
#[case("resource.data.known.inner != 1")]
#[case("resource.id != 'x'")]
#[case("id != 'x'")]
#[case("request.path != /a")]
fn undetermined_values_deny(#[case] condition: &str) {
    let filters = [filter("known", FilterOp::Equal, "k".into())];
    expect_false!(check(condition, &filters));
}

#[googletest::gtest]
fn known_parts_of_a_query() {
    let filters = [
        filter("map.key", FilterOp::Equal, "v".into()),
        filter("n", FilterOp::Equal, 1.into()),
        filter("tags", FilterOp::ArrayContains, "a".into()),
    ];
    for (condition, expected) in [
        ("resource != null", true),
        ("resource.data.map.key == 'v'", true),
        ("'key' in resource.data.map && 'map' in resource.data", true),
        ("resource.data.map.other == 'v'", false),
        ("resource.data.get(['map', 'key'], '') == 'v'", true),
        // 1 also finds 1.0.
        ("resource.data.n == 1 && resource.data.n == 1.0", true),
        ("resource.data.n in [1, 2]", true),
        ("resource.data.n is int", false),
        ("!(resource.data.n is float)", false),
        ("resource.data.n / 2 == 0", false),
        ("'a' in resource.data.tags", true),
        ("resource.data.tags.hasAny(['a', 'b'])", true),
        ("resource.data.tags.hasAll(['a'])", true),
        ("resource.data.tags.hasAll(['a', 'b'])", false),
        ("!('b' in resource.data.tags)", false),
        ("!resource.data.tags.hasAny(['b'])", false),
        ("!resource.data.tags.hasAll(['b'])", false),
        ("resource.data.tags != ['b']", false),
        ("resource.data.tags != null", true),
        ("resource.data.tags.size() == 1", false),
    ] {
        expect_that!(check(condition, &filters), eq(expected), "{condition}");
    }
}

/// `>=` on types without an order in the rules language proves nothing about equality.
#[googletest::gtest]
fn ranges_over_unordered_types() {
    let filters = [filter("x", FilterOp::GreaterThanOrEqual, false.into())];
    expect_false!(check("resource.data.x != true", &filters));
    expect_false!(check("resource.data.x == false", &filters));
}

// "Collection group queries and security rules"
#[googletest::gtest]
#[rstest]
#[case::group_rule("/{path=**}/posts/{post}", true, true)]
#[case::everything("/{document=**}", true, true)]
#[case::one_collection("/forums/{forum}/posts/{post}", false, true)]
#[case::literal_document("/forums/{forum}/posts/first", false, false)]
#[case::other_group("/{path=**}/songs/{song}", false, false)]
#[case::two_levels("/{a}/{b}/posts/{post}", false, true)]
fn targets(#[case] pattern: &str, #[case] in_group: bool, #[case] in_collection: bool) {
    let rules = firestore(&format!("match {pattern} {{ allow list; }}"));
    expect_that!(list(&rules, group("posts"), &[]), eq(in_group));
    let forum = collection("forums/tech/posts");
    expect_that!(list(&rules, forum, &[]), eq(in_collection));
}

#[googletest::gtest]
fn known_wildcards_of_a_query() {
    let rules = firestore("match /forums/{forum}/posts/{post} { allow list: if forum == 'tech'; }");
    expect_true!(list(&rules, collection("forums/tech/posts"), &[]));
    expect_false!(list(&rules, collection("forums/art/posts"), &[]));
    let rules = firestore("match /{path=**}/posts/{post} { allow list: if path != /a; }");
    expect_false!(list(&rules, group("posts"), &[]));
}
