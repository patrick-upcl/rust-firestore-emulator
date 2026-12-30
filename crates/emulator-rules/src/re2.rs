//! Turns RE2 patterns into patterns for the `regex` crate.
//!
//! Syntax: <https://github.com/google/re2/wiki/Syntax>. The two libraries share their matching
//! semantics but not all syntax, and some shared syntax differs in meaning (`\d` is ASCII-only in
//! RE2; `[a&&b]` is an intersection in `regex`). Everything is therefore re-written explicitly, and
//! what has no equivalent is refused.

use std::fmt::Write as _;

use regex::{Regex, RegexBuilder};

const MAX_REPEAT: u32 = 1000;
const MAX_GROUP_DEPTH: usize = 100;
const MAX_COMPILED_BYTES: usize = 1 << 20;

/// Compiles `pattern`; with `whole` it has to match the complete text.
pub(crate) fn compile(pattern: &str, whole: bool) -> Result<Regex, String> {
    let invalid = |why: String| format!("Invalid regular expression '{pattern}': {why}");
    let translated = translate(pattern).map_err(invalid)?;
    let translated = if whole {
        format!(r"\A(?:{translated})\z")
    } else {
        translated
    };
    RegexBuilder::new(&translated)
        .size_limit(MAX_COMPILED_BYTES)
        .build()
        .map_err(|err| {
            invalid(match err {
                regex::Error::CompiledTooBig(_) => "it is too large".to_owned(),
                _ => "bad syntax".to_owned(),
            })
        })
}

fn translate(pattern: &str) -> Result<String, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut t = Translator {
        chars: &chars,
        index: 0,
        out:   String::with_capacity(pattern.len() * 2),
    };
    t.run()?;
    Ok(t.out)
}

struct Translator<'a> {
    chars: &'a [char],
    index: usize,
    out:   String,
}

/// A single character is a possible end of a range, a class is not.
enum ClassItem {
    Char(char),
    Class(String),
}

impl Translator<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        self.index += 1;
        c
    }

    fn eat(&mut self, text: &str) -> bool {
        let found = text
            .chars()
            .enumerate()
            .all(|(i, c)| self.chars.get(self.index + i) == Some(&c));
        if found {
            self.index += text.chars().count();
        }
        found
    }

    fn literal(&mut self, c: char) {
        // Writing to a string cannot fail.
        let _ = write!(self.out, "\\x{{{:X}}}", u32::from(c));
    }

    fn run(&mut self) -> Result<(), String> {
        let mut groups = 0;
        // Whether a repetition operator can follow.
        let mut repeatable = false;
        while let Some(c) = self.next() {
            let was_repeatable = std::mem::replace(&mut repeatable, true);
            match c {
                '\\' => self.escape()?,
                '[' => self.class()?,
                '.' => self.out.push('.'),
                '^' | '$' => self.out.push(c),
                '|' => {
                    self.out.push('|');
                    repeatable = false;
                }
                '(' => {
                    groups += 1;
                    if groups > MAX_GROUP_DEPTH {
                        return Err("it is nested too deeply".to_owned());
                    }
                    if self.group()? {
                        groups -= 1;
                    }
                    repeatable = false;
                }
                ')' => {
                    if groups == 0 {
                        return Err("unexpected ')'".to_owned());
                    }
                    groups -= 1;
                    self.out.push(')');
                }
                '*' | '+' | '?' => {
                    self.repeat(was_repeatable, &c.to_string())?;
                    repeatable = false;
                }
                '{' => match self.counted_repeat()? {
                    Some(count) => {
                        self.repeat(was_repeatable, &count)?;
                        repeatable = false;
                    }
                    None => self.literal('{'),
                },
                c => self.literal(c),
            }
        }
        if groups > 0 {
            return Err("missing ')'".to_owned());
        }
        Ok(())
    }

    fn repeat(&mut self, allowed: bool, operator: &str) -> Result<(), String> {
        if !allowed {
            return Err(format!("nothing to repeat before '{operator}'"));
        }
        self.out.push_str(operator);
        if self.eat("?") {
            self.out.push('?');
        }
        Ok(())
    }

    /// `{n}`, `{n,}` or `{n,m}` after the brace; anything else leaves the brace a literal.
    fn counted_repeat(&mut self) -> Result<Option<String>, String> {
        let rest = &self.chars[self.index..];
        let Some(end) = rest.iter().position(|c| *c == '}') else {
            return Ok(None);
        };
        let body: String = rest[..end].iter().collect();
        let (min, max) = match body.split_once(',') {
            Some((min, max)) => (min, Some(max)),
            None => (body.as_str(), None),
        };
        let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !is_number(min) || max.is_some_and(|max| !max.is_empty() && !is_number(max)) {
            return Ok(None);
        }
        let parse = |s: &str| s.parse().ok().filter(|n: &u32| *n <= MAX_REPEAT);
        let low = parse(min).ok_or("a repeat count is over 1000")?;
        if let Some(max) = max.filter(|max| !max.is_empty()) {
            let high = parse(max).ok_or("a repeat count is over 1000")?;
            if high < low {
                return Err("a repeat range is reversed".to_owned());
            }
        }
        self.index += end + 1;
        Ok(Some(format!("{{{body}}}")))
    }

    /// The part of a group after `(`. Returns `true` when it was only flags, such as `(?i)`.
    fn group(&mut self) -> Result<bool, String> {
        self.out.push('(');
        if !self.eat("?") {
            return Ok(false);
        }
        if self.eat("P<") || self.eat("<") {
            if matches!(self.peek(), Some('=' | '!')) {
                return Err("look-behind is not supported".to_owned());
            }
            self.out.push_str("?P<");
            loop {
                match self.next() {
                    Some('>') if !self.out.ends_with('<') => break,
                    Some(c) if c.is_ascii_alphanumeric() || c == '_' => self.out.push(c),
                    _ => return Err("bad group name".to_owned()),
                }
            }
            self.out.push('>');
            return Ok(false);
        }
        self.out.push('?');
        let mut negated = false;
        loop {
            match self.next() {
                Some(c @ ('i' | 'm' | 's' | 'U')) => self.out.push(c),
                Some('-') if !negated => {
                    negated = true;
                    self.out.push('-');
                }
                Some(end @ (':' | ')')) if !self.out.ends_with('-') => {
                    if end == ')' && self.out.ends_with('?') {
                        return Err("missing flags in '(?)'".to_owned());
                    }
                    self.out.push(end);
                    return Ok(end == ')');
                }
                _ => return Err("unsupported group".to_owned()),
            }
        }
    }

    fn escape(&mut self) -> Result<(), String> {
        match self.peek() {
            Some('b') => {
                self.index += 1;
                self.out.push_str(r"(?-u:\b)");
            }
            Some(c @ ('A' | 'z')) => {
                self.index += 1;
                self.out.push('\\');
                self.out.push(c);
            }
            Some('Q') => {
                self.index += 1;
                while self.index < self.chars.len() && !self.eat("\\E") {
                    let c = self.chars[self.index];
                    self.index += 1;
                    self.literal(c);
                }
            }
            _ => match self.escaped_item()? {
                ClassItem::Char(c) => self.literal(c),
                ClassItem::Class(class) => self.out.push_str(&class),
            },
        }
        Ok(())
    }

    /// Escapes that mean the same inside and outside brackets, after the backslash.
    fn escaped_item(&mut self) -> Result<ClassItem, String> {
        let c = self.next().ok_or("trailing '\\'")?;
        let class = |s: &str| Ok(ClassItem::Class(s.to_owned()));
        Ok(ClassItem::Char(match c {
            'd' => return class("[0-9]"),
            'D' => return class("[^0-9]"),
            'w' => return class("[0-9A-Za-z_]"),
            'W' => return class("[^0-9A-Za-z_]"),
            's' => return class(r"[\t\n\x0C\r ]"),
            'S' => return class(r"[^\t\n\x0C\r ]"),
            'p' | 'P' => return self.unicode_class(c),
            'a' => '\x07',
            'f' => '\x0C',
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            'v' => '\x0B',
            'x' => {
                let digits: String = if self.eat("{") {
                    let rest = &self.chars[self.index..];
                    let end = rest.iter().position(|c| *c == '}').ok_or("bad '\\x'")?;
                    self.index += end + 1;
                    rest[..end].iter().collect()
                } else {
                    let digits = self.chars.get(self.index..self.index + 2);
                    self.index += 2;
                    digits.ok_or("bad '\\x'")?.iter().collect()
                };
                if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("bad '\\x'".to_owned());
                }
                u32::from_str_radix(&digits, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or("bad '\\x'")?
            }
            c if c.is_ascii_punctuation() => c,
            c => return Err(format!("unsupported escape '\\{c}'")),
        }))
    }

    /// `\pN`, `\p{Lu}`, `\P{Lu}` and `\p{^Lu}`.
    fn unicode_class(&mut self, kind: char) -> Result<ClassItem, String> {
        // General categories only: the names RE2 and `regex` agree on.
        const CATEGORIES: [&str; 36] = [
            "C", "Cc", "Cf", "Co", "L", "Ll", "Lm", "Lo", "Lt", "Lu", "M", "Mc", "Me", "Mn", "N",
            "Nd", "Nl", "No", "P", "Pc", "Pd", "Pe", "Pf", "Pi", "Po", "Ps", "S", "Sc", "Sk", "Sm",
            "So", "Z", "Zl", "Zp", "Zs", "Any",
        ];
        let mut negated = kind == 'P';
        let name: String = if self.eat("{") {
            negated ^= self.eat("^");
            let rest = &self.chars[self.index..];
            let end = rest.iter().position(|c| *c == '}').ok_or("bad '\\p'")?;
            self.index += end + 1;
            rest[..end].iter().collect()
        } else {
            self.next().into_iter().collect()
        };
        if !CATEGORIES.contains(&name.as_str()) {
            return Err(format!("unsupported character class '\\{kind}{{{name}}}'"));
        }
        let kind = if negated { 'P' } else { 'p' };
        Ok(ClassItem::Class(format!("\\{kind}{{{name}}}")))
    }

    /// The part of a bracket expression after `[`.
    fn class(&mut self) -> Result<(), String> {
        const MISSING: &str = "missing ']'";
        self.out.push('[');
        if self.eat("^") {
            self.out.push('^');
        }
        let mut first = true;
        loop {
            if !first && self.eat("]") {
                self.out.push(']');
                return Ok(());
            }
            first = false;
            let start = match self.class_item()?.ok_or(MISSING)? {
                ClassItem::Class(class) => {
                    self.out.push_str(&class);
                    continue;
                }
                ClassItem::Char(c) => c,
            };
            self.literal(start);
            let range = self.peek() == Some('-')
                && self.chars.get(self.index + 1).is_some_and(|c| *c != ']');
            if range {
                self.index += 1;
                match self.class_item()?.ok_or(MISSING)? {
                    ClassItem::Char(end) if start <= end => {
                        self.out.push('-');
                        self.literal(end);
                    }
                    _ => return Err("bad character class range".to_owned()),
                }
            }
        }
    }

    fn class_item(&mut self) -> Result<Option<ClassItem>, String> {
        const POSIX: [&str; 14] = [
            "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph", "lower", "print",
            "punct", "space", "upper", "word", "xdigit",
        ];
        if self.chars[self.index.min(self.chars.len())..].starts_with(&['[', ':']) {
            let rest: String = self.chars[self.index + 2..].iter().take(9).collect();
            let known = rest
                .split_once(":]")
                .is_some_and(|(name, _)| POSIX.contains(&name.strip_prefix('^').unwrap_or(name)));
            if !known {
                return Err("bad character class name".to_owned());
            }
            let length = 4 + rest.find(":]").unwrap_or(0);
            let class = self.chars[self.index..self.index + length].iter().collect();
            self.index += length;
            return Ok(Some(ClassItem::Class(class)));
        }
        match self.next() {
            None => Ok(None),
            Some('\\') => self.escaped_item().map(Some),
            Some(c) => Ok(Some(ClassItem::Char(c))),
        }
    }
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;
    use rstest::rstest;

    use super::*;

    // Syntax and character classes: https://github.com/google/re2/wiki/Syntax
    #[googletest::gtest]
    #[rstest]
    #[case::whole_text("b", "abc", false)]
    #[case::alternation_is_anchored("a|bc", "abc", false)]
    #[case::dollar_is_end_of_text("a$", "a\n", false)]
    #[case::dot_excludes_newline("a.b", "a\nb", false)]
    #[case::dot_with_flag_s("(?s)a.b", "a\nb", true)]
    #[case::digit_is_ascii(r"\d", "١", false)]
    #[case::word_is_ascii(r"\w", "é", false)]
    #[case::space_excludes_vertical_tab(r"\s", "\u{B}", false)]
    #[case::word_boundary(r"a\b.*", "a b", true)]
    #[case::case_insensitive("(?i)ABC", "abc", true)]
    #[case::scoped_flag("(?i:A)B", "aB", true)]
    #[case::scoped_flag_ends("(?i:A)B", "ab", false)]
    #[case::ampersands_are_literal("[a&&b]", "&", true)]
    #[case::nested_bracket_is_literal("[[a]", "[", true)]
    #[case::leading_bracket("[]a]", "]", true)]
    #[case::negated_leading_bracket("[^]a]", "b", true)]
    #[case::trailing_dash("[a-]", "-", true)]
    #[case::class_escape(r"[\d-]", "-", true)]
    #[case::posix("[[:alpha:]_]+", "a_", true)]
    #[case::posix_negated("[[:^digit:]]", "1", false)]
    #[case::unicode_category(r"\p{Lu}\pN", "É1", true)]
    #[case::unicode_negated(r"\p{^Lu}", "É", false)]
    #[case::brace_literal("a{,2}", "a{,2}", true)]
    #[case::repeat("a{2,3}", "aa", true)]
    #[case::lazy("a+?b", "aab", true)]
    #[case::quoted(r"\Qa.b\E+", "a.bb", true)]
    #[case::hex(r"\x41\x{1F600}", "A😀", true)]
    #[case::escaped_punctuation(r"\<\-\/", "<-/", true)]
    #[case::named_group("(?P<x>a)(?<y>b)", "ab", true)]
    #[case::whitespace_is_literal("a b # c", "a b # c", true)]
    #[case::empty("", "", true)]
    #[case::empty_alternative("(|a)", "", true)]
    fn matches_like_re2(#[case] pattern: &str, #[case] text: &str, #[case] expected: bool) {
        let regex = compile(pattern, true).unwrap();
        expect_that!(regex.is_match(text), eq(expected));
    }

    #[googletest::gtest]
    #[rstest]
    #[case::nothing_to_repeat("*.png")]
    #[case::double_repeat("a**")]
    #[case::repeat_too_large("a{1001}")]
    #[case::nested_repeat_too_large("((a{1000}){1000}){1000}")]
    #[case::open_group("(a")]
    #[case::extra_close("a)")]
    #[case::extra_close_then_open("a)|(b")]
    #[case::open_class("[a")]
    #[case::backreference(r"(a)\1")]
    #[case::look_ahead("(?=a)")]
    #[case::look_behind("(?<=a)b")]
    #[case::free_spacing_flag("(?x)a b")]
    #[case::any_byte(r"\C")]
    #[case::end_of_text_before_newline(r"a\Z")]
    #[case::script(r"\p{Greek}")]
    #[case::reversed_range("[z-a]")]
    #[case::class_as_range_end(r"[a-\d]")]
    #[case::trailing_backslash("a\\")]
    #[case::unknown_posix("[[:foo:]]")]
    #[case::short_hex(r"\x4")]
    fn refuses_what_re2_refuses_or_we_do_not_support(#[case] pattern: &str) {
        expect_that!(compile(pattern, true), err(anything()));
    }
}
