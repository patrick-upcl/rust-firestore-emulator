//! Input that tries to crash, hang or exhaust the engine.

use googletest::prelude::*;
use rstest::rstest;

use super::load_error;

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
