use std::sync::Arc;

use crate::{LoadError, Method, Value};

/// Depth of an expression tree, such as the length of `a && b && c`. Bounds the evaluator's stack.
const MAX_EXPRESSION_DEPTH: usize = 200;
/// Brackets, right operands, prefix operators and conditionals inside each other. Bounds the
/// parser's stack.
const MAX_NESTING: usize = 60;
const MAX_MATCH_DEPTH: usize = 10;
const MAX_SOURCE_BYTES: usize = 256 * 1024;

type Result<T, E = LoadError> = std::result::Result<T, E>;

/// A 1-based source position. Columns count characters.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pos {
    pub(crate) line:   usize,
    pub(crate) column: usize,
}

impl Pos {
    pub(crate) fn error(self, message: impl Into<String>) -> LoadError {
        LoadError {
            line:    self.line,
            column:  self.column,
            message: message.into(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Source {
    pub(crate) version: u8,
    pub(crate) functions: Vec<FunctionDecl>,
    pub(crate) service: String,
    pub(crate) service_pos: Pos,
    pub(crate) body: Block,
}

#[derive(Debug, Default)]
pub(crate) struct Block {
    pub(crate) functions: Vec<FunctionDecl>,
    pub(crate) allows:    Vec<Allow>,
    pub(crate) matches:   Vec<Match>,
}

#[derive(Debug)]
pub(crate) struct Match {
    pub(crate) pos:     Pos,
    pub(crate) pattern: Vec<Pattern>,
    pub(crate) body:    Block,
}

#[derive(Clone, Debug)]
pub(crate) enum Pattern {
    Literal(Arc<str>),
    /// `{name}`
    One(String),
    /// `{name=**}`
    Many(String),
}

#[derive(Debug)]
pub(crate) struct Allow {
    pub(crate) pos: Pos,
    pub(crate) methods: Vec<Method>,
    pub(crate) names_list: bool,
    pub(crate) condition: Option<Expr>,
}

#[derive(Debug)]
pub(crate) struct FunctionDecl {
    pub(crate) pos:    Pos,
    pub(crate) name:   String,
    pub(crate) params: Vec<String>,
    pub(crate) lets:   Vec<(Pos, String, Expr)>,
    pub(crate) result: Expr,
}

#[derive(Debug)]
pub(crate) struct Expr {
    pub(crate) pos:   Pos,
    pub(crate) depth: usize,
    pub(crate) kind:  ExprKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BinaryOp {
    Or,
    And,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    In,
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}

#[derive(Debug)]
pub(crate) enum ExprKind {
    Literal(Value),
    Name(String),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    Is(Box<Expr>, String),
    Conditional(Box<[Expr; 3]>),
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Range(Box<[Expr; 3]>),
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Path(Vec<PathPart>),
    Call(String, Vec<Expr>),
    MethodCall(Box<Expr>, String, Vec<Expr>),
}

#[derive(Debug)]
pub(crate) enum PathPart {
    Literal(Arc<str>),
    Expr(Expr),
}

pub(crate) fn parse(source: &str) -> Result<Source> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Pos {
            line:   1,
            column: 1,
        }
        .error("The ruleset is larger than 256 KB."));
    }
    let mut parser = Parser {
        chars:   source.chars().collect(),
        index:   0,
        pos:     Pos {
            line:   1,
            column: 1,
        },
        nesting: 0,
    };
    parser.source()
}

struct Parser {
    chars:   Vec<char>,
    index:   usize,
    pos:     Pos,
    nesting: usize,
}

fn is_word_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_segment(c: char) -> bool {
    is_word(c) || matches!(c, '-' | '.')
}

impl Parser {
    // ---- Characters ----------------------------------------------------------------------------

    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn looking_at(&self, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(i, c)| self.chars.get(self.index + i) == Some(&c))
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.index += 1;
        if c == '\n' {
            self.pos.line += 1;
            self.pos.column = 1;
        } else {
            self.pos.column += 1;
        }
        Some(c)
    }

    fn advance(&mut self, count: usize) {
        for _ in 0..count {
            self.bump();
        }
    }

    fn unexpected<T>(&self, expected: &str) -> Result<T> {
        let found = match self.peek() {
            None => "Unexpected end of file".to_owned(),
            Some(c) if is_word(c) => {
                let word: String = self.chars[self.index..]
                    .iter()
                    .take_while(|c| is_word(**c))
                    .take(40)
                    .collect();
                format!("Unexpected '{word}'")
            }
            Some(c) => format!("Unexpected '{}'", c.escape_debug()),
        };
        Err(self.pos.error(format!("{found}, expected {expected}.")))
    }

    // ---- Tokens --------------------------------------------------------------------------------

    /// Skips white space and comments.
    fn skip(&mut self) -> Result<()> {
        loop {
            if matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
                self.bump();
            } else if self.looking_at("//") {
                while !matches!(self.peek(), None | Some('\n')) {
                    self.bump();
                }
            } else if self.looking_at("/*") {
                let start = self.pos;
                self.advance(2);
                while !self.looking_at("*/") {
                    if self.bump().is_none() {
                        return Err(start.error("Unterminated comment."));
                    }
                }
                self.advance(2);
            } else {
                return Ok(());
            }
        }
    }

    fn eat(&mut self, symbol: &str) -> Result<bool> {
        self.skip()?;
        let found = self.looking_at(symbol);
        if found {
            self.advance(symbol.len());
        }
        Ok(found)
    }

    fn expect(&mut self, symbol: &str) -> Result<()> {
        if self.eat(symbol)? {
            Ok(())
        } else {
            self.unexpected(&format!("'{symbol}'"))
        }
    }

    fn at_word(&mut self, word: &str) -> Result<bool> {
        self.skip()?;
        Ok(self.looking_at(word)
            && !self
                .chars
                .get(self.index + word.len())
                .is_some_and(|c| is_word(*c)))
    }

    fn eat_word(&mut self, word: &str) -> Result<bool> {
        let found = self.at_word(word)?;
        if found {
            self.advance(word.len());
        }
        Ok(found)
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.eat_word(word)? {
            Ok(())
        } else {
            self.unexpected(&format!("'{word}'"))
        }
    }

    /// Any word, including keywords. Used where only a name can stand, such as after a dot.
    fn word(&mut self, expected: &str) -> Result<String> {
        self.skip()?;
        if !self.peek().is_some_and(is_word_start) {
            return self.unexpected(expected);
        }
        Ok(self.take_while(is_word))
    }

    fn name(&mut self, expected: &str) -> Result<String> {
        self.skip()?;
        let pos = self.pos;
        let word = self.word(expected)?;
        if is_reserved(&word) {
            return Err(pos.error(format!("'{word}' is a reserved word, expected {expected}.")));
        }
        Ok(word)
    }

    fn take_while(&mut self, accept: fn(char) -> bool) -> String {
        let mut text = String::new();
        while let Some(c) = self.peek().filter(|c| accept(*c)) {
            text.push(c);
            self.bump();
        }
        text
    }

    /// The part of a string or bytes literal after its opening quote.
    fn quoted(&mut self, start: Pos, bytes: bool) -> Result<Vec<u8>> {
        let quote = self.bump();
        let mut out = Vec::new();
        let push = |out: &mut Vec<u8>, c: char| {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        };
        loop {
            let pos = self.pos;
            let c = match self.bump() {
                None | Some('\n') => return Err(start.error("Unterminated string.")),
                c if c == quote => return Ok(out),
                Some('\\') => {
                    let Some(escape) = self.bump() else {
                        return Err(start.error("Unterminated string."));
                    };
                    match escape {
                        '\\' | '\'' | '"' | '`' | '?' => escape,
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        'a' => '\x07',
                        'b' => '\x08',
                        'f' => '\x0C',
                        'v' => '\x0B',
                        'x' | 'u' | '0'..='3' => {
                            let (radix, digits, mut code) = match escape {
                                'x' => (16, 2, 0),
                                'u' if !bytes => (16, 4, 0),
                                '0'..='3' => (8, 2, u32::from(escape) - u32::from('0')),
                                _ => return Err(pos.error("Invalid escape sequence.")),
                            };
                            for _ in 0..digits {
                                let Some(digit) = self.peek().and_then(|c| c.to_digit(radix))
                                else {
                                    return Err(pos.error("Invalid escape sequence."));
                                };
                                self.bump();
                                code = code * radix + digit;
                            }
                            if bytes {
                                out.push(code as u8);
                                continue;
                            }
                            char::from_u32(code)
                                .ok_or_else(|| pos.error("Invalid escape sequence."))?
                        }
                        _ => {
                            return Err(pos.error(format!(
                                "Unknown escape sequence '\\{}'.",
                                escape.escape_debug()
                            )));
                        }
                    }
                }
                Some(c) => c,
            };
            push(&mut out, c);
        }
    }

    fn string(&mut self) -> Result<Arc<str>> {
        let start = self.pos;
        let bytes = self.quoted(start, false)?;
        String::from_utf8(bytes)
            .map(Into::into)
            .map_err(|_| start.error("Invalid string."))
    }

    // ---- Declarations --------------------------------------------------------------------------

    fn source(&mut self) -> Result<Source> {
        let mut version = 1;
        if self.eat_word("rules_version")? {
            self.expect("=")?;
            self.skip()?;
            let pos = self.pos;
            if !matches!(self.peek(), Some('\'' | '"')) {
                return self.unexpected("'1' or '2' in quotes");
            }
            version = match &*self.string()? {
                "1" => 1,
                "2" => 2,
                other => {
                    return Err(pos.error(format!("Unknown rules version '{other}'.")));
                }
            };
            self.eat(";")?;
        }
        let mut functions = Vec::new();
        while self.at_word("function")? {
            functions.push(self.function(version)?);
        }
        self.expect_word("service")?;
        self.skip()?;
        let service_pos = self.pos;
        let mut service = self.word("a service name")?;
        while self.eat(".")? {
            service.push('.');
            service.push_str(&self.word("a service name")?);
        }
        let body = self.block(version, 0)?;
        self.skip()?;
        if self.at_word("service")? {
            return Err(self.pos.error("Only one service per ruleset is allowed."));
        }
        if self.peek().is_some() {
            return self.unexpected("the end of the file");
        }
        Ok(Source {
            version,
            functions,
            service,
            service_pos,
            body,
        })
    }

    fn block(&mut self, version: u8, depth: usize) -> Result<Block> {
        self.expect("{")?;
        let mut block = Block::default();
        while !self.eat("}")? {
            let pos = self.pos;
            if self.at_word("function")? {
                block.functions.push(self.function(version)?);
            } else if self.eat_word("match")? {
                if depth == MAX_MATCH_DEPTH {
                    return Err(pos.error("More than 10 nested match statements."));
                }
                let pattern = self.pattern(version)?;
                self.skip()?;
                let body_pos = self.pos;
                let body = self.block(version, depth + 1)?;
                if body.functions.is_empty() && body.allows.is_empty() && body.matches.is_empty() {
                    return Err(body_pos.error("The match body is empty."));
                }
                block.matches.push(Match { pos, pattern, body });
            } else if depth > 0 && self.eat_word("allow")? {
                block.allows.push(self.allow(pos)?);
            } else if depth > 0 {
                return self.unexpected("'allow', 'match', 'function' or '}'");
            } else {
                return self.unexpected("'match', 'function' or '}'");
            }
        }
        Ok(block)
    }

    fn pattern(&mut self, version: u8) -> Result<Vec<Pattern>> {
        self.skip()?;
        let start = self.pos;
        if self.peek() != Some('/') {
            return self.unexpected("a path that starts with '/'");
        }
        let mut pattern = Vec::new();
        let mut many = 0;
        while self.peek() == Some('/') {
            self.bump();
            if self.peek() == Some('{') {
                self.bump();
                let name = self.name("a variable name")?;
                if self.eat("=")? {
                    self.expect("**")?;
                    many += 1;
                    pattern.push(Pattern::Many(name));
                } else {
                    pattern.push(Pattern::One(name));
                }
                self.expect("}")?;
            } else {
                pattern.push(Pattern::Literal(self.literal_segment()?));
            }
        }
        if many > 1 {
            return Err(start.error("Only one recursive wildcard per match statement is allowed."));
        }
        if version == 1 && many == 1 && !matches!(pattern.last(), Some(Pattern::Many(_))) {
            return Err(start.error(
                "In rules version 1 a recursive wildcard must be the last part of a match \
                 statement.",
            ));
        }
        Ok(pattern)
    }

    fn literal_segment(&mut self) -> Result<Arc<str>> {
        if self.looking_at("(default)") {
            self.advance("(default)".len());
            return Ok("(default)".into());
        }
        if !self.peek().is_some_and(is_segment) {
            return self.unexpected("a path segment");
        }
        Ok(self.take_while(is_segment).into())
    }

    fn allow(&mut self, pos: Pos) -> Result<Allow> {
        let mut methods = Vec::new();
        let mut names_list = false;
        loop {
            self.skip()?;
            let method_pos = self.pos;
            let method = self.word("a method such as 'read' or 'write'")?;
            methods.extend_from_slice(match &*method {
                "read" => &[Method::Get, Method::List],
                "write" => &[Method::Create, Method::Update, Method::Delete],
                "get" => &[Method::Get],
                "list" => {
                    names_list = true;
                    &[Method::List]
                }
                "create" => &[Method::Create],
                "update" => &[Method::Update],
                "delete" => &[Method::Delete],
                _ => return Err(method_pos.error(format!("Unknown method '{method}'."))),
            });
            if !self.eat(",")? {
                break;
            }
        }
        let condition = if self.eat(":")? {
            self.expect_word("if")?;
            Some(self.expression()?)
        } else {
            None
        };
        self.end_of_statement()?;
        Ok(Allow {
            pos,
            methods,
            names_list,
            condition,
        })
    }

    /// The documentation's own examples leave out the semicolon before a new statement.
    fn end_of_statement(&mut self) -> Result<()> {
        if self.eat(";")?
            || self.peek() == Some('}')
            || self.at_word("allow")?
            || self.at_word("match")?
            || self.at_word("function")?
        {
            Ok(())
        } else {
            self.unexpected("';'")
        }
    }

    fn function(&mut self, version: u8) -> Result<FunctionDecl> {
        self.expect_word("function")?;
        self.skip()?;
        let pos = self.pos;
        let name = self.name("a function name")?;
        self.expect("(")?;
        let mut params = Vec::new();
        while !self.eat(")")? {
            if !params.is_empty() {
                self.expect(",")?;
            }
            let param_pos = self.pos;
            let param = self.name("a parameter name")?;
            if params.contains(&param) {
                return Err(param_pos.error(format!("Duplicate parameter '{param}'.")));
            }
            params.push(param);
        }
        if params.len() > 7 {
            return Err(pos.error("A function can have at most 7 parameters."));
        }
        self.expect("{")?;
        let mut lets: Vec<(Pos, String, Expr)> = Vec::new();
        while self.at_word("let")? {
            let let_pos = self.pos;
            if version == 1 {
                return Err(let_pos.error("'let' needs rules_version = '2'."));
            }
            if lets.len() == 10 {
                return Err(let_pos.error("A function can have at most 10 let bindings."));
            }
            self.expect_word("let")?;
            let name = self.name("a variable name")?;
            if params.contains(&name) || lets.iter().any(|(_, other, _)| *other == name) {
                return Err(let_pos.error(format!("Duplicate variable '{name}'.")));
            }
            self.expect("=")?;
            let value = self.expression()?;
            self.expect(";")?;
            lets.push((let_pos, name, value));
        }
        self.expect_word("return")?;
        let result = self.expression()?;
        self.eat(";")?;
        self.expect("}")?;
        Ok(FunctionDecl {
            pos,
            name,
            params,
            lets,
            result,
        })
    }

    // ---- Expressions ---------------------------------------------------------------------------

    fn node(&self, pos: Pos, kind: ExprKind) -> Result<Expr> {
        use ExprKind::*;
        let depth_of = |items: &[Expr]| items.iter().map(|e| e.depth).max().unwrap_or(0);
        let depth = 1 + match &kind {
            Literal(_) | Name(_) => 0,
            Not(a) | Negate(a) | Is(a, _) | Field(a, _) => a.depth,
            Binary(_, a, b) | Index(a, b) => a.depth.max(b.depth),
            Conditional(items) | Range(items) => depth_of(&**items),
            List(items) | Call(_, items) => depth_of(items),
            MethodCall(receiver, _, args) => receiver.depth.max(depth_of(args)),
            Map(entries) => entries
                .iter()
                .map(|(k, v)| k.depth.max(v.depth))
                .max()
                .unwrap_or(0),
            Path(parts) => parts
                .iter()
                .map(|part| match part {
                    PathPart::Literal(_) => 0,
                    PathPart::Expr(e) => e.depth,
                })
                .max()
                .unwrap_or(0),
        };
        if depth > MAX_EXPRESSION_DEPTH {
            return Err(pos.error("The expression is nested too deeply."));
        }
        Ok(Expr { pos, depth, kind })
    }

    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.nesting == MAX_NESTING {
            return Err(self.pos.error("The expression is nested too deeply."));
        }
        self.nesting += 1;
        let result = parse(self);
        self.nesting -= 1;
        result
    }

    fn expression(&mut self) -> Result<Expr> {
        self.nested(|p| {
            let condition = p.binary(0)?;
            let pos = p.pos;
            if !p.eat("?")? {
                return Ok(condition);
            }
            let if_true = p.expression()?;
            p.expect(":")?;
            let if_false = p.expression()?;
            p.node(
                pos,
                ExprKind::Conditional(Box::new([condition, if_true, if_false])),
            )
        })
    }

    /// Left-associative operators by precedence climbing.
    fn binary(&mut self, min_level: u8) -> Result<Expr> {
        let mut left = self.unary()?;
        loop {
            self.skip()?;
            let pos = self.pos;
            if min_level <= 2 && self.at_word("is")? {
                self.expect_word("is")?;
                let type_name = self.word("a type name")?;
                left = self.node(pos, ExprKind::Is(Box::new(left), type_name))?;
                continue;
            }
            let Some((op, level, length)) = self.peek_operator()? else {
                return Ok(left);
            };
            if level < min_level {
                return Ok(left);
            }
            self.advance(length);
            let right = self.nested(|p| p.binary(level + 1))?;
            left = self.node(pos, ExprKind::Binary(op, Box::new(left), Box::new(right)))?;
        }
    }

    fn peek_operator(&mut self) -> Result<Option<(BinaryOp, u8, usize)>> {
        use BinaryOp::*;
        const OPERATORS: [(&str, BinaryOp, u8); 13] = [
            ("||", Or, 0),
            ("&&", And, 1),
            ("==", Equal, 2),
            ("!=", NotEqual, 2),
            ("<=", LessOrEqual, 2),
            (">=", GreaterOrEqual, 2),
            ("<", Less, 2),
            (">", Greater, 2),
            ("+", Add, 3),
            ("-", Subtract, 3),
            ("*", Multiply, 4),
            ("/", Divide, 4),
            ("%", Remainder, 4),
        ];
        if self.at_word("in")? {
            return Ok(Some((In, 2, 2)));
        }
        Ok(OPERATORS
            .iter()
            .find(|(symbol, ..)| self.looking_at(symbol))
            .map(|&(symbol, op, level)| (op, level, symbol.len())))
    }

    fn unary(&mut self) -> Result<Expr> {
        self.skip()?;
        let pos = self.pos;
        match self.peek() {
            Some('!') => {
                self.bump();
                let operand = self.nested(Self::unary)?;
                self.node(pos, ExprKind::Not(Box::new(operand)))
            }
            Some('-') => {
                self.bump();
                self.skip()?;
                if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    let literal = self.number(true)?;
                    let literal = self.node(pos, ExprKind::Literal(literal))?;
                    return self.postfix(literal);
                }
                let operand = self.nested(Self::unary)?;
                self.node(pos, ExprKind::Negate(Box::new(operand)))
            }
            _ => {
                let primary = self.primary()?;
                self.postfix(primary)
            }
        }
    }

    fn postfix(&mut self, mut expr: Expr) -> Result<Expr> {
        loop {
            self.skip()?;
            let pos = self.pos;
            let kind = if self.eat(".")? {
                self.skip()?;
                let name_pos = self.pos;
                let name = self.word("a name")?;
                if self.eat("(")? {
                    let args = self.items(")")?;
                    let kind = ExprKind::MethodCall(Box::new(expr), name, args);
                    expr = self.node(name_pos, kind)?;
                    continue;
                }
                ExprKind::Field(Box::new(expr), name)
            } else if self.eat("[")? {
                let index = self.expression()?;
                let kind = if self.eat(":")? {
                    let end = self.expression()?;
                    ExprKind::Range(Box::new([expr, index, end]))
                } else {
                    ExprKind::Index(Box::new(expr), Box::new(index))
                };
                self.expect("]")?;
                kind
            } else {
                return Ok(expr);
            };
            expr = self.node(pos, kind)?;
        }
    }

    /// Comma-separated expressions up to and including `end`.
    fn items(&mut self, end: &str) -> Result<Vec<Expr>> {
        let mut items = Vec::new();
        while !self.eat(end)? {
            if !items.is_empty() {
                self.expect(",")?;
            }
            items.push(self.expression()?);
        }
        Ok(items)
    }

    fn primary(&mut self) -> Result<Expr> {
        self.skip()?;
        let pos = self.pos;
        let kind = match self.peek() {
            Some('(') => {
                self.bump();
                let inner = self.expression()?;
                self.expect(")")?;
                return Ok(inner);
            }
            Some('[') => {
                self.bump();
                ExprKind::List(self.items("]")?)
            }
            Some('{') => {
                self.bump();
                let mut entries = Vec::new();
                while !self.eat("}")? {
                    if !entries.is_empty() {
                        self.expect(",")?;
                    }
                    let key = self.expression()?;
                    self.expect(":")?;
                    entries.push((key, self.expression()?));
                }
                ExprKind::Map(entries)
            }
            Some('/') => ExprKind::Path(self.path()?),
            Some('\'' | '"') => ExprKind::Literal(Value::String(self.string()?)),
            Some('b') if self.looking_at("b'") || self.looking_at("b\"") => {
                self.bump();
                ExprKind::Literal(Value::Bytes(self.quoted(pos, true)?.into()))
            }
            Some(c) if c.is_ascii_digit() => ExprKind::Literal(self.number(false)?),
            Some(c) if is_word_start(c) => {
                if self.eat_word("true")? {
                    ExprKind::Literal(Value::Bool(true))
                } else if self.eat_word("false")? {
                    ExprKind::Literal(Value::Bool(false))
                } else if self.eat_word("null")? {
                    ExprKind::Literal(Value::Null)
                } else {
                    let name = self.name("an expression")?;
                    if self.eat("(")? {
                        ExprKind::Call(name, self.items(")")?)
                    } else {
                        ExprKind::Name(name)
                    }
                }
            }
            _ => return self.unexpected("an expression"),
        };
        self.node(pos, kind)
    }

    fn path(&mut self) -> Result<Vec<PathPart>> {
        let mut parts = Vec::new();
        while self.peek() == Some('/') {
            self.bump();
            if self.looking_at("$(") {
                self.advance(2);
                let value = self.expression()?;
                self.expect(")")?;
                parts.push(PathPart::Expr(value));
            } else {
                parts.push(PathPart::Literal(self.literal_segment()?));
            }
        }
        Ok(parts)
    }

    fn number(&mut self, negative: bool) -> Result<Value> {
        let pos = self.pos;
        let mut text = String::from(if negative { "-" } else { "" });
        text += &self.take_while(|c| c.is_ascii_digit());
        let mut float = false;
        if self.peek() == Some('.')
            && self
                .chars
                .get(self.index + 1)
                .is_some_and(char::is_ascii_digit)
        {
            float = true;
            self.bump();
            text.push('.');
            text += &self.take_while(|c| c.is_ascii_digit());
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            float = true;
            self.bump();
            text.push('e');
            if let Some(sign @ ('+' | '-')) = self.peek() {
                self.bump();
                text.push(sign);
            }
            text += &self.take_while(|c| c.is_ascii_digit());
        }
        let value = if self.peek().is_some_and(is_word_start) {
            None
        } else if float {
            text.parse().ok().map(Value::Float)
        } else {
            text.parse().ok().map(Value::Int)
        };
        value.ok_or_else(|| pos.error("Invalid number."))
    }
}

fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "allow"
            | "false"
            | "function"
            | "if"
            | "in"
            | "is"
            | "let"
            | "match"
            | "null"
            | "return"
            | "service"
            | "true"
    )
}
