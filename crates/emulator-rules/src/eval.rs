//! Evaluates conditions. Three outcomes besides a value: a [`Error::Failed`] expression, which
//! `&&` and `||` can absorb; an exceeded limit, which denies the request; and a missing document,
//! which the caller has to load.

mod compare;
mod functions;
mod matching;

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Decision, Documents, Lookup, LookupBudget, LookupResult, Method, Outcome, Path, Request,
    Ruleset, Service, Value,
    compile::{Node, NodeKind, PathNode, Program},
    parser::{BinaryOp, Pos},
    request::Segment,
    value::{Map, Undetermined},
};

/// <https://firebase.google.com/docs/firestore/security/rules-structure#security_rule_limits>
const MAX_EXPRESSIONS: usize = 1000;
/// Bounds the stack: conditions nest at most 200 deep, but function calls add up.
const MAX_DEPTH: usize = 250;
/// Bounds time and memory that few expressions can use, roughly in bytes read or written.
const MAX_WORK: usize = 50_000_000;
const MAX_REASONS: usize = 5;

pub(super) enum Error {
    Failed(Option<Pos>, String),
    Limit(String),
    NeedsDocument(Lookup),
}

pub(super) type Result<T, E = Error> = std::result::Result<T, E>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Failed(None, message.into()))
}

pub(crate) fn evaluate(
    ruleset: &Ruleset,
    request: &Request,
    documents: &dyn Documents,
    budget: &mut LookupBudget,
) -> Outcome {
    let program = &ruleset.program;
    let method = request.method.as_str();
    let decided = |allowed, reason| Outcome::Decided(Decision { allowed, reason });
    // In version 1 of the Storage rules `list` does not exist, and `read` does not include it.
    if ruleset.service == Service::Storage && program.version == 1 && request.method == Method::List
    {
        return decided(false, "'list' needs rules_version = '2'".to_owned());
    }

    let mut evaluator = Evaluator {
        service: ruleset.service,
        program,
        request: request_value(ruleset.service, request),
        resource: &request.resource,
        database: match request.path.0.get(1) {
            Some(Segment::Known(name)) => Some(name),
            _ => None,
        },
        captures: Vec::new(),
        documents,
        budget,
        operation_lookups: BTreeSet::new(),
        expressions: 0,
        depth: 0,
        work: 0,
    };
    let mut reasons = Vec::new();
    let mut omitted = 0;
    for rule in &program.rules {
        if !rule.methods.contains(&request.method) {
            continue;
        }
        let captures = matching::match_path(&rule.pattern, &request.path.0, program.version);
        let Some(captures) = captures else {
            continue;
        };
        evaluator.captures = captures;
        let result = match &rule.condition {
            None => Ok(true),
            Some(condition) => evaluator.boolean(condition, &[]),
        };
        let at = format!("'{method}' @ L{}:{}", rule.pos.line, rule.pos.column);
        let reason = match result {
            Ok(true) => return decided(true, format!("true for {at}")),
            Ok(false) => format!("false for {at}"),
            Err(Error::Failed(pos, message)) => {
                let pos = pos.unwrap_or(rule.pos);
                format!("error for {at}: L{}:{} {message}", pos.line, pos.column)
            }
            Err(Error::Limit(message)) => return decided(false, format!("{message} for {at}")),
            Err(Error::NeedsDocument(lookup)) => return Outcome::NeedsDocument(lookup),
        };
        if reasons.len() < MAX_REASONS {
            reasons.push(reason);
        } else {
            omitted += 1;
        }
    }
    if reasons.is_empty() {
        reasons.push(format!("no matching allow statement for '{method}'"));
    }
    if omitted > 0 {
        reasons.push(format!("{omitted} more"));
    }
    decided(false, reasons.join(", "))
}

fn request_value(service: Service, request: &Request) -> Value {
    let path = request.path.0.iter().map(|segment| match segment {
        Segment::Known(name) => Some(name.clone()),
        Segment::AnyOne | Segment::AnyDepth => None,
    });
    let path = match path.collect::<Option<Vec<_>>>() {
        Some(segments) => Value::Path(Path::new(segments)),
        None => Value::Undetermined(Undetermined::default()),
    };
    let query = match service {
        Service::Firestore => "query",
        Service::Storage => "params",
    };
    let mut entries = vec![
        ("auth", request.auth.clone()),
        ("method", request.method.as_str().into()),
        ("path", path),
        ("time", request.time.into()),
        (query, request.query.clone()),
    ];
    // "present on write requests only":
    // https://firebase.google.com/docs/reference/rules/rules.firestore.Request#resource
    if !matches!(request.method, Method::Get | Method::List) {
        entries.push(("resource", request.new_resource.clone()));
    }
    Value::map(entries)
}

struct Evaluator<'a> {
    service: Service,
    program: &'a Program,
    request: Value,
    resource: &'a Value,
    database: Option<&'a std::sync::Arc<str>>,
    captures: Vec<Value>,
    documents: &'a dyn Documents,
    budget: &'a mut LookupBudget,
    operation_lookups: BTreeSet<Lookup>,
    expressions: usize,
    depth: usize,
    work: usize,
}

impl Evaluator<'_> {
    fn charge(&mut self, work: usize) -> Result<()> {
        self.work = self.work.saturating_add(work);
        if self.work > MAX_WORK {
            return Err(Error::Limit("too much work".to_owned()));
        }
        Ok(())
    }

    fn eval(&mut self, node: &Node, locals: &[Value]) -> Result<Value> {
        if let NodeKind::Literal(value) = &node.kind {
            return Ok(value.clone());
        }
        self.expressions += 1;
        if self.expressions > MAX_EXPRESSIONS {
            return Err(Error::Limit(format!(
                "more than {MAX_EXPRESSIONS} expressions evaluated"
            )));
        }
        if self.depth == MAX_DEPTH {
            return Err(Error::Limit("expressions nested too deeply".to_owned()));
        }
        self.depth += 1;
        let result = self.eval_kind(&node.kind, locals);
        self.depth -= 1;
        // The innermost failing expression names the position.
        result.map_err(|err| match err {
            Error::Failed(None, message) => Error::Failed(Some(node.pos), message),
            err => err,
        })
    }

    // Each arm that needs more than a few locals lives in its own function, because the locals of
    // all arms count towards the stack frame of this recursive function.
    fn eval_kind(&mut self, kind: &NodeKind, locals: &[Value]) -> Result<Value> {
        match kind {
            NodeKind::Literal(value) => Ok(value.clone()),
            NodeKind::Request => Ok(self.request.clone()),
            NodeKind::Resource => Ok(self.resource.clone()),
            NodeKind::Capture(index) => Ok(self.captures[*index].clone()),
            NodeKind::Local(index) => Ok(locals[*index].clone()),
            NodeKind::Not(operand) => self.boolean(operand, locals).map(|v| Value::Bool(!v)),
            NodeKind::Binary(BinaryOp::And, left, right) => {
                self.logical(left, right, false, locals).map(Value::Bool)
            }
            NodeKind::Binary(BinaryOp::Or, left, right) => {
                self.logical(left, right, true, locals).map(Value::Bool)
            }
            NodeKind::Binary(op, left, right) => self.binary(*op, left, right, locals),
            NodeKind::Conditional(items) => {
                let [condition, if_true, if_false] = &**items;
                let chosen = if self.boolean(condition, locals)? {
                    if_true
                } else {
                    if_false
                };
                self.eval(chosen, locals)
            }
            NodeKind::Function(id, args) => self.user_function(*id, args, locals),
            NodeKind::Field(target, name) => {
                let target = self.eval(target, locals)?;
                functions::field(&target, name)
            }
            _ => self.eval_other(kind, locals),
        }
    }

    #[inline(never)]
    fn eval_other(&mut self, kind: &NodeKind, locals: &[Value]) -> Result<Value> {
        match kind {
            NodeKind::Negate(operand) => match self.eval(operand, locals)? {
                Value::Int(v) => v
                    .checked_neg()
                    .map(Value::Int)
                    .ok_or(Error::Failed(None, "Integer overflow.".to_owned())),
                Value::Float(v) => Ok(Value::Float(-v)),
                other => fail(format!("Cannot negate a {}.", other.type_name())),
            },
            NodeKind::Is(operand, name) => {
                let value = self.eval(operand, locals)?;
                compare::is_type(&value, name).map(Value::Bool)
            }
            NodeKind::Index(target, index) => {
                let target = self.eval(target, locals)?;
                let index = self.eval(index, locals)?;
                self.index(&target, &index)
            }
            NodeKind::Range(items) => {
                let values = self.all(&**items, locals)?;
                self.range(&values)
            }
            NodeKind::List(items) => Ok(Value::List(self.all(items, locals)?.into())),
            NodeKind::Map(entries) => self.map(entries, locals),
            NodeKind::Path(parts) => self.path(parts, None, locals),
            NodeKind::Builtin(name, args) => {
                let args = self.all(args, locals)?;
                self.builtin(name, &args)
            }
            NodeKind::Method(receiver, "bind", args, _) => {
                let NodeKind::Path(parts) = &receiver.kind else {
                    return fail("bind() needs a path.");
                };
                match self.eval(&args[0], locals)? {
                    Value::Map(map) if !map.open => self.path(parts, Some(&map), locals),
                    _ => fail("bind() needs a map."),
                }
            }
            NodeKind::Method(receiver, name, args, regex) => {
                let receiver = self.eval(receiver, locals)?;
                let args = self.all(args, locals)?;
                self.method(&receiver, name, &args, regex.as_ref())
            }
            _ => fail("Unsupported expression."),
        }
    }

    fn boolean(&mut self, node: &Node, locals: &[Value]) -> Result<bool> {
        match self.eval(node, locals)? {
            Value::Bool(value) => Ok(value),
            other => Err(Error::Failed(
                Some(node.pos),
                format!("Expected a bool, found a {}.", other.type_name()),
            )),
        }
    }

    /// `&&` and `||`. Either side equal to `decisive` decides, even when the other side fails:
    /// <https://firebase.google.com/docs/reference/security/storage#error_evaluation>
    fn logical(
        &mut self,
        left: &Node,
        right: &Node,
        decisive: bool,
        locals: &[Value],
    ) -> Result<bool> {
        match self.boolean(left, locals) {
            Ok(value) if value == decisive => Ok(decisive),
            Ok(_) => self.boolean(right, locals),
            Err(failed @ Error::Failed(..)) => match self.boolean(right, locals) {
                Ok(value) if value == decisive => Ok(decisive),
                Ok(_) | Err(Error::Failed(..)) => Err(failed),
                Err(stop) => Err(stop),
            },
            Err(stop) => Err(stop),
        }
    }

    #[inline(never)]
    fn binary(
        &mut self,
        op: BinaryOp,
        left: &Node,
        right: &Node,
        locals: &[Value],
    ) -> Result<Value> {
        let left = self.eval(left, locals)?;
        let right = self.eval(right, locals)?;
        match op {
            BinaryOp::Equal => self.equal(&left, &right).map(Value::Bool),
            BinaryOp::NotEqual => self.equal(&left, &right).map(|v| Value::Bool(!v)),
            BinaryOp::In => self.is_in(&left, &right).map(Value::Bool),
            BinaryOp::Less => self.less(&left, &right, false).map(Value::Bool),
            BinaryOp::LessOrEqual => self.less(&left, &right, true).map(Value::Bool),
            BinaryOp::Greater => self.less(&right, &left, false).map(Value::Bool),
            BinaryOp::GreaterOrEqual => self.less(&right, &left, true).map(Value::Bool),
            _ => self.arithmetic(op, &left, &right),
        }
    }

    fn all(&mut self, nodes: &[Node], locals: &[Value]) -> Result<Vec<Value>> {
        nodes.iter().map(|node| self.eval(node, locals)).collect()
    }

    /// Arguments and `let` variables are evaluated in order, whether they are used or not.
    #[inline(never)]
    fn user_function(&mut self, id: usize, args: &[Node], locals: &[Value]) -> Result<Value> {
        let function = &self.program.functions[id];
        let mut inner = self.all(args, locals)?;
        for value in &function.lets {
            let value = self.eval(value, &inner)?;
            inner.push(value);
        }
        self.eval(&function.result, &inner)
    }

    #[inline(never)]
    fn map(&mut self, entries: &[(Node, Node)], locals: &[Value]) -> Result<Value> {
        let mut map = BTreeMap::new();
        for (key, value) in entries {
            let Value::String(name) = self.eval(key, locals)? else {
                return fail("Map keys must be strings.");
            };
            let value = self.eval(value, locals)?;
            if map.insert(name, value).is_some() {
                return fail("Duplicate key in a map.");
            }
        }
        Ok(Value::Map(map.into_iter().collect()))
    }

    /// Interpolated text is always one segment: it cannot add a `/` and reach another document.
    #[inline(never)]
    fn path(
        &mut self,
        parts: &[PathNode],
        bindings: Option<&Map>,
        locals: &[Value],
    ) -> Result<Value> {
        let mut segments = Vec::new();
        let mut names = BTreeMap::new();
        for part in parts {
            let value = match part {
                PathNode::Literal(text) => {
                    segments.push(text.clone());
                    continue;
                }
                PathNode::Node(node) => self.eval(node, locals)?,
                PathNode::Unbound(name) => {
                    let value = bindings.and_then(|map| map.entries.get(name));
                    names.insert(name.clone(), segments.len());
                    match value {
                        Some(value) => value.clone(),
                        None => return fail(format!("No binding for '{name}'.")),
                    }
                }
            };
            match value {
                Value::String(text) if !text.is_empty() && !text.contains('/') => {
                    segments.push(text);
                }
                Value::String(_) => {
                    return fail("A path segment cannot be empty or contain '/'.");
                }
                other => {
                    return fail(format!(
                        "A path segment must be a string, found a {}.",
                        other.type_name()
                    ));
                }
            }
        }
        Ok(Value::Path(Path {
            segments: segments.into(),
            names:    names.into(),
        }))
    }

    /// `get()` and its relatives. The value is `Null` when the document does not exist.
    fn lookup(&mut self, path: &Value, after: bool) -> Result<Value> {
        let Value::Path(path) = path else {
            return fail(format!("Expected a path, found a {}.", path.type_name()));
        };
        let valid = match path.segments() {
            [databases, database, documents, document @ ..] => {
                &**databases == "databases"
                    && &**documents == "documents"
                    && !document.is_empty()
                    && document.len() % 2 == 0
                    && (self.service == Service::Storage || self.database == Some(database))
            }
            _ => false,
        };
        if !valid {
            return fail(format!("'{path}' is not a document in this database."));
        }
        let lookup = Lookup {
            segments: path.segments.clone(),
            after,
        };
        if !self.budget.admit(&mut self.operation_lookups, &lookup) {
            return Err(Error::Limit("too many document lookups".to_owned()));
        }
        match self.documents.lookup(&lookup) {
            LookupResult::Found(data) => Ok(crate::document(path, data)),
            LookupResult::Missing => Ok(Value::Null),
            LookupResult::Pending => Err(Error::NeedsDocument(lookup)),
        }
    }
}
