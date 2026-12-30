#![doc = include_str!("../README.md")]

mod caller;
mod compile;
mod eval;
mod parser;
mod re2;
mod request;
#[cfg(test)]
mod tests;
mod value;

pub use caller::Caller;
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

    /// Decides one operation.
    ///
    /// Use one `budget` for all operations of a client request. After
    /// [`Outcome::NeedsDocument`], load the document and call again with the same arguments;
    /// a repeated lookup is not counted twice.
    pub fn evaluate(
        &self,
        request: &Request,
        documents: &dyn Documents,
        budget: &mut LookupBudget,
    ) -> Outcome {
        eval::evaluate(self, request, documents, budget)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Decided(Decision),
    NeedsDocument(Lookup),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub allowed: bool,
    /// For people: which statements decided, with their position in the source.
    pub reason:  String,
}
