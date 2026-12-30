//! Standalone engine for Firebase Security Rules.
#![expect(dead_code, reason = "used by the evaluator")]

mod compile;
mod parser;
mod re2;
mod request;
#[cfg(test)]
mod tests;
mod value;

pub use request::{
    Documents, Filter, FilterOp, Lookup, LookupBudget, LookupResult, Method, Request, RequestPath,
    auth, document, query_resource,
};
pub use value::{Map, MapDiff, Path, Set, Undetermined, Value};

/// The product a ruleset protects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Firestore,
    Storage,
}

impl Service {
    fn as_str(self) -> &'static str {
        match self {
            Self::Firestore => "cloud.firestore",
            Self::Storage => "firebase.storage",
        }
    }
}

/// Why a ruleset was refused. Line and column are 1-based; columns count characters.
#[derive(Clone, Debug, thiserror::Error)]
#[error("L{line}:{column} {message}")]
pub struct LoadError {
    pub line:    usize,
    pub column:  usize,
    pub message: String,
}

/// A loaded ruleset.
#[derive(Debug)]
pub struct Ruleset {
    service: Service,
    program: compile::Program,
}

impl Ruleset {
    /// Parses and checks `source`. Anything unknown or unsupported is an error.
    pub fn parse(service: Service, source: &str) -> Result<Self, LoadError> {
        let program = compile::compile(parser::parse(source)?, service)?;
        Ok(Self { service, program })
    }
}
