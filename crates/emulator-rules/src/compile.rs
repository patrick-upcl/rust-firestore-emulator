//! Checks a parsed ruleset and resolves its names, so that evaluation cannot meet an unknown one.

use std::{collections::HashMap, sync::Arc};

use regex::Regex;

use crate::{
    LoadError, Method, Service, Value,
    parser::{
        Allow, BinaryOp, Block, Expr, ExprKind, FunctionDecl, PathPart, Pattern, Pos, Source,
    },
    re2,
};

const MAX_CALL_DEPTH: usize = 20;
const MAX_PATH_SEGMENTS: usize = 100;
const MAX_CAPTURES: usize = 20;

type Result<T, E = LoadError> = std::result::Result<T, E>;

#[derive(Debug)]
pub(crate) struct Program {
    pub(crate) version:   u8,
    pub(crate) rules:     Vec<Rule>,
    pub(crate) functions: Vec<Function>,
}

/// One `allow` statement with the full pattern of all match statements around it.
#[derive(Debug)]
pub(crate) struct Rule {
    pub(crate) pos: Pos,
    pub(crate) pattern: Arc<[Pattern]>,
    pub(crate) methods: Vec<Method>,
    pub(crate) condition: Option<Node>,
}

#[derive(Debug)]
pub(crate) struct Function {
    pub(crate) lets:   Vec<Node>,
    pub(crate) result: Node,
}

#[derive(Debug)]
pub(crate) struct Node {
    pub(crate) pos:  Pos,
    pub(crate) kind: NodeKind,
}

#[derive(Debug)]
pub(crate) enum NodeKind {
    Literal(Value),
    Request,
    Resource,
    /// A wildcard of the match statements, by position in the pattern.
    Capture(usize),
    /// A parameter or `let` variable of the current function.
    Local(usize),
    Not(Box<Node>),
    Negate(Box<Node>),
    Binary(BinaryOp, Box<Node>, Box<Node>),
    Is(Box<Node>, &'static str),
    Conditional(Box<[Node; 3]>),
    Field(Box<Node>, String),
    Index(Box<Node>, Box<Node>),
    Range(Box<[Node; 3]>),
    List(Vec<Node>),
    Map(Vec<(Node, Node)>),
    Path(Vec<PathNode>),
    Function(usize, Vec<Node>),
    Builtin(&'static str, Vec<Node>),
    /// The regular expression is set when the pattern is a literal.
    Method(Box<Node>, &'static str, Vec<Node>, Option<Regex>),
}

#[derive(Debug)]
pub(crate) enum PathNode {
    Literal(Arc<str>),
    Node(Node),
    /// `$(name)` that a `bind()` call fills in.
    Unbound(Arc<str>),
}

const TYPES: [&str; 14] = [
    "bool",
    "bytes",
    "duration",
    "float",
    "int",
    "latlng",
    "list",
    "map",
    "number",
    "path",
    "set",
    "string",
    "timestamp",
    "map_diff",
];

const NAMESPACES: [&str; 6] = [
    "duration",
    "firestore",
    "hashing",
    "latlng",
    "math",
    "timestamp",
];

/// Global functions with their number of arguments.
/// <https://firebase.google.com/docs/reference/rules/rules>
const BUILTINS: [(&str, usize); 30] = [
    ("bool", 1),
    ("debug", 1),
    ("exists", 1),
    ("existsAfter", 1),
    ("float", 1),
    ("get", 1),
    ("getAfter", 1),
    ("int", 1),
    ("path", 1),
    ("string", 1),
    ("duration.abs", 1),
    ("duration.time", 4),
    ("duration.value", 2),
    ("firestore.exists", 1),
    ("firestore.get", 1),
    ("latlng.value", 2),
    ("math.abs", 1),
    ("math.ceil", 1),
    ("math.floor", 1),
    ("math.isInfinite", 1),
    ("math.isNaN", 1),
    ("math.pow", 2),
    ("math.round", 1),
    ("math.sqrt", 1),
    ("timestamp.date", 3),
    ("timestamp.value", 1),
    // Known but not supported.
    ("hashing.crc32", 1),
    ("hashing.crc32c", 1),
    ("hashing.md5", 1),
    ("hashing.sha256", 1),
];

/// Methods with their number of arguments, over all types.
const METHODS: [(&str, usize); 45] = [
    ("addedKeys", 0),
    ("affectedKeys", 0),
    ("bind", 1),
    ("changedKeys", 0),
    ("concat", 1),
    ("date", 0),
    ("day", 0),
    ("dayOfWeek", 0),
    ("dayOfYear", 0),
    ("diff", 1),
    ("difference", 1),
    ("distance", 1),
    ("get", 2),
    ("hasAll", 1),
    ("hasAny", 1),
    ("hasOnly", 1),
    ("hours", 0),
    ("intersection", 1),
    ("join", 1),
    ("keys", 0),
    ("latitude", 0),
    ("longitude", 0),
    ("lower", 0),
    ("matches", 1),
    ("minutes", 0),
    ("month", 0),
    ("nanos", 0),
    ("removeAll", 1),
    ("removedKeys", 0),
    ("replace", 2),
    ("seconds", 0),
    ("size", 0),
    ("split", 1),
    ("time", 0),
    ("toBase64", 0),
    ("toHexString", 0),
    ("toMillis", 0),
    ("toSet", 0),
    ("toUtf8", 0),
    ("trim", 0),
    ("unchangedKeys", 0),
    ("union", 1),
    ("upper", 0),
    ("values", 0),
    ("year", 0),
];

pub(crate) fn compile(source: Source, service: Service) -> Result<Program> {
    if source.service != service.as_str() {
        return Err(source.service_pos.error(format!(
            "Expected 'service {}', found '{}'.",
            service.as_str(),
            source.service
        )));
    }
    let mut compiler = Compiler {
        service,
        version: source.version,
        rules: Vec::new(),
        functions: Vec::new(),
        scopes: Vec::new(),
        pattern: Vec::new(),
        captures: Vec::new(),
    };
    compiler.scope(&source.functions, |c| {
        c.scope(&source.body.functions, |c| c.block(&source.body))
    })?;
    let mut depths = vec![None; compiler.functions.len()];
    for id in 0..compiler.functions.len() {
        call_depth(&compiler.functions, id, &mut depths, &mut Vec::new())?;
    }
    Ok(Program {
        version:   source.version,
        rules:     compiler.rules,
        functions: compiler
            .functions
            .into_iter()
            .filter_map(|declared| declared.body)
            .collect(),
    })
}

struct Declared {
    name:   String,
    params: usize,
    calls:  Vec<(usize, Pos)>,
    pos:    Pos,
    body:   Option<Function>,
}

/// Longest chain of calls from a function, itself included. Refuses recursion.
fn call_depth(
    functions: &[Declared],
    id: usize,
    depths: &mut [Option<usize>],
    stack: &mut Vec<usize>,
) -> Result<usize> {
    if let Some(depth) = depths[id] {
        return Ok(depth);
    }
    stack.push(id);
    let mut depth = 1;
    for &(callee, pos) in &functions[id].calls {
        if stack.contains(&callee) {
            return Err(pos.error(format!(
                "Recursive call of '{}' is not allowed.",
                functions[callee].name
            )));
        }
        // Bounds this recursion as well: a chain that long is refused either way.
        let callee_depth = if stack.len() < MAX_CALL_DEPTH {
            call_depth(functions, callee, depths, stack)?
        } else {
            MAX_CALL_DEPTH
        };
        depth = depth.max(1 + callee_depth);
    }
    stack.pop();
    if depth > MAX_CALL_DEPTH {
        return Err(functions[id].pos.error(format!(
            "Function calls are nested more than {MAX_CALL_DEPTH} deep."
        )));
    }
    depths[id] = Some(depth);
    Ok(depth)
}

struct Compiler {
    service:   Service,
    version:   u8,
    rules:     Vec<Rule>,
    functions: Vec<Declared>,
    /// Functions by name, innermost block last.
    scopes:    Vec<HashMap<String, usize>>,
    pattern:   Vec<Pattern>,
    captures:  Vec<String>,
}

/// What differs between conditions and function bodies.
#[derive(Default)]
struct Body {
    locals: Vec<String>,
    calls:  Vec<(usize, Pos)>,
}

impl Compiler {
    fn scope(
        &mut self,
        declarations: &[FunctionDecl],
        inner: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let first = self.functions.len();
        let mut scope = HashMap::new();
        for decl in declarations {
            if BUILTINS.iter().any(|(name, _)| *name == decl.name) {
                return Err(decl
                    .pos
                    .error(format!("'{}' is a built-in function.", decl.name)));
            }
            if scope
                .insert(decl.name.clone(), self.functions.len())
                .is_some()
            {
                return Err(decl
                    .pos
                    .error(format!("Function '{}' is already defined.", decl.name)));
            }
            self.functions.push(Declared {
                name:   decl.name.clone(),
                params: decl.params.len(),
                calls:  Vec::new(),
                pos:    decl.pos,
                body:   None,
            });
        }
        self.scopes.push(scope);
        for (index, decl) in declarations.iter().enumerate() {
            let mut body = Body {
                locals: decl.params.clone(),
                calls:  Vec::new(),
            };
            let mut lets = Vec::new();
            for (_, name, value) in &decl.lets {
                lets.push(self.node(value, &mut body)?);
                body.locals.push(name.clone());
            }
            let result = self.node(&decl.result, &mut body)?;
            let declared = &mut self.functions[first + index];
            declared.calls = body.calls;
            declared.body = Some(Function { lets, result });
        }
        inner(self)?;
        self.scopes.pop();
        Ok(())
    }

    fn block(&mut self, block: &Block) -> Result<()> {
        let pattern: Arc<[Pattern]> = self.pattern.clone().into();
        for allow in &block.allows {
            self.allow(allow, pattern.clone())?;
        }
        for inner in &block.matches {
            let (segments, captures) = (self.pattern.len(), self.captures.len());
            for part in &inner.pattern {
                if let Pattern::One(name) | Pattern::Many(name) = part {
                    self.captures.push(name.clone());
                }
                self.pattern.push(part.clone());
            }
            if self.pattern.len() > MAX_PATH_SEGMENTS {
                return Err(inner.pos.error("The path has more than 100 segments."));
            }
            if self.captures.len() > MAX_CAPTURES {
                return Err(inner.pos.error("The path has more than 20 variables."));
            }
            self.scope(&inner.body.functions, |c| c.block(&inner.body))?;
            self.pattern.truncate(segments);
            self.captures.truncate(captures);
        }
        Ok(())
    }

    fn allow(&mut self, allow: &Allow, pattern: Arc<[Pattern]>) -> Result<()> {
        if self.service == Service::Storage && self.version == 1 && allow.names_list {
            return Err(allow
                .pos
                .error("'list' needs rules_version = '2' in Cloud Storage rules."));
        }
        let condition = match &allow.condition {
            Some(condition) => Some(self.node(condition, &mut Body::default())?),
            None => None,
        };
        self.rules.push(Rule {
            pos: allow.pos,
            pattern,
            methods: allow.methods.clone(),
            condition,
        });
        Ok(())
    }

    fn nodes(&self, exprs: &[Expr], body: &mut Body) -> Result<Vec<Node>> {
        exprs.iter().map(|e| self.node(e, body)).collect()
    }

    fn boxed(&self, expr: &Expr, body: &mut Body) -> Result<Box<Node>> {
        self.node(expr, body).map(Box::new)
    }

    fn three(&self, [a, b, c]: &[Expr; 3], body: &mut Body) -> Result<Box<[Node; 3]>> {
        Ok(Box::new([
            self.node(a, body)?,
            self.node(b, body)?,
            self.node(c, body)?,
        ]))
    }

    fn node(&self, expr: &Expr, body: &mut Body) -> Result<Node> {
        let pos = expr.pos;
        let kind = match &expr.kind {
            ExprKind::Literal(value) => NodeKind::Literal(value.clone()),
            ExprKind::Name(name) => self
                .variable(name, body)
                .ok_or_else(|| pos.error(format!("Unknown variable '{name}'.")))?,
            ExprKind::Not(a) => NodeKind::Not(self.boxed(a, body)?),
            ExprKind::Negate(a) => NodeKind::Negate(self.boxed(a, body)?),
            ExprKind::Binary(op, a, b) => {
                NodeKind::Binary(*op, self.boxed(a, body)?, self.boxed(b, body)?)
            }
            ExprKind::Is(a, name) => {
                let known = TYPES.iter().find(|known| *known == name);
                let known = known.ok_or_else(|| pos.error(format!("Unknown type '{name}'.")))?;
                NodeKind::Is(self.boxed(a, body)?, known)
            }
            ExprKind::Conditional(items) => NodeKind::Conditional(self.three(items, body)?),
            ExprKind::Range(items) => NodeKind::Range(self.three(items, body)?),
            ExprKind::Field(target, name) => {
                let target = self.boxed(target, body)?;
                self.check_field(&target, name, pos)?;
                NodeKind::Field(target, name.clone())
            }
            ExprKind::Index(target, index) => {
                NodeKind::Index(self.boxed(target, body)?, self.boxed(index, body)?)
            }
            ExprKind::List(items) => NodeKind::List(self.nodes(items, body)?),
            ExprKind::Map(entries) => NodeKind::Map(
                entries
                    .iter()
                    .map(|(k, v)| Ok((self.node(k, body)?, self.node(v, body)?)))
                    .collect::<Result<_>>()?,
            ),
            ExprKind::Path(parts) => NodeKind::Path(self.path(parts, false, body)?),
            ExprKind::Call(name, args) => self.call(name, args, pos, body)?,
            ExprKind::MethodCall(receiver, name, args) => {
                self.method(receiver, name, args, pos, body)?
            }
        };
        Ok(Node { pos, kind })
    }

    fn variable(&self, name: &str, body: &Body) -> Option<NodeKind> {
        if let Some(index) = body.locals.iter().rposition(|local| local == name) {
            return Some(NodeKind::Local(index));
        }
        if let Some(index) = self.captures.iter().rposition(|capture| capture == name) {
            return Some(NodeKind::Capture(index));
        }
        match name {
            "request" => Some(NodeKind::Request),
            "resource" => Some(NodeKind::Resource),
            _ => None,
        }
    }

    /// Refuses properties that the documentation does not list, such as a misspelt
    /// `request.resorce`, which would otherwise only show up as an error for each request.
    fn check_field(&self, target: &Node, name: &str, pos: Pos) -> Result<()> {
        let firestore = self.service == Service::Firestore;
        let is_document = |node: &Node| match &node.kind {
            NodeKind::Resource => true,
            NodeKind::Field(inner, name) => {
                name == "resource" && matches!(inner.kind, NodeKind::Request)
            }
            _ => false,
        };
        let (what, known): (_, &[&str]) = if matches!(target.kind, NodeKind::Request) {
            let query = if firestore { "query" } else { "params" };
            (
                "request",
                &["auth", "method", "path", "resource", "time", query],
            )
        } else if firestore && is_document(target) {
            ("resource", &["__name__", "data", "id"])
        } else {
            return Ok(());
        };
        if known.contains(&name) {
            Ok(())
        } else {
            Err(pos.error(format!("Unknown property '{name}' of '{what}'.")))
        }
    }

    fn path(&self, parts: &[PathPart], for_bind: bool, body: &mut Body) -> Result<Vec<PathNode>> {
        parts
            .iter()
            .map(|part| match part {
                PathPart::Literal(text) => Ok(PathNode::Literal(text.clone())),
                PathPart::Expr(expr) => match &expr.kind {
                    ExprKind::Name(name) if for_bind && self.variable(name, body).is_none() => {
                        Ok(PathNode::Unbound(name.as_str().into()))
                    }
                    _ => self.node(expr, body).map(PathNode::Node),
                },
            })
            .collect()
    }

    fn call(&self, name: &str, args: &[Expr], pos: Pos, body: &mut Body) -> Result<NodeKind> {
        let user_function = self.scopes.iter().rev().find_map(|scope| scope.get(name));
        let Some(&id) = user_function else {
            return self.builtin(name, args, pos, body);
        };
        check_arity(name, self.functions[id].params, args.len(), pos)?;
        body.calls.push((id, pos));
        Ok(NodeKind::Function(id, self.nodes(args, body)?))
    }

    fn builtin(&self, name: &str, args: &[Expr], pos: Pos, body: &mut Body) -> Result<NodeKind> {
        let known = BUILTINS.iter().find(|(known, _)| *known == name);
        let &(name, arity) =
            known.ok_or_else(|| pos.error(format!("Unknown function '{name}'.")))?;
        if name.starts_with("hashing.") {
            return Err(pos.error(format!("'{name}' is not supported by this emulator.")));
        }
        let only_in = match name {
            "get" | "exists" | "getAfter" | "existsAfter" => Service::Firestore,
            "firestore.get" | "firestore.exists" => Service::Storage,
            _ => self.service,
        };
        if only_in != self.service {
            return Err(pos.error(format!(
                "'{name}' is only available in 'service {}'.",
                only_in.as_str()
            )));
        }
        check_arity(name, arity, args.len(), pos)?;
        Ok(NodeKind::Builtin(name, self.nodes(args, body)?))
    }

    fn method(
        &self,
        receiver: &Expr,
        name: &str,
        args: &[Expr],
        pos: Pos,
        body: &mut Body,
    ) -> Result<NodeKind> {
        if let ExprKind::Name(namespace) = &receiver.kind
            && NAMESPACES.contains(&namespace.as_str())
            && self.variable(namespace, body).is_none()
        {
            return self.builtin(&format!("{namespace}.{name}"), args, pos, body);
        }
        let known = METHODS.iter().find(|(known, _)| *known == name);
        let &(name, arity) = known.ok_or_else(|| pos.error(format!("Unknown method '{name}'.")))?;
        check_arity(name, arity, args.len(), pos)?;
        let receiver = match &receiver.kind {
            ExprKind::Path(parts) if name == "bind" => Box::new(Node {
                pos:  receiver.pos,
                kind: NodeKind::Path(self.path(parts, true, body)?),
            }),
            _ if name == "bind" => {
                return Err(pos.error("'bind' is only supported directly on a path."));
            }
            _ => self.boxed(receiver, body)?,
        };
        let regex = match (name, args.first().map(|arg| (&arg.kind, arg.pos))) {
            (
                "matches" | "replace" | "split",
                Some((ExprKind::Literal(Value::String(pattern)), pattern_pos)),
            ) => Some(
                re2::compile(pattern, name == "matches").map_err(|err| pattern_pos.error(err))?,
            ),
            _ => None,
        };
        Ok(NodeKind::Method(
            receiver,
            name,
            self.nodes(args, body)?,
            regex,
        ))
    }
}

fn check_arity(name: &str, expected: usize, found: usize, pos: Pos) -> Result<()> {
    if expected == found {
        Ok(())
    } else {
        Err(pos.error(format!(
            "'{name}' takes {expected} argument(s), found {found}."
        )))
    }
}
