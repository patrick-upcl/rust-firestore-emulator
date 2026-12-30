//! Input that tries to crash, hang or exhaust the engine.

use googletest::prelude::*;
use proptest::prelude::*;
use rstest::rstest;

use super::{decide, firestore, firestore_source, load_error, no_documents, path, request};
use crate::{
    Filter, FilterOp, LookupBudget, Method, RequestPath, Ruleset, Service, Value, document,
    query_resource,
};

/// Less than the 2 MiB of a Tokio worker thread, as an evaluation starts some calls deep.
const STACK: usize = 1536 * 1024;

fn on_small_stack<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    let builder = std::thread::Builder::new().stack_size(STACK);
    builder.spawn(run).unwrap().join().unwrap()
}

fn load_condition(condition: &str) -> String {
    load_error(&format!(
        "service cloud.firestore {{ match /a/{{b}} {{ allow read: if {condition}; }} }}"
    ))
}

#[googletest::gtest]
#[rstest]
#[case::parentheses("(".repeat(100_000))]
#[case::mixed("1 || 2 && 3 == 4 + 5 * (".repeat(10_000))]
#[case::closed_parentheses(format!("{}true{}", "(".repeat(50_000), ")".repeat(50_000)))]
#[case::negations(format!("{}true", "!".repeat(100_000)))]
#[case::minuses(format!("{}b", "-".repeat(100_000)))]
#[case::lists("[".repeat(100_000))]
#[case::maps("{'a':".repeat(30_000))]
#[case::operators(format!("true{}", " && true".repeat(20_000)))]
#[case::additions(format!("1{} == 1", " + 1".repeat(50_000)))]
#[case::conditionals("true ? ".repeat(30_000))]
#[case::properties(format!("b{}", ".a".repeat(50_000)))]
#[case::indexes(format!("b{}", "[0]".repeat(50_000)))]
#[case::calls("debug(".repeat(30_000))]
#[case::path_segments("/$(".repeat(50_000))]
fn refuses_deep_nesting(#[case] condition: String) {
    let error = on_small_stack(move || load_condition(&condition));
    expect_that!(error, ends_with("The expression is nested too deeply."));
}

#[googletest::gtest]
fn refuses_what_exceeds_a_documented_limit() {
    let nested_matches = format!("{}allow read;{}", "match /a { ".repeat(11), "}".repeat(11));
    let long_path = format!("match {} {{ allow read; }}", "/a".repeat(101));
    let captures: String = (0..21).map(|i| format!("/{{v{i}}}")).collect();
    let captures = format!("match {captures} {{ allow read; }}");
    let lets: String = (0..11).map(|i| format!("let v{i} = 1; ")).collect();
    let chain = |length: usize| {
        let functions: String = (1..length)
            .map(|i| format!("function f{i}() {{ return f{}(); }} ", i + 1))
            .collect();
        format!("{functions}function f{length}() {{ return true; }}")
    };
    for (body, expected) in [
        (nested_matches, "More than 10 nested match statements."),
        (long_path, "The path has more than 100 segments."),
        (captures, "The path has more than 20 variables."),
        (
            format!("function f() {{ {lets} return 1; }}"),
            "A function can have at most 10 let bindings.",
        ),
        (
            "function f(a, b, c, d, e, f, g, h) { return a; }".to_owned(),
            "A function can have at most 7 parameters.",
        ),
        (chain(20), "loaded"),
        (chain(21), "Function calls are nested more than 20 deep."),
        (chain(3000), "deep."),
        (" ".repeat(256 * 1024), "The ruleset is larger than 256 KB."),
    ] {
        let source = format!("rules_version = '2'; service cloud.firestore {{ {body} }}");
        let error = on_small_stack(move || load_error(&source));
        expect_that!(error, ends_with(expected));
    }
}

fn reason(functions: &str, condition: &str) -> String {
    let body = format!("{functions} match /a/{{b}} {{ allow get: if {condition}; }}");
    on_small_stack(move || decide(&firestore(&body), &request(Method::Get, "a/b")).reason)
}

/// "Maximum number of expressions evaluated per request: 1,000"
/// <https://firebase.google.com/docs/firestore/security/rules-structure#security_rule_limits>
#[googletest::gtest]
fn limits_evaluation() {
    // Each function doubles the calls of the one before.
    let functions: String = (1..20)
        .map(|i| format!("function f{i}() {{ return f{0}() && f{0}(); }} ", i + 1))
        .collect();
    let functions = format!("{functions} function f20() {{ return true; }}");
    expect_that!(
        reason(&functions, "f1() || true"),
        starts_with("more than 1000 expressions evaluated")
    );

    // The deepest expressions at the deepest call level.
    let operand = "!".repeat(45);
    let functions: String = (1..20)
        .map(|i| format!("function g{i}() {{ return {operand}g{}(); }} ", i + 1))
        .collect();
    let functions = format!("{functions} function g20() {{ return true; }}");
    expect_that!(
        reason(&functions, "g1() || true"),
        starts_with("expressions nested too deeply")
    );
}

#[googletest::gtest]
#[rstest]
#[case::string("'aaaaaaaaaaaaaaaa'", "v + v", "v == ''")]
#[case::list("['aaaaaaaaaaaaaaaa']", "v.concat(v)", "v == []")]
#[case::shared_list("['a']", "[v, v, v]", "v == [v]")]
#[case::replace("'aaaaaaaaaaaaaaaa'", "v.replace('', v)", "v == ''")]
#[case::join("'aaaaaaaaaaaaaaaa'", "[v, v, v, v].join(v)", "v == ''")]
fn limits_growth(#[case] start: &str, #[case] grow: &str, #[case] condition: &str) {
    let functions: String = (1..18)
        .map(|i| {
            let lets: String = (0..9)
                .map(|j| format!("let v{} = {}; ", j + 1, grow.replace('v', &format!("v{j}"))))
                .collect();
            format!("function f{i}(v0) {{ {lets} return f{}(v9); }} ", i + 1)
        })
        .collect();
    let functions = format!("{functions} function f18(v) {{ return v == v && {condition}; }}");
    expect_that!(
        reason(&functions, &format!("f1({start}) || true")),
        any![
            starts_with("too much work"),
            starts_with("true"),
            starts_with("more than")
        ]
    );
}

#[test]
fn recursive_wildcards_do_not_backtrack_exponentially() {
    let pattern: String = (0..9)
        .map(|i| format!("match /{{p{i}=**}}/x {{ "))
        .collect();
    let rules = firestore(&format!("{pattern} allow get; {}", "}".repeat(9)));
    let mut request = request(Method::Get, "");
    request.path = RequestPath::exact(&path(&"/x".repeat(2000)));
    assert!(!decide(&rules, &request).allowed);
}

const TOKENS: &[&str] = &[
    "rules_version",
    "=",
    "'2'",
    ";",
    "service",
    "cloud.firestore",
    "{",
    "}",
    "match",
    "/a",
    "/{b}",
    "/{c=**}",
    "allow",
    "read",
    ",",
    "write",
    ":",
    "if",
    "function",
    "f",
    "(",
    ")",
    "return",
    "let",
    "x",
    "true",
    "null",
    "1",
    "-",
    "9223372036854775808",
    "1.5",
    "'s'",
    "b'\\xFF'",
    "[",
    "]",
    "+",
    "*",
    "/",
    "%",
    "==",
    "<",
    "&&",
    "||",
    "!",
    "?",
    "is",
    "in",
    "int",
    "request",
    ".",
    "auth",
    "resource",
    "data",
    "size",
    "matches",
    "'('",
    "$(",
    "/$(",
    "get",
    "\\",
    "'",
    "//",
    "/*",
    "é",
];

/// Conditions that parse, built from operands and operators of all types.
fn condition() -> impl Strategy<Value = String> {
    let leaf = proptest::sample::select(vec![
        "true",
        "null",
        "1",
        "-1",
        "0",
        "9223372036854775807",
        "0.5",
        "'a'",
        "'é'",
        "b'a'",
        "[]",
        "['a', 1]",
        "{}",
        "{'a': 1}",
        "/a/b",
        "id",
        "request",
        "request.time",
        "request.auth.uid",
        "resource",
        "resource.data",
        "duration.value(1, 'w')",
        "latlng.value(1, 1)",
        "timestamp.date(9999, 12, 31)",
        "['a'].toSet()",
        "{'a': 1}.diff({})",
    ])
    .prop_map(str::to_owned);
    leaf.prop_recursive(5, 40, 3, |inner| {
        let binary = proptest::sample::select(vec![
            "+", "-", "*", "/", "%", "==", "!=", "<", ">=", "&&", "||", "in",
        ]);
        let one = proptest::sample::select(vec![
            "!(@)",
            "-(@)",
            "(@).size()",
            "(@).keys()",
            "(@).toSet()",
            "(@).upper()",
            "(@) is int",
            "int(@)",
            "string(@)",
            "float(@)",
            "path(@)",
            "math.round(@)",
            "math.sqrt(@)",
            "duration.value(@, 'w')",
            "timestamp.value(@)",
            "(@).toMillis()",
            "(@).affectedKeys()",
            "exists(@)",
            "/databases/(default)/documents/a/$(@)",
            "(@).a",
            "[@]",
            "debug(@)",
        ]);
        let two = proptest::sample::select(vec![
            "(@)[#]",
            "(@)[0:#]",
            "(@).matches(#)",
            "(@).split(#)",
            "(@).replace('a', #)",
            "(@).hasAny(#)",
            "(@).concat(#)",
            "(@).join(#)",
            "(@).diff(#)",
            "(@).get(#, 1)",
            "{'k': @, 'l': #}",
            "@ == 1 ? # : 2",
            "(@).union(#)",
            "(@).distance(#)",
        ]);
        prop_oneof![
            (inner.clone(), binary, inner.clone())
                .prop_map(|(a, op, b)| format!("({a}) {op} ({b})")),
            (one, inner.clone()).prop_map(|(form, a)| form.replace('@', &a)),
            (two, inner.clone(), inner).prop_map(|(form, a, b)| {
                form.replacen('#', "\0", 1)
                    .replace('@', &a)
                    .replace('\0', &b)
            }),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn proptest_parser_never_panics_on_text(source in "\\PC*") {
        let _ = Ruleset::parse(Service::Firestore, &source).is_ok();
        let _ = load_condition(&source).len();
    }

    #[test]
    fn proptest_parser_never_panics_on_tokens(
        tokens in proptest::collection::vec(proptest::sample::select(TOKENS), 0..60),
    ) {
        let _ = Ruleset::parse(Service::Storage, &tokens.concat()).is_ok();
        let _ = load_condition(&tokens.join(" ")).len();
    }

    #[test]
    fn proptest_patterns_never_panic(pattern in "[\\\\()\\[\\]{}^$|?*+.,:PpQExiu0-9a-c<>=!&~ é-]{0,20}") {
        let _ = crate::re2::compile(&pattern, true).is_ok();
    }

    #[test]
    fn proptest_evaluation_never_panics(condition in condition()) {
        let body = format!("match /t/{{id}} {{ allow read, write: if {condition}; }}");
        let source = format!("service cloud.firestore {{ match /databases/{{d}}/documents {{ {body} }} }}");
        let Ok(rules) = Ruleset::parse(Service::Firestore, &source) else {
            // Only invalid literal patterns and `bind` can be refused here.
            return Ok(());
        };
        let mut request = request(Method::List, "t/x");
        request.resource = query_resource(&[]);
        request.auth = Value::map([("uid", "u".into())]);
        let budget = &mut LookupBudget::single_document();
        drop(rules.evaluate(&request, &no_documents, budget));
    }

    /// When a query is allowed, every document it can return must be allowed too.
    #[test]
    fn proptest_an_allowed_query_only_returns_allowed_documents(
        left in document_expression(),
        operator in proptest::sample::select(vec!["==", "!=", "<", "<=", ">", ">=", "in", "&&", "||"]),
        right in document_expression(),
        negate in any::<bool>(),
        filter in 0..FILTERS.len(),
        stored in any::<usize>(),
        secret in 0..8_usize,
    ) {
        let not = if negate { "!" } else { "" };
        let source = firestore_source(&format!(
            "match /t/{{id}} {{ allow read: if {not}(({left}) {operator} ({right})); }}"
        ));
        let Ok(rules) = Ruleset::parse(Service::Firestore, &source) else {
            return Ok(());
        };
        let list = |number: Value| Value::list([number, "a".into()]);
        let values: [Value; 8] = [
            1.into(), 2.0.into(), "a".into(), list(1.into()), true.into(), 1.0.into(), 2.into(),
            list(1.0.into()),
        ];
        // The operator, the value it compares with, and the stored values above that it finds.
        let (op, value, found) = FILTERS[filter];
        let stored = values[found[stored % found.len()]].clone();
        let value = if op == FilterOp::ArrayContains { "a".into() } else { values[value].clone() };

        let mut query = request(Method::List, "");
        query.path = RequestPath::collection(&path("databases/(default)/documents/t"));
        query.resource = query_resource(&[Filter { field: vec!["x".to_owned()], op, value }]);
        if decide(&rules, &query).allowed {
            let mut get = request(Method::Get, "t/d");
            let data = Value::map([("x", stored), ("y", values[secret].clone())]);
            get.resource = document(&path("databases/(default)/documents/t/d"), data);
            let decision = decide(&rules, &get);
            prop_assert!(decision.allowed, "{}", decision.reason);
        }
    }
}

const FILTERS: [(FilterOp, usize, &[usize]); 10] = [
    (FilterOp::Equal, 0, &[0, 5]),
    (FilterOp::Equal, 1, &[1, 6]),
    (FilterOp::Equal, 2, &[2]),
    (FilterOp::Equal, 3, &[3, 7]),
    (FilterOp::LessThan, 1, &[0, 5]),
    (FilterOp::LessThanOrEqual, 1, &[0, 1, 5, 6]),
    (FilterOp::GreaterThan, 0, &[1, 6]),
    (FilterOp::GreaterThanOrEqual, 0, &[0, 1, 5, 6]),
    (FilterOp::GreaterThanOrEqual, 2, &[2]),
    (FilterOp::ArrayContains, 0, &[3, 7]),
];

/// Expressions over a document with the fields `x` and `y`.
fn document_expression() -> impl Strategy<Value = String> {
    let leaf = proptest::sample::select(vec![
        "resource.data.x",
        "resource.data.x",
        "resource.data.y",
        "resource.data",
        "resource.id",
        "id",
        "resource",
        "request.path",
        "1",
        "2",
        "2.0",
        "0",
        "'a'",
        "'b'",
        "null",
        "true",
        "['a']",
        "[1, 'a']",
        "{'x': 1, 'y': 1}",
        "{}",
        "'x'",
    ])
    .prop_map(str::to_owned);
    leaf.prop_recursive(4, 24, 2, |inner| {
        let one = proptest::sample::select(vec![
            "!(@)",
            "-(@)",
            "[@]",
            "[@, 1]",
            "{'x': @}",
            "(@).size()",
            "(@).keys()",
            "(@).values()",
            "(@).toSet()",
            "(@) is int",
            "(@) is number",
            "(@) is string",
            "(@) is list",
            "(@) is map",
            "string(@)",
            "int(@)",
            "math.abs(@)",
            "(@).upper()",
            "(@)[0]",
            "(@).x",
            "(@).y",
            "(@).affectedKeys()",
            "(@).matches('a|b')",
            "debug(@)",
            "(@)[0:1]",
        ]);
        let two = proptest::sample::select(vec![
            "(@) == (#)",
            "(@) != (#)",
            "(@) < (#)",
            "(@) >= (#)",
            "(@) in (#)",
            "(@) && (#)",
            "(@) || (#)",
            "(@) + (#)",
            "(@) / (#)",
            "(@).hasAny(#)",
            "(@).hasAll(#)",
            "(@).hasOnly(#)",
            "(@).removeAll(#)",
            "(@).concat(#)",
            "(@).diff(#)",
            "(@).get(#, 1)",
            "(@).get('y', #)",
            "(@).union(#)",
            "(@).difference(#)",
            "(@).intersection(#)",
            "(@) is int ? (#) : 1",
            "(@) == 1 ? 2 : (#)",
            "(@)[#]",
        ]);
        prop_oneof![
            (one, inner.clone()).prop_map(|(form, a)| form.replace('@', &a)),
            (two, inner.clone(), inner).prop_map(|(form, a, b)| {
                form.replacen('#', "\0", 1)
                    .replace('@', &a)
                    .replace('\0', &b)
            }),
        ]
    })
}
