use std::collections::HashSet;

use crate::{Path, Value, parser::Pattern, request::Segment, value::Undetermined};

/// Matches a complete request path, and returns the value of each wildcard in order.
///
/// A query has unknown segments. Only a pattern that covers every path the query could return
/// matches it.
pub(super) fn match_path(pattern: &[Pattern], path: &[Segment], version: u8) -> Option<Vec<Value>> {
    let mut matcher = Matcher {
        pattern,
        path,
        // In version 1 a recursive wildcard does not match an empty path:
        // https://firebase.google.com/docs/firestore/security/rules-structure#recursive_wildcards
        min_many: if version == 1 { 1 } else { 0 },
        dead_ends: HashSet::new(),
        captures: Vec::new(),
    };
    matcher.step(0, 0).then_some(matcher.captures)
}

struct Matcher<'a> {
    pattern:   &'a [Pattern],
    path:      &'a [Segment],
    min_many:  usize,
    /// Keeps several recursive wildcards from trying the same split again and again.
    dead_ends: HashSet<(usize, usize)>,
    captures:  Vec<Value>,
}

impl Matcher<'_> {
    fn step(&mut self, at_pattern: usize, at_path: usize) -> bool {
        let Some(part) = self.pattern.get(at_pattern) else {
            return at_path == self.path.len();
        };
        if self.dead_ends.contains(&(at_pattern, at_path)) {
            return false;
        }
        let captured = self.captures.len();
        let found = match (part, self.path.get(at_path)) {
            (Pattern::Literal(expected), Some(Segment::Known(found))) => {
                expected == found && self.step(at_pattern + 1, at_path + 1)
            }
            (Pattern::One(_), Some(Segment::Known(found))) => {
                self.captures.push(Value::String(found.clone()));
                self.step(at_pattern + 1, at_path + 1)
            }
            (Pattern::One(_), Some(Segment::AnyOne)) => {
                self.captures.push(unknown());
                self.step(at_pattern + 1, at_path + 1)
            }
            (Pattern::Many(_), _) => (at_path..=self.path.len()).any(|end| {
                self.captures.truncate(captured);
                let matched = &self.path[at_path..end];
                let certain = matched.iter().filter(|s| **s != Segment::AnyDepth).count();
                if certain < self.min_many {
                    return false;
                }
                self.captures.push(path_value(matched));
                self.step(at_pattern + 1, end)
            }),
            _ => false,
        };
        if !found {
            self.captures.truncate(captured);
            self.dead_ends.insert((at_pattern, at_path));
        }
        found
    }
}

fn unknown() -> Value {
    Value::Undetermined(Undetermined::default())
}

fn path_value(segments: &[Segment]) -> Value {
    let known = segments.iter().map(|segment| match segment {
        Segment::Known(name) => Some(name.clone()),
        Segment::AnyOne | Segment::AnyDepth => None,
    });
    match known.collect::<Option<Vec<_>>>() {
        Some(segments) => Value::Path(Path::new(segments)),
        None => unknown(),
    }
}
