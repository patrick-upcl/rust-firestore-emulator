# emulator-rules (`src`)

## Overview
Implements the rules language in three steps: `parser.rs` turns text into a syntax tree, `compile.rs` checks it and resolves every name, and `eval.rs` evaluates conditions for one operation.

## Interface
- `[lib.rs:Ruleset::parse]` — `pub fn parse(service: Service, source: &str) -> Result<Ruleset, LoadError>`. `[lib.rs:LoadError]` displays as `L<line>:<column> <message>`.
- `[lib.rs:Ruleset::evaluate]` — `pub fn evaluate(&self, request: &Request, documents: &dyn Documents, budget: &mut LookupBudget) -> Outcome`: `Outcome::Decided(Decision { allowed, reason })`, or `Outcome::NeedsDocument(Lookup)` when `documents` answered `LookupResult::Pending`.
- `[request.rs:Request]` with `[request.rs:RequestPath]` (`exact`, `collection`, `collection_group`) and the value builders `[request.rs:auth]`, `[request.rs:document]` and `[request.rs:query_resource]`.
- `[request.rs:LookupBudget]` — `single_document` (10 lookups), `multi_document` (10 per operation, 20 per request) and `storage` (2). One budget serves all operations of a client request.
- `[caller.rs:Caller]` — `Owner`, `Client { auth, project }` or `Unknown`, from an `Authorization` header. The only decoder of tokens.
- `[value.rs:Value]` — every type of the language. A Firestore reference is a `Path`.

## Invariants
- `[eval.rs:Evaluator::logical]`: a failed expression denies, unless the other side of `&&` is `false` or of `||` is `true`. An exceeded limit denies the request and a pending document stops the evaluation; neither can be absorbed.
- `[value.rs:Undetermined]` and `[value.rs:Map]` (`open`): what a query leaves open must *fail* when it is used, and never compare as `false`, because `!` would turn that into access. This holds for every function in `[eval/compare.rs]` and `[eval/functions.rs]`.
- `[eval/matching.rs:match_path]`: a query matches a pattern only if every path it could return does.
- `[eval.rs:Evaluator::path]`: interpolated text is exactly one path segment, so it cannot contain `/`.
- `[re2.rs:compile]`: everything is re-written explicitly for the `regex` crate, and what is not known to mean the same in RE2 is refused. `matches()` is anchored to the whole string, including a trailing newline.
- Hostile input: `[parser.rs:MAX_NESTING]` bounds the parser's stack, `[parser.rs:MAX_EXPRESSION_DEPTH]` and `[eval.rs:MAX_DEPTH]` the evaluator's, and `[eval.rs:MAX_WORK]` the time and memory that growing strings and lists can take. Tests run these limits in an unoptimised build on a 1.5 MiB stack.
- The documented [limits](https://firebase.google.com/docs/firestore/security/rules-structure#security_rule_limits) apply. `[eval.rs:MAX_EXPRESSIONS]` counts every evaluated operation except literals, per operation; how production counts is not documented.

## Side Effects
- `debug()` in a rule logs its argument with `tracing::debug!`. Nothing else.

## Verification
- Run: `cargo nextest run -p emulator-rules && cargo test --doc -p emulator-rules`
