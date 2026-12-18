// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;
use std::collections::{BTreeMap, BTreeSet};

const MAX_DEPTH: usize = 64;
const MAX_PROOF_VALUE: usize = 16 * 1024;
const MAX_PROOF_POOL: usize = 1024 * 1024;
const PROOF_NODE_BYTES: usize = 64;

#[derive(Clone, Debug, PartialEq)]
enum TokenKind {
    Word(String),
    Value(Expr),
    Variable(Variable),
    Open,
    Close,
    Brace,
    EndBrace,
    Bracket,
    EndBracket,
    Array,
    Hash,
    Subexpression,
    Separator,
    Comma,
    Dot,
    Pipe,
    Ampersand,
    Assign(AssignOp),
    Operator(BinaryOp),
    Not,
    Minus,
    Plus,
    Colon,
    Redirect(u8, bool, bool),
    End,
}

fn api_shape(kind: crate::native_api::ResultType) -> Shape {
    use crate::native_api::ResultType;
    match kind {
        ResultType::Text => Shape::Text,
        ResultType::Integer => Shape::Integer,
        ResultType::Boolean => Shape::Boolean,
        ResultType::Object(kind) => Shape::Api(kind),
        ResultType::Void => Shape::Scalar,
    }
}
#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
    bare_dot: bool,
    semicolon: bool,
}

fn object_kind(shape: Shape) -> Option<ObjectKind> {
    match shape {
        Shape::FileRecord | Shape::ProfileRecord => Some(ObjectKind::FileSystem),
        Shape::EnvironmentRecord | Shape::EnvironmentProfileRecord => Some(ObjectKind::Environment),
        Shape::PathRecord => Some(ObjectKind::PathInfo),
        Shape::MeasureRecord => Some(ObjectKind::Measure),
        Shape::MatchRecord => Some(ObjectKind::Match),
        Shape::SelectedRecord | Shape::SelectedStrings(_) | Shape::ProjectedScalars(_) => {
            Some(ObjectKind::Selected)
        }
        Shape::Api(kind) => Some(ObjectKind::Api(kind)),
        _ => None,
    }
}

fn unsupported(reason: &str, offset: usize) -> Unsupported {
    Unsupported {
        reason: reason.into(),
        offset: Some(offset),
    }
}

struct Lexer<'a> {
    source: &'a str,
    offset: usize,
    depth: usize,
    interactive: bool,
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<char> {
        self.source[self.offset..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.offset += ch.len_utf8();
        Some(ch)
    }

    fn starts(&self, text: &str) -> bool {
        self.source[self.offset..].starts_with(text)
    }

    fn error(&self, reason: &str) -> Unsupported {
        unsupported(reason, self.offset)
    }

    fn variable(&mut self) -> Result<Expr, Unsupported> {
        let start = self.offset;
        self.bump();
        let name = if self.peek() == Some('{') {
            self.bump();
            let begin = self.offset;
            while self.peek().is_some_and(|c| c != '}') {
                self.bump();
            }
            let name = &self.source[begin..self.offset];
            if self.bump() != Some('}') {
                return Err(unsupported("unterminated variable", start));
            }
            name
        } else {
            let begin = self.offset;
            if self.peek() == Some('?') {
                self.bump();
            } else {
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':'))
                {
                    self.bump();
                }
            }
            &self.source[begin..self.offset]
        };
        let lower = name.to_ascii_lowercase();
        if let Some(name) = lower.strip_prefix("env:") {
            if !valid_identifier(name) {
                return Err(unsupported("unsupported environment variable", start));
            }
            // Environment names are case-sensitive on Unix.
            return Ok(Expr::Variable(Variable::Env(name_from_env(
                name,
                &self.source[start..self.offset],
            ))));
        }
        if !valid_identifier(&lower) && lower != "?" {
            return Err(unsupported("unsupported variable scope or name", start));
        }
        Ok(match lower.as_str() {
            "true" => Expr::Literal(Value::Bool(true)),
            "false" => Expr::Literal(Value::Bool(false)),
            "null" => Expr::Literal(Value::Null),
            _ => Expr::Variable(Variable::Local(lower)),
        })
    }

    fn escaped(&mut self) -> Result<Option<char>, Unsupported> {
        let Some(ch) = self.bump() else {
            return Err(self.error("incomplete backtick escape"));
        };
        let escaped = match ch {
            '\r' => {
                if self.peek() == Some('\n') {
                    self.bump();
                }
                None
            }
            '\n' => None,
            '0' => Some('\0'),
            'a' => Some('\u{7}'),
            'b' => Some('\u{8}'),
            'e' => Some('\u{1b}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\u{b}'),
            'u' => return Err(self.error("Unicode backtick escapes are not implemented")),
            ch => Some(ch),
        };
        if self.interactive && escaped.is_none() && self.peek().is_none() {
            return Err(self.error("incomplete backtick escape"));
        }
        Ok(escaped)
    }

    fn quoted(&mut self) -> Result<Expr, Unsupported> {
        let start = self.offset;
        let quote = self.bump().unwrap();
        let mut text = String::new();
        let mut parts = Vec::new();
        loop {
            let Some(ch) = self.peek() else {
                return Err(unsupported("unterminated string", start));
            };
            if ch == quote {
                self.bump();
                if self.peek() == Some(quote) {
                    self.bump();
                    text.push(quote);
                    continue;
                }
                break;
            }
            if quote == '"' && ch == '`' {
                self.bump();
                if let Some(ch) = self.escaped()? {
                    text.push(ch);
                }
            } else if quote == '"' && ch == '$' {
                if !text.is_empty() {
                    parts.push(StringPart::Text(std::mem::take(&mut text)));
                }
                let expression = if self.starts("$(") {
                    self.offset += 2;
                    let begin = self.offset;
                    let end = self.subexpression_end()?;
                    let script = parse_depth(&self.source[begin..end], self.depth + 1).map_err(
                        |mut error| {
                            error.offset = error.offset.map(|offset| offset + begin);
                            error
                        },
                    )?;
                    self.offset = end + 1;
                    Expr::Subexpression(script)
                } else if self.source[self.offset + 1..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '{' | '?'))
                {
                    self.variable()?
                } else {
                    self.bump();
                    text.push('$');
                    continue;
                };
                parts.push(StringPart::Expression(expression));
            } else {
                text.push(self.bump().unwrap());
            }
        }
        if parts.is_empty() {
            Ok(Expr::Literal(Value::String(text)))
        } else {
            if !text.is_empty() {
                parts.push(StringPart::Text(text));
            }
            Ok(Expr::Interpolated(parts))
        }
    }

    // Locate the interpolation boundary without treating parentheses in quotes or comments
    // as delimiters. Nested quoted interpolations use the same scanner.
    fn subexpression_end(&mut self) -> Result<usize, Unsupported> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("nesting limit exceeded"));
        }
        let mut nesting = 1usize;
        while let Some(ch) = self.peek() {
            match ch {
                '\'' | '"' => {
                    self.depth += 1;
                    self.quoted()?;
                    self.depth -= 1;
                }
                '`' => {
                    self.bump();
                    self.escaped()?;
                }
                '#' => {
                    while self.peek().is_some_and(|ch| ch != '\n') {
                        self.bump();
                    }
                }
                '<' if self.starts("<#") => self.block_comment()?,
                '(' => {
                    nesting += 1;
                    if nesting + self.depth > MAX_DEPTH {
                        return Err(self.error("nesting limit exceeded"));
                    }
                    self.bump();
                }
                ')' => {
                    nesting -= 1;
                    if nesting == 0 {
                        return Ok(self.offset);
                    }
                    self.bump();
                }
                _ => {
                    self.bump();
                }
            }
        }
        Err(self.error("unterminated subexpression"))
    }

    fn block_comment(&mut self) -> Result<(), Unsupported> {
        self.offset += 2;
        let mut nesting = 1;
        while self.peek().is_some() {
            if self.starts("<#") {
                nesting += 1;
                self.offset += 2;
            } else if self.starts("#>") {
                nesting -= 1;
                self.offset += 2;
                if nesting == 0 {
                    return Ok(());
                }
            } else {
                self.bump();
            }
        }
        Err(self.error("unterminated block comment"))
    }

    fn tokens(mut self) -> Result<Vec<Token>, Unsupported> {
        let mut tokens = Vec::new();
        while let Some(ch) = self.peek() {
            let start = self.offset;
            let kind = match ch {
                ' ' | '\t' | '\u{b}' | '\u{c}' => {
                    self.bump();
                    continue;
                }
                '\r' | '\n' | ';' => {
                    self.bump();
                    TokenKind::Separator
                }
                '#' => {
                    while self.peek().is_some_and(|ch| ch != '\r' && ch != '\n') {
                        self.bump();
                    }
                    continue;
                }
                '<' if self.starts("<#") => {
                    self.block_comment()?;
                    continue;
                }
                '\'' | '"' => TokenKind::Value(self.quoted()?),
                '$' if self.starts("$(") => {
                    self.offset += 2;
                    TokenKind::Subexpression
                }
                '$' => match self.variable()? {
                    Expr::Variable(var) => TokenKind::Variable(var),
                    expr => TokenKind::Value(expr),
                },
                '@' if self.starts("@(") => {
                    self.offset += 2;
                    TokenKind::Array
                }
                '@' if self.starts("@{") => {
                    self.offset += 2;
                    TokenKind::Hash
                }
                '2' if self.starts("2>") => self.redirect(2)?,
                '1' if self.starts("1>") => {
                    self.bump();
                    self.redirect(1)?
                }
                '0' | '3'..='9' if self.source[self.offset + 1..].starts_with('>') => {
                    return Err(self.error("unsupported redirection stream"));
                }
                '>' => self.redirect(1)?,
                '(' => {
                    self.bump();
                    TokenKind::Open
                }
                ')' => {
                    self.bump();
                    TokenKind::Close
                }
                '{' => {
                    self.bump();
                    TokenKind::Brace
                }
                '}' => {
                    self.bump();
                    TokenKind::EndBrace
                }
                '[' => {
                    self.bump();
                    TokenKind::Bracket
                }
                ']' => {
                    self.bump();
                    TokenKind::EndBracket
                }
                ',' => {
                    self.bump();
                    TokenKind::Comma
                }
                '|' => {
                    self.bump();
                    if self.peek() == Some('|') {
                        return Err(self.error("pipeline chains are not implemented"));
                    }
                    TokenKind::Pipe
                }
                '&' => {
                    self.bump();
                    if self.peek() == Some('&') {
                        return Err(self.error("pipeline chains are not implemented"));
                    }
                    TokenKind::Ampersand
                }
                '=' => {
                    self.bump();
                    TokenKind::Assign(AssignOp::Set)
                }
                '+' if self.starts("+=") => {
                    self.offset += 2;
                    TokenKind::Assign(AssignOp::Add)
                }
                '-' if self.starts("-=") => {
                    self.offset += 2;
                    TokenKind::Assign(AssignOp::Subtract)
                }
                '+' => {
                    self.bump();
                    TokenKind::Plus
                }
                '-' if !self.source[self.offset + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic()) =>
                {
                    self.bump();
                    TokenKind::Minus
                }
                '!' => {
                    self.bump();
                    TokenKind::Not
                }
                '.' if !self.starts(".\\")
                    && !self.starts("./")
                    && !self.source[self.offset + 1..]
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_digit()) =>
                {
                    self.bump();
                    TokenKind::Dot
                }
                ':' => {
                    self.bump();
                    TokenKind::Colon
                }
                '@' | '<' | '\0' | '\u{2018}' | '\u{2019}' | '\u{201c}' | '\u{201d}' => {
                    return Err(self.error("unsupported token"))
                }
                '`' if self.starts("`\r") || self.starts("`\n") => {
                    self.bump();
                    self.escaped()?;
                    continue;
                }
                _ => {
                    let mut word = String::new();
                    while let Some(ch) = self.peek() {
                        if ch.is_whitespace()
                            || "(){}[],;|&=+!\"'$<>@".contains(ch)
                                && !(ch == '+'
                                    && word.ends_with(['e', 'E'])
                                    && word.starts_with(|ch: char| ch.is_ascii_digit()))
                        {
                            break;
                        }
                        if ch == '`' {
                            self.bump();
                            if let Some(ch) = self.escaped()? {
                                word.push(ch);
                            }
                        } else {
                            word.push(self.bump().unwrap());
                        }
                    }
                    if word.is_empty() {
                        return Err(self.error("unsupported token"));
                    }
                    match word.to_ascii_lowercase().as_str() {
                        "-eq" | "-ieq" => TokenKind::Operator(BinaryOp::Eq),
                        "-match" | "-imatch" => TokenKind::Operator(BinaryOp::Match),
                        "-notmatch" | "-inotmatch" => TokenKind::Operator(BinaryOp::NotMatch),
                        "-cmatch" => TokenKind::Operator(BinaryOp::CMatch),
                        "-cnotmatch" => TokenKind::Operator(BinaryOp::CNotMatch),
                        "-is" => TokenKind::Operator(BinaryOp::Is),
                        "-isnot" => TokenKind::Operator(BinaryOp::IsNot),
                        "-ne" | "-ine" => TokenKind::Operator(BinaryOp::Ne),
                        "-gt" | "-igt" => TokenKind::Operator(BinaryOp::Gt),
                        "-ge" | "-ige" => TokenKind::Operator(BinaryOp::Ge),
                        "-lt" | "-ilt" => TokenKind::Operator(BinaryOp::Lt),
                        "-le" | "-ile" => TokenKind::Operator(BinaryOp::Le),
                        "-ceq" => TokenKind::Operator(BinaryOp::CEq),
                        "-cne" => TokenKind::Operator(BinaryOp::CNe),
                        "-cgt" => TokenKind::Operator(BinaryOp::CGt),
                        "-cge" => TokenKind::Operator(BinaryOp::CGe),
                        "-clt" => TokenKind::Operator(BinaryOp::CLt),
                        "-cle" => TokenKind::Operator(BinaryOp::CLe),
                        "-contains" | "-icontains" => TokenKind::Operator(BinaryOp::Contains),
                        "-notcontains" | "-inotcontains" => {
                            TokenKind::Operator(BinaryOp::NotContains)
                        }
                        "-in" | "-iin" => TokenKind::Operator(BinaryOp::In),
                        "-notin" | "-inotin" => TokenKind::Operator(BinaryOp::NotIn),
                        "-ccontains" => TokenKind::Operator(BinaryOp::CContains),
                        "-cnotcontains" => TokenKind::Operator(BinaryOp::CNotContains),
                        "-cin" => TokenKind::Operator(BinaryOp::CIn),
                        "-cnotin" => TokenKind::Operator(BinaryOp::CNotIn),
                        "-like" | "-ilike" => TokenKind::Operator(BinaryOp::Like),
                        "-notlike" | "-inotlike" => TokenKind::Operator(BinaryOp::NotLike),
                        "-clike" => TokenKind::Operator(BinaryOp::CLike),
                        "-cnotlike" => TokenKind::Operator(BinaryOp::CNotLike),
                        "-and" => TokenKind::Operator(BinaryOp::And),
                        "-or" => TokenKind::Operator(BinaryOp::Or),
                        "-not" => TokenKind::Not,
                        _ => TokenKind::Word(word),
                    }
                }
            };
            let bare_dot = kind == TokenKind::Dot
                && self
                    .peek()
                    .is_none_or(|ch| ch.is_whitespace() || ",;|>)}".contains(ch));
            tokens.push(Token {
                kind,
                start,
                end: self.offset,
                bare_dot,
                semicolon: ch == ';',
            });
        }
        tokens.push(Token {
            kind: TokenKind::End,
            start: self.offset,
            end: self.offset,
            bare_dot: false,
            semicolon: false,
        });
        Ok(tokens)
    }

    fn redirect(&mut self, stream: u8) -> Result<TokenKind, Unsupported> {
        if stream == 2 {
            self.bump();
        }
        self.bump();
        let append = self.peek() == Some('>');
        if append {
            self.bump();
        }
        let merge = self.peek() == Some('&');
        if merge {
            self.bump();
            if append || stream != 2 || self.bump() != Some('1') {
                return Err(self.error("only 2>&1 stream merging is implemented"));
            }
            if self
                .peek()
                .is_some_and(|ch| !ch.is_whitespace() && !";|)}".contains(ch))
            {
                return Err(self.error("invalid stream redirection"));
            }
        }
        Ok(TokenKind::Redirect(stream, append, merge))
    }
}

fn name_from_env(fallback: &str, token: &str) -> String {
    token
        .trim_start_matches("${")
        .trim_start_matches('$')
        .trim_end_matches('}')
        .split_once(':')
        .map_or_else(|| fallback.into(), |(_, name)| name.into())
}

fn valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn numeric_literal(text: &str) -> Option<Value> {
    if let Ok(value) = text.parse::<i64>() {
        return Some(
            i32::try_from(value)
                .map(Value::Int32)
                .unwrap_or(Value::Int(value)),
        );
    }
    if !text.contains(['.', 'e', 'E'])
        || !text.starts_with(|ch: char| ch.is_ascii_digit() || ch == '.')
    {
        return None;
    }
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(Value::Float)
}

fn predicate_parameter(operator: BinaryOp) -> Option<&'static str> {
    Some(match operator {
        BinaryOp::Eq => "eq",
        BinaryOp::Match => "match",
        BinaryOp::NotMatch => "notmatch",
        BinaryOp::CMatch => "cmatch",
        BinaryOp::CNotMatch => "cnotmatch",
        BinaryOp::Is => "is",
        BinaryOp::IsNot => "isnot",
        BinaryOp::Ne => "ne",
        BinaryOp::Gt => "gt",
        BinaryOp::Ge => "ge",
        BinaryOp::Lt => "lt",
        BinaryOp::Le => "le",
        BinaryOp::CEq => "ceq",
        BinaryOp::CNe => "cne",
        BinaryOp::CGt => "cgt",
        BinaryOp::CGe => "cge",
        BinaryOp::CLt => "clt",
        BinaryOp::CLe => "cle",
        BinaryOp::Contains => "contains",
        BinaryOp::NotContains => "notcontains",
        BinaryOp::In => "in",
        BinaryOp::NotIn => "notin",
        BinaryOp::CContains => "ccontains",
        BinaryOp::CNotContains => "cnotcontains",
        BinaryOp::CIn => "cin",
        BinaryOp::CNotIn => "cnotin",
        BinaryOp::Like => "like",
        BinaryOp::NotLike => "notlike",
        BinaryOp::CLike => "clike",
        BinaryOp::CNotLike => "cnotlike",
        _ => return None,
    })
}

fn is_comparison(operator: BinaryOp) -> bool {
    matches!(
        operator,
        BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::CEq
            | BinaryOp::CNe
            | BinaryOp::CGt
            | BinaryOp::CGe
            | BinaryOp::CLt
            | BinaryOp::CLe
    )
}

fn is_equality(operator: BinaryOp) -> bool {
    matches!(
        operator,
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::CEq | BinaryOp::CNe
    )
}

fn is_wildcard(operator: BinaryOp) -> bool {
    matches!(
        operator,
        BinaryOp::Like | BinaryOp::NotLike | BinaryOp::CLike | BinaryOp::CNotLike
    )
}

fn ungroup(mut expr: &Expr) -> &Expr {
    while let Expr::Index(array, index) = expr {
        let Expr::Array(values) = array.as_ref() else {
            break;
        };
        if values.len() != 1 || !matches!(index.as_ref(), Expr::Literal(Value::Int(0))) {
            break;
        }
        expr = &values[0];
    }
    expr
}

fn is_membership(operator: BinaryOp) -> bool {
    matches!(
        operator,
        BinaryOp::Contains
            | BinaryOp::NotContains
            | BinaryOp::In
            | BinaryOp::NotIn
            | BinaryOp::CContains
            | BinaryOp::CNotContains
            | BinaryOp::CIn
            | BinaryOp::CNotIn
    )
}

#[cfg(test)]
pub fn parse(source: &str) -> Result<Script, Unsupported> {
    crate::language::lower(parse_unbound(source)?)
}

pub(crate) fn parse_unbound(source: &str) -> Result<Script, Unsupported> {
    if source.len() > 1024 * 1024 {
        return Err(Unsupported::new("source limit exceeded"));
    }
    parse_depth(source, 0)
}

pub(crate) fn incomplete(source: &str) -> bool {
    if source.len() > 1024 * 1024 {
        return false;
    }
    if let Err(error) = (Lexer {
        source,
        offset: 0,
        depth: 0,
        interactive: true,
    })
    .tokens()
    {
        return error.reason.starts_with("unterminated ")
            || error.reason == "incomplete backtick escape";
    }
    parse_unbound(source).is_err_and(|error| {
        error.reason.starts_with("unterminated ")
            || error.reason == "incomplete backtick escape"
            || error
                .offset
                .is_some_and(|offset| offset >= source.trim_end().len())
    })
}

fn parse_depth(source: &str, depth: usize) -> Result<Script, Unsupported> {
    if depth >= MAX_DEPTH {
        return Err(Unsupported::new("nesting limit exceeded"));
    }
    let tokens = Lexer {
        source,
        offset: 0,
        depth,
        interactive: false,
    }
    .tokens()?;
    let mut parser = Parser {
        tokens,
        cursor: 0,
        depth,
        parameter_default: false,
    };
    let result = parser.script(TokenKind::End)?;
    if parser.kind() != &TokenKind::End {
        return Err(parser.error("unexpected trailing token"));
    }
    Ok(result)
}

struct Parser {
    tokens: Vec<Token>,
    cursor: usize,
    depth: usize,
    parameter_default: bool,
}

impl Parser {
    fn kind(&self) -> &TokenKind {
        &self.tokens[self.cursor].kind
    }
    fn error(&self, reason: &str) -> Unsupported {
        unsupported(reason, self.tokens[self.cursor].start)
    }
    fn next(&mut self) -> TokenKind {
        let token = self.kind().clone();
        if token != TokenKind::End {
            self.cursor += 1;
        }
        token
    }
    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.kind() == kind {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, kind: &TokenKind) -> Result<(), Unsupported> {
        if self.eat(kind) {
            Ok(())
        } else {
            Err(self.error("missing delimiter"))
        }
    }
    fn separators(&mut self) {
        while self.eat(&TokenKind::Separator) {}
    }
    fn newlines(&mut self) {
        while self.kind() == &TokenKind::Separator && !self.tokens[self.cursor].semicolon {
            self.next();
        }
    }
    fn semicolon(&mut self) -> Result<(), Unsupported> {
        self.newlines();
        if !self.tokens[self.cursor].semicolon {
            return Err(self.error("for clauses require semicolons"));
        }
        self.expect(&TokenKind::Separator)?;
        self.newlines();
        Ok(())
    }
    fn keyword(&self, name: &str) -> bool {
        matches!(self.kind(), TokenKind::Word(word) if word.eq_ignore_ascii_case(name))
    }
    fn end_statement(&self) -> bool {
        matches!(
            self.kind(),
            TokenKind::End | TokenKind::Separator | TokenKind::EndBrace | TokenKind::Close
        )
    }
    fn nested<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, Unsupported>,
    ) -> Result<T, Unsupported> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("nesting limit exceeded"));
        }
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }
    fn script(&mut self, end: TokenKind) -> Result<Script, Unsupported> {
        let mut statements = Vec::new();
        self.separators();
        while self.kind() != &end {
            if self.kind() == &TokenKind::End {
                return Err(self.error("unterminated block"));
            }
            statements.push(self.statement()?);
            if self.kind() != &end && !self.eat(&TokenKind::Separator) {
                return Err(self.error("expected a statement separator"));
            }
            self.separators();
        }
        Ok(Script { statements })
    }
    fn block(&mut self) -> Result<Script, Unsupported> {
        self.expect(&TokenKind::Brace)?;
        let result = self.nested(|parser| parser.script(TokenKind::EndBrace))?;
        self.expect(&TokenKind::EndBrace)?;
        Ok(result)
    }
    fn statement(&mut self) -> Result<Statement, Unsupported> {
        if matches!(self.kind(), TokenKind::Variable(_))
            && self
                .tokens
                .get(self.cursor + 1)
                .is_some_and(|token| token.kind == TokenKind::Dot)
        {
            let start = self.cursor;
            let target = self.expression(0)?;
            if self.eat(&TokenKind::Assign(AssignOp::Set)) {
                self.newlines();
                return Ok(Statement::SetMember {
                    target,
                    value: self.expression(0)?,
                });
            }
            self.cursor = start;
        }
        if self.keyword("function") {
            self.next();
            let TokenKind::Word(name) = self.next() else {
                return Err(self.error("function requires a static name"));
            };
            if !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            {
                return Err(self.error("scoped function names are unsupported"));
            }
            self.expect(&TokenKind::Brace)?;
            self.newlines();
            let mut parameters = Vec::new();
            if self.keyword("param") {
                self.next();
                self.expect(&TokenKind::Open)?;
                self.newlines();
                while self.kind() != &TokenKind::Close {
                    let TokenKind::Variable(Variable::Local(name)) = self.next() else {
                        return Err(self.error("only simple untyped parameters are supported"));
                    };
                    if parameters.iter().any(|(old, _)| old == &name) {
                        return Err(self.error("duplicate function parameter"));
                    }
                    let default = if self.eat(&TokenKind::Assign(AssignOp::Set)) {
                        self.parameter_default = true;
                        let value = self.expression(0)?;
                        self.parameter_default = false;
                        Some(value)
                    } else {
                        None
                    };
                    parameters.push((name, default));
                    self.newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.newlines();
                }
                self.expect(&TokenKind::Close)?;
                self.separators();
            }
            let body = self.nested(|parser| parser.script(TokenKind::EndBrace))?;
            self.expect(&TokenKind::EndBrace)?;
            return Ok(Statement::Function {
                name: name.to_ascii_lowercase(),
                parameters,
                body,
            });
        }
        if self.keyword("break") || self.keyword("continue") {
            let is_break = self.keyword("break");
            self.next();
            if !self.end_statement() {
                return Err(self.error("labeled loop control is unsupported"));
            }
            return Ok(if is_break {
                Statement::Break
            } else {
                Statement::Continue
            });
        }
        if self.keyword("while") || self.keyword("for") || self.keyword("do") {
            return self.loop_statement();
        }
        if self.keyword("if") {
            return self.if_statement();
        }
        if self.keyword("foreach")
            && self
                .tokens
                .get(self.cursor + 1)
                .is_some_and(|t| t.kind == TokenKind::Open)
        {
            return self.foreach_statement();
        }
        if self.keyword("return") {
            self.next();
            return Ok(Statement::Return(if self.end_statement() {
                None
            } else {
                Some(Box::new(self.pipeline()?))
            }));
        }
        if self.keyword("exit") {
            self.next();
            return Ok(Statement::Exit(if self.end_statement() {
                None
            } else {
                Some(self.expression(0)?)
            }));
        }
        if let TokenKind::Variable(target) = self.kind().clone() {
            if matches!(
                self.tokens.get(self.cursor + 1).map(|t| &t.kind),
                Some(TokenKind::Plus | TokenKind::Minus)
            ) && self.tokens.get(self.cursor + 1).map(|t| &t.kind)
                == self.tokens.get(self.cursor + 2).map(|t| &t.kind)
                && self.tokens[self.cursor + 1].end == self.tokens[self.cursor + 2].start
            {
                self.next();
                let op = if self.next() == TokenKind::Plus {
                    AssignOp::Add
                } else {
                    AssignOp::Subtract
                };
                self.next();
                return Ok(Statement::Assignment {
                    target,
                    op,
                    value: Script {
                        statements: vec![Statement::Pipeline(Pipeline {
                            stages: vec![Stage::Expression(Expr::Literal(Value::Int32(1)))],
                            redirections: Vec::new(),
                        })],
                    },
                });
            }
            if let Some(Token {
                kind: TokenKind::Assign(op),
                ..
            }) = self.tokens.get(self.cursor + 1)
            {
                let op = *op;
                self.next();
                self.next();
                self.newlines();
                let value = self.pipeline()?;
                return Ok(Statement::Assignment {
                    target,
                    op,
                    value: Script {
                        statements: vec![Statement::Pipeline(value)],
                    },
                });
            }
        }
        Ok(Statement::Pipeline(self.pipeline()?))
    }
    fn loop_condition(&mut self) -> Result<Expr, Unsupported> {
        self.expect(&TokenKind::Open)?;
        let value = self.pipeline()?;
        self.expect(&TokenKind::Close)?;
        Ok(match value.stages.as_slice() {
            [Stage::Expression(expr)] if value.redirections.is_empty() => expr.clone(),
            _ => Expr::Subexpression(Script {
                statements: vec![Statement::Pipeline(value)],
            }),
        })
    }
    fn loop_statement(&mut self) -> Result<Statement, Unsupported> {
        let is_for = self.keyword("for");
        let is_do = self.keyword("do");
        self.next();
        let mut initial = Script::default();
        let mut repeat = Script::default();
        let (condition, body, until) = if is_do {
            self.newlines();
            let body = self.block()?;
            self.newlines();
            let until = self.keyword("until");
            if !until && !self.keyword("while") {
                return Err(self.error("do requires while or until"));
            }
            self.next();
            (self.loop_condition()?, body, until)
        } else if is_for {
            self.expect(&TokenKind::Open)?;
            self.newlines();
            if self.kind() != &TokenKind::Separator {
                initial.statements.push(self.statement()?);
            }
            if initial.statements.iter().any(|statement| {
                !matches!(
                    statement,
                    Statement::Assignment { .. } | Statement::Pipeline(_)
                )
            }) {
                return Err(self.error("for initialization requires an assignment or pipeline"));
            }
            self.semicolon()?;
            let condition = if self.kind() == &TokenKind::Separator {
                Expr::Literal(Value::Bool(true))
            } else {
                self.expression(0)?
            };
            self.semicolon()?;
            if self.kind() != &TokenKind::Close {
                repeat.statements.push(self.statement()?);
            }
            if repeat.statements.iter().any(|statement| {
                !matches!(
                    statement,
                    Statement::Assignment { .. } | Statement::Pipeline(_)
                )
            }) {
                return Err(self.error("for repetition requires an assignment or pipeline"));
            }
            self.expect(&TokenKind::Close)?;
            self.newlines();
            (condition, self.block()?, false)
        } else {
            let condition = self.loop_condition()?;
            self.newlines();
            (condition, self.block()?, false)
        };
        Ok(Statement::Loop {
            initial,
            condition,
            body,
            repeat,
            at_least_once: is_do,
            until,
        })
    }
    fn if_statement(&mut self) -> Result<Statement, Unsupported> {
        self.next();
        let mut branches = Vec::new();
        loop {
            self.expect(&TokenKind::Open)?;
            let condition_pipeline = self.pipeline()?;
            let condition = match condition_pipeline.stages.as_slice() {
                [Stage::Expression(expr)] if condition_pipeline.redirections.is_empty() => {
                    expr.clone()
                }
                _ => Expr::Subexpression(Script {
                    statements: vec![Statement::Pipeline(condition_pipeline)],
                }),
            };
            self.expect(&TokenKind::Close)?;
            self.newlines();
            let body = self.block()?;
            branches.push((condition, body));
            let saved = self.cursor;
            self.newlines();
            if self.keyword("elseif") {
                self.next();
                continue;
            }
            if self.keyword("else") {
                self.next();
                self.newlines();
                return Ok(Statement::If {
                    branches,
                    otherwise: self.block()?,
                });
            }
            self.cursor = saved;
            return Ok(Statement::If {
                branches,
                otherwise: Script::default(),
            });
        }
    }
    fn foreach_statement(&mut self) -> Result<Statement, Unsupported> {
        self.next();
        self.expect(&TokenKind::Open)?;
        let TokenKind::Variable(Variable::Local(variable)) = self.next() else {
            return Err(self.error("foreach requires a local variable"));
        };
        if !self.keyword("in") {
            return Err(self.error("foreach requires in"));
        }
        self.next();
        let iterable = self.expression(0)?;
        self.expect(&TokenKind::Close)?;
        self.newlines();
        Ok(Statement::Foreach {
            variable,
            iterable,
            body: self.block()?,
        })
    }
    fn pipeline(&mut self) -> Result<Pipeline, Unsupported> {
        let mut stages = vec![self.stage(true)?];
        let mut redirections = Vec::new();
        loop {
            if self.eat(&TokenKind::Pipe) {
                if !redirections.is_empty() {
                    return Err(self.error("per-stage redirection is not implemented"));
                }
                self.newlines();
                stages.push(self.stage(false)?);
            } else if let TokenKind::Redirect(stream, append, merge) = self.kind().clone() {
                self.next();
                if redirections
                    .iter()
                    .any(|r: &Redirection| r.stream == stream)
                {
                    return Err(self.error("duplicate stream redirection"));
                }
                let target = if merge {
                    RedirectTarget::Stream(1)
                } else {
                    let expr = self.argument_expression()?;
                    if expr == Expr::Literal(Value::Null) {
                        RedirectTarget::Null
                    } else {
                        RedirectTarget::File(expr)
                    }
                };
                redirections.push(Redirection {
                    stream,
                    append,
                    target,
                });
            } else {
                break;
            }
        }
        Ok(Pipeline {
            stages,
            redirections,
        })
    }
    fn stage(&mut self, first: bool) -> Result<Stage, Unsupported> {
        if self.eat(&TokenKind::Ampersand) {
            if self.kind() == &TokenKind::Brace {
                return Ok(Stage::Block(self.block()?));
            }
            let token = self.next();
            let name = match token {
                TokenKind::Word(name) | TokenKind::Value(Expr::Literal(Value::String(name))) => {
                    name
                }
                TokenKind::Value(target) => {
                    let Stage::Command(command) = self.command(":invoke".into())? else {
                        unreachable!()
                    };
                    return Ok(Stage::Invoke {
                        target,
                        arguments: command.arguments,
                    });
                }
                TokenKind::Variable(variable) => {
                    let Stage::Command(command) = self.command(":invoke".into())? else {
                        unreachable!()
                    };
                    return Ok(Stage::Invoke {
                        target: Expr::Variable(variable),
                        arguments: command.arguments,
                    });
                }
                _ => {
                    return Err(self.error(
                        "call target must be a proven script path, literal executable or block",
                    ))
                }
            };
            return self.command(name);
        }
        if let TokenKind::Word(name) = self.kind().clone() {
            if !name.bytes().next().is_some_and(|c| c.is_ascii_digit())
                && numeric_literal(&name).is_none()
            {
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "function"
                        | "filter"
                        | "class"
                        | "enum"
                        | "using"
                        | "param"
                        | "begin"
                        | "process"
                        | "end"
                        | "clean"
                        | "while"
                        | "for"
                        | "do"
                        | "switch"
                        | "try"
                        | "catch"
                        | "finally"
                        | "trap"
                        | "throw"
                        | "break"
                        | "continue"
                        | "data"
                        | "dynamicparam"
                        | "else"
                        | "elseif"
                        | "in"
                ) {
                    return Err(self.error("unsupported language construct"));
                }
                self.next();
                return self.command(name);
            }
        }
        if !first {
            return Err(self.error("only commands may follow a pipeline operator"));
        }
        Ok(Stage::Expression(self.expression(0)?))
    }
    fn command(&mut self, name: String) -> Result<Stage, Unsupported> {
        if name.is_empty() {
            return Err(self.error("empty command name"));
        }
        if self.cursor > 0
            && self.tokens[self.cursor - 1].end == self.tokens[self.cursor].start
            && !self.end_statement()
            && !matches!(self.kind(), TokenKind::Pipe | TokenKind::Redirect(..))
        {
            return Err(self.error("command arguments require whitespace"));
        }
        let mut arguments = Vec::new();
        while !self.end_statement()
            && !matches!(self.kind(), TokenKind::Pipe | TokenKind::Redirect(..))
        {
            if crate::intrinsics::canonical(&name) == "select-string"
                && matches!(self.kind(), TokenKind::Operator(BinaryOp::NotMatch))
            {
                self.next();
                arguments.push(Argument::Named("notmatch".into(), None));
                continue;
            }
            if crate::intrinsics::canonical(&name) == "where-object" {
                if self.eat(&TokenKind::Not) {
                    arguments.push(Argument::Named("not".into(), None));
                    continue;
                }
                if let TokenKind::Operator(operator) = self.kind() {
                    if let Some(parameter) = predicate_parameter(*operator) {
                        self.next();
                        arguments.push(Argument::Named(parameter.into(), None));
                        continue;
                    }
                }
            }
            if let TokenKind::Word(word) = self.kind().clone() {
                if let Some(parameter) = word.strip_prefix('-') {
                    self.next();
                    let (parameter, inline) = if let Some((name, value)) = parameter.split_once(':')
                    {
                        if !value.is_empty() {
                            return Err(self.error("parameter colon values must be expressions"));
                        }
                        (name.to_owned(), true)
                    } else {
                        (parameter.to_owned(), self.eat(&TokenKind::Colon))
                    };
                    if !valid_identifier(&parameter) {
                        return Err(self.error("invalid parameter name"));
                    }
                    if !inline
                        && self.tokens[self.cursor - 1].end == self.tokens[self.cursor].start
                        && !self.end_statement()
                        && !matches!(self.kind(), TokenKind::Pipe | TokenKind::Redirect(..))
                    {
                        return Err(self.error("parameter arguments require whitespace or a colon"));
                    }
                    let value = if inline {
                        Some(self.argument_expression()?)
                    } else {
                        None
                    };
                    let parameter = if crate::intrinsics::canonical(&name) == "where-object"
                        && parameter
                            .to_ascii_lowercase()
                            .strip_prefix('i')
                            .is_some_and(|name| {
                                matches!(
                                    name,
                                    "contains"
                                        | "match"
                                        | "notmatch"
                                        | "notcontains"
                                        | "in"
                                        | "notin"
                                        | "like"
                                        | "notlike"
                                        | "eq"
                                        | "ne"
                                        | "gt"
                                        | "ge"
                                        | "lt"
                                        | "le"
                                )
                            }) {
                        parameter[1..].to_ascii_lowercase()
                    } else if crate::intrinsics::canonical(&name) == "write-error"
                        && parameter.eq_ignore_ascii_case("ea")
                    {
                        "erroraction".into()
                    } else {
                        parameter
                    };
                    arguments.push(Argument::Named(parameter, value));
                    continue;
                }
            }
            let begin = self.cursor;
            let argument = if crate::intrinsics::canonical(&name) == "where-object"
                && self.kind() == &TokenKind::Bracket
                && arguments.iter().any(|arg| {
                    matches!(arg,
                    Argument::Named(name, _) if matches!(name.as_str(), "is" | "isnot"))
                }) {
                self.type_literal()?
            } else {
                self.argument_expression()?
            };
            arguments.push(Argument::Positional(argument));
            if self.tokens[self.cursor - 1].end == self.tokens[self.cursor].start
                && !self.end_statement()
                && !matches!(self.kind(), TokenKind::Pipe | TokenKind::Redirect(..))
            {
                return Err(self.error("compound command arguments are not implemented"));
            }
            if self.cursor == begin {
                return Err(self.error("invalid command argument"));
            }
        }
        Ok(Stage::Command(Command { name, arguments }))
    }
    fn argument_expression(&mut self) -> Result<Expr, Unsupported> {
        let mut values = vec![self.argument_atom()?];
        while self.eat(&TokenKind::Comma) {
            self.newlines();
            values.push(self.argument_atom()?);
        }
        Ok(if values.len() == 1 {
            values.remove(0)
        } else {
            Expr::Array(values)
        })
    }
    fn argument_atom(&mut self) -> Result<Expr, Unsupported> {
        if self.tokens[self.cursor].bare_dot {
            self.next();
            return Ok(Expr::Literal(Value::String(".".into())));
        }
        if self.kind() == &TokenKind::Dot {
            let parent_path = self.tokens.get(self.cursor + 1).and_then(|next| {
                if self.tokens[self.cursor].end != next.start {
                    return None;
                }
                match &next.kind {
                    TokenKind::Dot if next.bare_dot => Some("..".to_owned()),
                    TokenKind::Word(path)
                        if !path.starts_with('.')
                            || path.starts_with(".\\")
                            || path.starts_with("./") =>
                    {
                        Some(format!(".{path}"))
                    }
                    _ => None,
                }
            });
            if let Some(path) = parent_path {
                self.next();
                self.next();
                return Ok(Expr::Literal(Value::String(path)));
            }
        }
        if let TokenKind::Word(word) = self.kind().clone() {
            self.next();
            if let Some(number) = numeric_literal(&word) {
                return Ok(Expr::Literal(number));
            }
            if word.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                return Err(self.error("unsupported numeric argument"));
            }
            return Ok(Expr::Literal(Value::String(word)));
        }
        self.expression(7)
    }
    fn expression(&mut self, minimum: u8) -> Result<Expr, Unsupported> {
        self.nested(|parser| parser.expression_inner(minimum))
    }
    fn type_literal(&mut self) -> Result<Expr, Unsupported> {
        self.expect(&TokenKind::Bracket)?;
        let TokenKind::Word(mut name) = self.next() else {
            return Err(self.error("expected a static type name"));
        };
        if self.eat(&TokenKind::Bracket) {
            self.expect(&TokenKind::EndBracket)?;
            name.push_str("[]");
        }
        self.expect(&TokenKind::EndBracket)?;
        Ok(Expr::Literal(Value::String(name)))
    }
    fn expression_inner(&mut self, minimum: u8) -> Result<Expr, Unsupported> {
        let mut left = if self.eat(&TokenKind::Not) {
            Expr::Unary(UnaryOp::Not, Box::new(self.expression(7)?))
        } else if self.eat(&TokenKind::Minus) {
            let value = self.expression(7)?;
            if matches!(value, Expr::Literal(Value::Int(2_147_483_648))) {
                Expr::Literal(Value::Int32(i32::MIN))
            } else {
                Expr::Unary(UnaryOp::Negate, Box::new(value))
            }
        } else if self.eat(&TokenKind::Plus) {
            return Err(self.error("unary plus is not implemented"));
        } else if self.eat(&TokenKind::Comma) {
            Expr::Array(vec![self.expression(7)?])
        } else {
            self.primary()?
        };
        loop {
            if self.eat(&TokenKind::Open) {
                let mut arguments = Vec::new();
                self.newlines();
                while self.kind() != &TokenKind::Close {
                    arguments.push(self.expression(7)?);
                    self.newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.newlines();
                }
                self.expect(&TokenKind::Close)?;
                left = Expr::Call(Box::new(left), arguments);
                continue;
            }
            if self.eat(&TokenKind::Dot) {
                let member = match self.next() {
                    TokenKind::Value(Expr::Literal(Value::String(member))) => {
                        left = Expr::Member(Box::new(left), member);
                        continue;
                    }
                    TokenKind::Word(member) => member,
                    _ => return Err(self.error("expected property name")),
                };
                for member in member.split('.') {
                    if !valid_identifier(member) {
                        return Err(self.error("unsupported property access"));
                    }
                    left = Expr::Member(Box::new(left), member.into());
                }
                continue;
            }
            if self.eat(&TokenKind::Bracket) {
                let index = self.expression(0)?;
                self.expect(&TokenKind::EndBracket)?;
                left = Expr::Index(Box::new(left), Box::new(index));
                continue;
            }
            let (precedence, op) = match self.kind() {
                TokenKind::Operator(BinaryOp::Or) => (1, Some(BinaryOp::Or)),
                TokenKind::Operator(BinaryOp::And) => (2, Some(BinaryOp::And)),
                TokenKind::Word(word) if word.eq_ignore_ascii_case("-f") => {
                    (5, Some(BinaryOp::Format))
                }
                TokenKind::Operator(op) => (3, Some(*op)),
                TokenKind::Plus => (4, Some(BinaryOp::Add)),
                TokenKind::Minus => (4, Some(BinaryOp::Subtract)),
                TokenKind::Comma if !self.parameter_default => (6, None),
                _ => break,
            };
            if precedence < minimum {
                break;
            }
            self.next();
            self.newlines();
            let right = if matches!(op, Some(BinaryOp::Is | BinaryOp::IsNot))
                && self.kind() == &TokenKind::Bracket
            {
                self.type_literal()?
            } else {
                self.expression(precedence + 1)?
            };
            left = if let Some(op) = op {
                Expr::Binary(Box::new(left), op, Box::new(right))
            } else {
                match left {
                    Expr::Array(mut values) => {
                        values.push(right);
                        Expr::Array(values)
                    }
                    left => Expr::Array(vec![left, right]),
                }
            };
        }
        Ok(left)
    }
    fn primary(&mut self) -> Result<Expr, Unsupported> {
        if self.kind() == &TokenKind::Bracket {
            let Expr::Literal(Value::String(name)) = self.type_literal()? else {
                unreachable!()
            };
            self.expect(&TokenKind::Colon)?;
            self.expect(&TokenKind::Colon)?;
            let TokenKind::Word(member) = self.next() else {
                return Err(self.error("native static member requires a literal name"));
            };
            let mut members = member.split('.');
            let first = members.next().unwrap();
            if !valid_identifier(first) {
                return Err(self.error("unsupported static member name"));
            }
            let mut value = Expr::StaticMember(name, first.into());
            for member in members {
                if !valid_identifier(member) {
                    return Err(self.error("unsupported member name"));
                }
                value = Expr::Member(Box::new(value), member.into());
            }
            return Ok(value);
        }
        match self.next() {
            TokenKind::Value(expr) => Ok(expr),
            TokenKind::Variable(variable) => Ok(Expr::Variable(variable)),
            TokenKind::Word(word) => numeric_literal(&word)
                .map(Expr::Literal)
                .ok_or_else(|| self.error("expected an expression")),
            TokenKind::Open => {
                self.newlines();
                let mut pipeline = self.pipeline()?;
                self.expect(&TokenKind::Close)?;
                if pipeline.redirections.is_empty()
                    && matches!(pipeline.stages.as_slice(), [Stage::Expression(_)])
                {
                    let Stage::Expression(expr) = pipeline.stages.remove(0) else {
                        unreachable!()
                    };
                    return Ok(Expr::Index(
                        Box::new(Expr::Array(vec![expr])),
                        Box::new(Expr::Literal(Value::Int(0))),
                    ));
                }
                Ok(Expr::Subexpression(Script {
                    statements: vec![Statement::Pipeline(pipeline)],
                }))
            }
            TokenKind::Array | TokenKind::Subexpression => {
                let collect = self.tokens[self.cursor - 1].kind == TokenKind::Array;
                let script = self.nested(|parser| parser.script(TokenKind::Close))?;
                self.expect(&TokenKind::Close)?;
                Ok(if collect {
                    Expr::Collect(script)
                } else {
                    Expr::Subexpression(script)
                })
            }
            TokenKind::Brace => {
                self.cursor -= 1;
                Ok(Expr::Block(self.block()?))
            }
            TokenKind::Hash => self.hashtable(),
            _ => Err(self.error("expected an expression")),
        }
    }
    fn hashtable(&mut self) -> Result<Expr, Unsupported> {
        let mut entries = Vec::new();
        let mut names = BTreeSet::new();
        self.newlines();
        while self.kind() != &TokenKind::EndBrace {
            let key = match self.next() {
                TokenKind::Word(key) if valid_identifier(&key) => key,
                TokenKind::Value(Expr::Literal(Value::String(key))) => key,
                _ => return Err(self.error("hashtable keys must be literal names")),
            };
            if !names.insert(key.to_ascii_lowercase()) {
                return Err(self.error("duplicate hashtable key"));
            }
            self.expect(&TokenKind::Assign(AssignOp::Set))?;
            self.newlines();
            let pipeline = self.pipeline()?;
            let value = match pipeline.stages.as_slice() {
                [Stage::Expression(expr)] if pipeline.redirections.is_empty() => expr.clone(),
                _ => Expr::Subexpression(Script {
                    statements: vec![Statement::Pipeline(pipeline)],
                }),
            };
            entries.push((key, value));
            if self.kind() != &TokenKind::EndBrace && !self.eat(&TokenKind::Separator) {
                return Err(self.error("expected hashtable entry separator"));
            }
            self.separators();
        }
        self.next();
        Ok(Expr::Hashtable(entries))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    NativeBytes,
    Api(ApiType),
    Scalar,
    Text,
    Integer,
    Float,
    Boolean,
    FlatRecord,
    ProfileRecord,
    FileRecord,
    EnvironmentRecord,
    EnvironmentProfileRecord,
    PathRecord,
    MeasureRecord,
    MatchRecord,
    SelectedRecord,
    ProjectedScalars(usize),
    SelectedStrings(u8),
    Record,
    ErrorRecord,
    Mixed(u8),
    Block,
    JsonData,
    Unknown,
}

fn combine(left: Shape, right: Shape) -> Shape {
    if let (Shape::SelectedStrings(left), Shape::SelectedStrings(right)) = (left, right) {
        Shape::SelectedStrings(left & right)
    } else if left == right {
        left
    } else if scalar_shape(left) && scalar_shape(right) {
        Shape::Scalar
    } else if matches!(left, Shape::Block | Shape::Unknown | Shape::JsonData)
        || matches!(right, Shape::Block | Shape::Unknown | Shape::JsonData)
    {
        Shape::Unknown
    } else {
        Shape::Mixed(display_mask(left) | display_mask(right))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum DisplayClass {
    Hashtable,
    Object(ObjectKind),
    ErrorRecord,
    Json,
}

fn display_mask(shape: Shape) -> u8 {
    match shape {
        Shape::FlatRecord | Shape::Record => 1,
        Shape::FileRecord | Shape::ProfileRecord => 2,
        Shape::PathRecord => 4,
        Shape::SelectedRecord | Shape::SelectedStrings(_) | Shape::ProjectedScalars(_) => 8,
        Shape::MeasureRecord => 16,
        Shape::MatchRecord => 32,
        Shape::ErrorRecord => 64,
        Shape::EnvironmentRecord | Shape::EnvironmentProfileRecord => 128,
        Shape::Mixed(mask) => mask,
        _ => 0,
    }
}

fn text_shape(shape: Shape) -> bool {
    scalar_shape(shape)
        || matches!(shape, Shape::ErrorRecord)
        || matches!(shape, Shape::Mixed(mask) if mask & !64 == 0)
}

fn scalar_shape(shape: Shape) -> bool {
    matches!(
        shape,
        Shape::Scalar | Shape::Text | Shape::Integer | Shape::Float | Shape::Boolean
    )
}

struct Validator<'a> {
    api_region: bool,
    persistent: bool,
    launches: usize,
    registered_launches: usize,
    pending_processes: BTreeSet<String>,
    context: &'a Context,
    locals: BTreeMap<String, Shape>,
    integer_locals: BTreeSet<String>,
    array_locals: BTreeSet<String>,
    constants: BTreeMap<String, Value>,
    current: Option<Shape>,
    lookup_changed: bool,
    filesystem_changed: bool,
    environment_changed: bool,
    externals: usize,
    depth: usize,
    steps: usize,
    proof_copy_bytes: usize,
    expression_depth: usize,
    loop_boundary: Option<usize>,
    filesystem_sources: Vec<(Command, bool)>,
    displays_filesystem: bool,
    display_classes: Vec<DisplayClass>,
    filesystem_display_uncertain: bool,
    incoming_object_rows: bool,
    current_object_row: bool,
    projected_fields: Vec<BTreeMap<String, Shape>>,
}

pub fn validate(script: &Script, context: &Context) -> Result<(), Unsupported> {
    validate_with_state(script, context, &BTreeMap::new(), false)
}

pub(crate) fn validate_stateful(
    script: &Script,
    context: &Context,
    locals: &BTreeMap<String, Value>,
) -> Result<(), Unsupported> {
    validate_with_state(script, context, locals, true)
}

fn validate_with_state(
    script: &Script,
    context: &Context,
    locals: &BTreeMap<String, Value>,
    persistent: bool,
) -> Result<(), Unsupported> {
    let mut environment_bytes = 0usize;
    for (name, value) in &context.environment {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
            return Err(Unsupported::new(
                "non-Unicode environment is outside the proof profile",
            ));
        };
        environment_bytes = environment_bytes
            .checked_add(name.len())
            .and_then(|bytes| bytes.checked_add(value.len()))
            .and_then(|bytes| bytes.checked_add(PROOF_NODE_BYTES * 2))
            .filter(|bytes| *bytes <= MAX_PROOF_POOL)
            .ok_or_else(|| Unsupported::new("constant environment proof budget exceeded"))?;
    }
    let mut validator = Validator {
        api_region: true,
        persistent,
        launches: 0,
        registered_launches: 0,
        pending_processes: BTreeSet::new(),
        context,
        projected_fields: Vec::new(),
        locals: BTreeMap::new(),
        integer_locals: BTreeSet::new(),
        array_locals: BTreeSet::new(),
        constants: context
            .environment
            .iter()
            .filter_map(|(name, value)| {
                Some((
                    env_key(name.to_str()?),
                    Value::String(value.to_str()?.into()),
                ))
            })
            .collect(),
        current: None,
        lookup_changed: false,
        filesystem_changed: false,
        environment_changed: false,
        externals: 0,
        depth: 0,
        steps: 0,
        proof_copy_bytes: 0,
        expression_depth: 0,
        loop_boundary: None,
        filesystem_sources: Vec::new(),
        displays_filesystem: false,
        display_classes: Vec::new(),
        filesystem_display_uncertain: false,
        incoming_object_rows: false,
        current_object_row: false,
    };
    for (name, value) in locals {
        let snapshot;
        let value = if crate::native_api::kind(value) == Some(ApiType::ProcessStartInfo) {
            snapshot = crate::native_api::snapshot(value, context)
                .map_err(|error| Unsupported::new(error.message))?;
            &snapshot
        } else {
            value
        };
        validator.locals.insert(name.clone(), value_shape(value));
        if value.as_integer().is_some() {
            validator.integer_locals.insert(name.clone());
        }
        if matches!(value, Value::Array(_)) {
            validator.array_locals.insert(name.clone());
        }
        if let Some(cost) = proof_value_cost(value, MAX_PROOF_VALUE, 0)
            .and_then(|bytes| bytes.checked_mul(2))
            .and_then(|bytes| bytes.checked_add(name.len() + PROOF_NODE_BYTES))
            .and_then(|bytes| validator.proof_copy_bytes.checked_add(bytes))
            .filter(|bytes| *bytes <= MAX_PROOF_POOL)
        {
            validator.proof_copy_bytes = cost;
            validator.constants.insert(name.clone(), value.clone());
            if name == "matches" {
                validator
                    .constants
                    .insert("proof:matches".into(), value.clone());
            }
        }
    }
    validator.script(script, true, true)?;
    if validator.launches != validator.registered_launches
        || (!persistent && !validator.pending_processes.is_empty())
    {
        return Err(Unsupported::new("launched processes require direct local ownership and WaitForExit before a one-shot invocation ends"));
    }
    if validator.displays_filesystem {
        if validator.filesystem_display_uncertain {
            return Err(Unsupported::new(
                "filesystem display after lookup changes requires a source-aware metadata plan",
            ));
        }
        for (command, streamed) in &validator.filesystem_sources {
            if *streamed {
                crate::intrinsics::filesystem::validate_stream_display(command, context)?;
            } else {
                crate::intrinsics::filesystem::validate_display(command, context)?;
            }
        }
    }
    Ok(())
}

struct CommandUsage {
    piped: bool,
    external: bool,
    merged_write_error: bool,
    direct_display: bool,
}

impl Validator<'_> {
    fn native_scalar_type(&self, value: &Expr) -> Option<crate::native_api::ResultType> {
        use crate::native_api::ResultType;
        match ungroup(value) {
            Expr::Variable(Variable::Local(name)) => crate::native_api::automatic_type(name),
            Expr::StaticMember(ty, name) => crate::native_api::static_property_type(ty, name).ok(),
            Expr::Member(receiver, name) => {
                let ResultType::Object(kind) = self.native_scalar_type(receiver)? else {
                    return None;
                };
                crate::native_api::property_type(kind, name).ok()
            }
            _ => None,
        }
    }

    fn startup_string(&self, value: &Expr) -> bool {
        matches!(
            constant_expr(value, &self.constants),
            Some(Value::String(_))
        ) || matches!(
            ungroup(value),
            Expr::Binary(_, BinaryOp::Format, _) | Expr::Interpolated(_)
        ) || matches!(
            self.native_scalar_type(value),
            Some(crate::native_api::ResultType::Text)
        )
    }

    fn startup_scalar(&self, value: &Expr) -> bool {
        constant_expr(value, &self.constants)
            .is_some_and(|value| crate::startup::format_scalar(&value))
            || self.integer_expr(value)
            || self.startup_string(value)
            || matches!(
                self.native_scalar_type(value),
                Some(
                    crate::native_api::ResultType::Integer | crate::native_api::ResultType::Boolean
                )
            )
    }

    fn projected_property(&self, shape: Shape, name: &str) -> Option<Shape> {
        let Shape::ProjectedScalars(index) = shape else {
            return None;
        };
        self.projected_fields
            .get(index)?
            .get(&name.to_ascii_lowercase())
            .copied()
    }

    fn projection_shape(&mut self, fields: BTreeMap<String, Shape>) -> Result<Shape, Unsupported> {
        if let Some(index) = self.projected_fields.iter().position(|old| old == &fields) {
            return Ok(Shape::ProjectedScalars(index));
        }
        let bytes = fields
            .keys()
            .try_fold(PROOF_NODE_BYTES, |bytes, name| {
                bytes.checked_add(name.len())?.checked_add(PROOF_NODE_BYTES)
            })
            .ok_or_else(|| Unsupported::new("projection schema budget exceeded"))?;
        self.proof_copy_bytes = self
            .proof_copy_bytes
            .checked_add(bytes)
            .filter(|bytes| *bytes <= MAX_PROOF_POOL)
            .ok_or_else(|| Unsupported::new("projection schema proof pool exceeded"))?;
        let index = self.projected_fields.len();
        self.projected_fields.push(fields);
        Ok(Shape::ProjectedScalars(index))
    }

    fn array_expr(&self, expr: &Expr) -> bool {
        if let Some(value) = constant_expr(expr, &self.constants) {
            return matches!(value, Value::Array(_));
        }
        match ungroup(expr) {
            Expr::Array(_) | Expr::Collect(_) | Expr::Literal(Value::Array(_)) => true,
            Expr::Variable(Variable::Local(name)) => self.array_locals.contains(name),
            _ => false,
        }
    }

    fn integer_expr(&self, expr: &Expr) -> bool {
        if let Some(value) = constant_expr(expr, &self.constants) {
            return value.as_integer().is_some();
        }
        match ungroup(expr) {
            Expr::Variable(Variable::Local(name)) => self.integer_locals.contains(name),
            Expr::Unary(UnaryOp::Negate, value) => self.integer_expr(value),
            Expr::Binary(left, BinaryOp::Add | BinaryOp::Subtract, right) => {
                self.integer_expr(left) && self.integer_expr(right)
            }
            Expr::Member(value, name) => {
                if self.array_expr(value)
                    && matches!(name.to_ascii_lowercase().as_str(), "count" | "length")
                {
                    return true;
                }
                let shape = match ungroup(value) {
                    Expr::Variable(Variable::Local(name)) if name == "_" || name == "psitem" => {
                        self.current
                    }
                    Expr::Variable(Variable::Local(name)) => self.locals.get(name).copied(),
                    _ => None,
                };
                matches!(
                    (shape, name.to_ascii_lowercase().as_str()),
                    (Some(Shape::MeasureRecord), "count")
                        | (Some(Shape::FileRecord | Shape::ProfileRecord), "length")
                )
            }
            _ => false,
        }
    }

    fn integer_script(&self, script: &Script) -> bool {
        matches!(script.statements.as_slice(), [Statement::Pipeline(Pipeline { stages, redirections })]
            if redirections.is_empty() && matches!(stages.as_slice(), [Stage::Expression(value)] if self.integer_expr(value)))
    }
    fn prove_regex(
        &mut self,
        left: &Value,
        operator: BinaryOp,
        right: &Value,
    ) -> Result<(), Unsupported> {
        if crate::operators::insensitive(operator) {
            crate::eval::validate_wildcard_profile(self.context)
                .map_err(|error| Unsupported::new(error.message))?;
        }
        let (_, captures) = crate::operators::regex(left, operator, right)
            .map_err(|error| Unsupported::new(error.message))?;
        if captures.is_some() {
            // This is only an initialization fact, never a folded capture value.
            self.constants
                .insert("proof:matches".into(), Value::Bool(true));
        }
        Ok(())
    }
    fn prove_membership(
        &self,
        left: &Expr,
        operator: BinaryOp,
        right: &Expr,
    ) -> Result<(), Unsupported> {
        let operand = |expr: &Expr| {
            constant_expr(expr, &self.constants).or_else(|| {
                match comparison_kind(expr, &self.constants, self.current) {
                    Some(Comparable::Int)
                        if self.current_object_row || matches!(expr, Expr::Variable(_)) =>
                    {
                        Some(Value::Int(0))
                    }
                    Some(Comparable::Bool) => Some(Value::Bool(false)),
                    _ => None,
                }
            })
        };
        let left = operand(left).ok_or_else(|| {
            Unsupported::new("membership collection/value requires proven primitive data")
        })?;
        let right = operand(right).ok_or_else(|| {
            Unsupported::new("membership collection/value requires proven primitive data")
        })?;
        crate::eval::membership(&left, operator, &right)
            .map(|_| ())
            .map_err(|error| Unsupported::new(error.message))
    }

    fn prove_comparison(
        &self,
        left: &Expr,
        operator: BinaryOp,
        right: &Expr,
    ) -> Result<(), Unsupported> {
        let left_value = constant_expr(left, &self.constants);
        let right_value = constant_expr(right, &self.constants);
        let left_kind = if self.integer_expr(left) {
            Some(Comparable::Int)
        } else {
            comparison_kind(left, &self.constants, self.current)
        };
        let right_kind = if self.integer_expr(right) {
            Some(Comparable::Int)
        } else {
            comparison_kind(right, &self.constants, self.current)
        };
        let unknown_left_string = left_value.is_none() && left_kind == Some(Comparable::Ascii);
        let unknown_right_string = right_value.is_none() && right_kind == Some(Comparable::Ascii);
        let string_values = |value: &Value| match value {
            Value::String(_) | Value::Null | Value::NoOutput => true,
            Value::Array(values) => values
                .iter()
                .all(|value| matches!(value, Value::String(_) | Value::Null | Value::NoOutput)),
            _ => false,
        };
        let has_string = |value: &Value| match value {
            Value::String(_) => true,
            Value::Array(values) => values.iter().any(|value| matches!(value, Value::String(_))),
            _ => false,
        };
        if ((unknown_left_string || unknown_right_string) && !is_equality(operator))
            || (unknown_right_string
                && !unknown_left_string
                && !left_value.as_ref().is_some_and(string_values))
            || (!is_equality(operator)
                && right_value.is_none()
                && right_kind == Some(Comparable::Int)
                && left_value.as_ref().is_some_and(has_string))
        {
            return Err(Unsupported::new(
                "comparison requires proven scalar/culture/coercion semantics",
            ));
        }
        let proxy = |value: Option<Value>, kind| {
            value.or_else(|| match kind {
                Some(Comparable::Null) => Some(Value::Null),
                Some(Comparable::Bool) => Some(Value::Bool(false)),
                Some(Comparable::Int) => Some(Value::Int(0)),
                Some(Comparable::Ascii) => Some(Value::String(String::new())),
                _ => None,
            })
        };
        let left = proxy(left_value, left_kind)
            .ok_or_else(|| Unsupported::new("comparison left value is not proven"))?;
        let right = proxy(right_value, right_kind)
            .ok_or_else(|| Unsupported::new("comparison right value is not proven"))?;
        crate::eval::comparison_operator(&left, operator, &right)
            .map(|_| ())
            .map_err(|error| Unsupported::new(error.message))
    }

    fn prove_wildcard(
        &self,
        left: &Expr,
        operator: BinaryOp,
        right: &Expr,
        shape: Shape,
    ) -> Result<(), Unsupported> {
        let left = ungroup(left);
        crate::eval::validate_wildcard_profile(self.context)
            .map_err(|error| Unsupported::new(error.message))?;
        let pattern = constant_expr(right, &self.constants)
            .ok_or_else(|| Unsupported::new("wildcard pattern must be statically known"))?;
        if let Some(value) = constant_expr(left, &self.constants) {
            return crate::eval::wildcard(&value, operator, &pattern)
                .map(|_| ())
                .map_err(|error| Unsupported::new(error.message));
        }
        if shape == Shape::Text {
            return crate::eval::validate_runtime_text_wildcard(&pattern, operator)
                .map_err(|error| Unsupported::new(error.message));
        }
        let current = matches!(left, Expr::Variable(Variable::Local(name)) if name == "_" || name == "psitem");
        let field = matches!(left, Expr::Member(value, name)
            if matches!(value.as_ref(), Expr::Variable(Variable::Local(name)) if name == "_" || name == "psitem")
                && property_is_string(self.current.unwrap_or(Shape::Unknown), None, name));
        if self.current_object_row
            && ((current && matches!(shape, Shape::SelectedStrings(_))) || field)
        {
            return crate::eval::wildcard_supports_selected(&pattern, operator)
                .map_err(|error| Unsupported::new(error.message));
        }
        Err(Unsupported::new(
            "wildcard input string conversion is not proven",
        ))
    }

    fn validate_callback(
        &mut self,
        script: &Script,
        input: Shape,
        proven: Option<&Value>,
    ) -> Result<Shape, Unsupported> {
        let old_current = self.current;
        let old_integers = self.integer_locals.clone();
        let old_arrays = self.array_locals.clone();
        let old_row = self.current_object_row;
        let old_item = self.constants.remove("_");
        let old_alias = self.constants.remove("psitem");
        let matches_initialized = self.constants.contains_key("proof:matches");
        let result = (|| {
            if let Some(value) = proven {
                let values = match value {
                    Value::Array(values) => values.as_slice(),
                    Value::NoOutput => &[],
                    value => std::slice::from_ref(value),
                };
                let mut shape = None;
                for value in values {
                    if !matches_initialized {
                        self.constants.remove("proof:matches");
                    }
                    let cost = proof_value_cost(value, MAX_PROOF_VALUE, 0)
                        .and_then(|bytes| bytes.checked_mul(2))
                        .ok_or_else(|| Unsupported::new("callback value proof budget exceeded"))?;
                    self.proof_copy_bytes = self
                        .proof_copy_bytes
                        .checked_add(cost)
                        .filter(|bytes| *bytes <= MAX_PROOF_POOL)
                        .ok_or_else(|| {
                            Unsupported::new("callback snapshot proof budget exceeded")
                        })?;
                    self.constants.insert("_".into(), value.clone());
                    self.constants.insert("psitem".into(), value.clone());
                    self.current = Some(value_shape(value));
                    self.current_object_row = matches!(value, Value::Object(_));
                    let next = self.script(script, false, false)?;
                    shape = Some(shape.map_or(next, |old| combine(old, next)));
                }
                if let Some(shape) = shape {
                    return Ok(shape);
                }
                self.constants.insert("_".into(), Value::Null);
                self.constants.insert("psitem".into(), Value::Null);
            }
            self.current = Some(input);
            self.current_object_row = self.incoming_object_rows;
            self.script(script, false, false)
        })();
        self.constants.remove("_");
        self.constants.remove("psitem");
        if let Some(value) = old_item {
            self.constants.insert("_".into(), value);
        }
        if let Some(value) = old_alias {
            self.constants.insert("psitem".into(), value);
        }
        self.current = old_current;
        self.current_object_row = old_row;
        self.integer_locals
            .retain(|name| old_integers.contains(name));
        self.array_locals.retain(|name| old_arrays.contains(name));
        result
    }

    fn validate_property_filter(
        &mut self,
        args: &Arguments<'_>,
        input: Shape,
        proven: Option<&Value>,
    ) -> Result<(), Unsupported> {
        let mut bound = BoundArgs::default();
        let mut bytes = 0usize;
        for expr in &args.positional {
            let value = constant_expr(expr, &self.constants).ok_or_else(|| {
                Unsupported::new("Where-Object property/value arguments must be statically known")
            })?;
            bytes += proof_value_cost(&value, MAX_PROOF_VALUE, 0)
                .ok_or_else(|| Unsupported::new("Where-Object argument proof budget exceeded"))?;
            if bytes > MAX_PROOF_VALUE {
                return Err(Unsupported::new(
                    "Where-Object argument proof budget exceeded",
                ));
            }
            bound.positional.push(value);
        }
        for (name, expr) in &args.named {
            let value = constant_expr(expr, &self.constants).ok_or_else(|| {
                Unsupported::new("Where-Object property/value arguments must be statically known")
            })?;
            bytes += proof_value_cost(&value, MAX_PROOF_VALUE, 0)
                .ok_or_else(|| Unsupported::new("Where-Object argument proof budget exceeded"))?;
            if bytes > MAX_PROOF_VALUE {
                return Err(Unsupported::new(
                    "Where-Object argument proof budget exceeded",
                ));
            }
            bound.named.insert(name.clone(), value);
        }
        for name in &args.switches {
            bound.named.insert(name.clone(), Value::Bool(true));
        }
        let (property, operator, value) =
            crate::eval::where_filter(&bound).map_err(|error| Unsupported::new(error.message))?;
        if crate::eval::where_presence(&bound) {
            return if self.projected_property(input, &property).is_some()
                || record_property(input, &property)
                || proven.is_some_and(|input| match input {
                    Value::Array(values) => values
                        .iter()
                        .all(|value| adapted_property_is_proven(value, &property)),
                    value => adapted_property_is_proven(value, &property),
                }) {
                Ok(())
            } else {
                Err(Unsupported::new(
                    "Where-Object presence requires a closed-model property",
                ))
            };
        }
        if crate::operators::is_regex(operator) {
            self.prove_regex(&Value::Array(Vec::new()), operator, &value)?;
        } else if matches!(operator, BinaryOp::Is | BinaryOp::IsNot) {
            crate::operators::type_test(&Value::Null, operator, &value)
                .map_err(|error| Unsupported::new(error.message))?;
        }
        if is_wildcard(operator) {
            crate::eval::validate_wildcard_profile(self.context)
                .map_err(|error| Unsupported::new(error.message))?;
        }
        if let Some(input) = proven {
            let inputs = match input {
                Value::Array(values) => values.as_slice(),
                Value::NoOutput => &[],
                input => std::slice::from_ref(input),
            };
            for input in inputs {
                if !adapted_property_is_proven(input, &property) {
                    return Err(Unsupported::new(
                        "Where-Object property adapter is outside the closed data model",
                    ));
                }
                proof_value_cost(input, MAX_PROOF_VALUE, 0).ok_or_else(|| {
                    Unsupported::new("Where-Object property proof budget exceeded")
                })?;
                let left = crate::eval::adapted_membership_property(input, &property)
                    .map_err(|error| Unsupported::new(error.message))?;
                if crate::operators::is_regex(operator) {
                    self.prove_regex(&left, operator, &value)?;
                } else if matches!(operator, BinaryOp::Is | BinaryOp::IsNot) {
                    crate::operators::type_test(&left, operator, &value)
                        .map_err(|error| Unsupported::new(error.message))?;
                } else if is_membership(operator) {
                    crate::eval::membership(&left, operator, &value)
                        .map_err(|error| Unsupported::new(error.message))?;
                } else if is_comparison(operator) {
                    crate::eval::comparison_operator(&left, operator, &value)
                        .map_err(|error| Unsupported::new(error.message))?;
                } else {
                    crate::eval::wildcard(&left, operator, &value)
                        .map_err(|error| Unsupported::new(error.message))?;
                }
            }
            return Ok(());
        }
        if is_comparison(operator) && self.incoming_object_rows {
            let proxy = match (input, property.to_ascii_lowercase().as_str()) {
                (Shape::FileRecord | Shape::ProfileRecord, "length")
                | (Shape::MeasureRecord, "count") => Some(Value::Int(0)),
                (Shape::FileRecord | Shape::ProfileRecord, "psiscontainer") => {
                    Some(Value::Bool(false))
                }
                (Shape::ProfileRecord, "name")
                | (Shape::EnvironmentProfileRecord, "name" | "key")
                    if is_equality(operator) =>
                {
                    Some(Value::String(String::new()))
                }
                (Shape::PathRecord, "count" | "length") => Some(Value::Null),
                _ => None,
            };
            if let Some(left) = proxy {
                return crate::eval::comparison_operator(&left, operator, &value)
                    .map(|_| ())
                    .map_err(|error| Unsupported::new(error.message));
            }
        }
        if is_wildcard(operator)
            && self.incoming_object_rows
            && (property_is_string(input, None, &property)
                || (matches!(input, Shape::SelectedStrings(_)) && !intrinsic_adapter(&property)))
        {
            return crate::eval::wildcard_supports_selected(&value, operator)
                .map_err(|error| Unsupported::new(error.message));
        }
        Err(Unsupported::new(
            "Where-Object property comparison requires proven input values",
        ))
    }

    fn script(
        &mut self,
        script: &Script,
        display: bool,
        top_level: bool,
    ) -> Result<Shape, Unsupported> {
        check_proof_pool(&self.constants)?;
        if self.depth >= self.context.limits.max_depth.min(MAX_DEPTH) {
            return Err(Unsupported::new("validation nesting limit exceeded"));
        }
        self.depth += 1;
        let mut output = None;
        for statement in &script.statements {
            let previous_api_region = self.api_region;
            if matches!(
                statement,
                Statement::If { .. } | Statement::Loop { .. } | Statement::Foreach { .. }
            ) {
                self.api_region = false;
            }
            self.steps += 1;
            if self.steps > self.context.limits.max_steps {
                return Err(Unsupported::new("validation step limit exceeded"));
            }
            let shape = match statement {
                Statement::SetMember { target, value } => {
                    if !top_level
                        || !self.api_region
                        || self.current.is_some()
                        || self.loop_boundary.is_some()
                    {
                        return Err(Unsupported::new(
                            "ProcessStartInfo setters require a straight-line top-level submission",
                        ));
                    }
                    let Expr::Member(receiver, property) = target else {
                        return Err(Unsupported::new("unsupported assignment target"));
                    };
                    let Expr::Variable(Variable::Local(name)) = receiver.as_ref() else {
                        return Err(Unsupported::new("native property assignment requires a direct local configuration variable"));
                    };
                    self.expr(value)?;
                    let argument = constant_expr(value, &self.constants).ok_or_else(|| {
                        Unsupported::new(
                            "ProcessStartInfo property values must be known before execution",
                        )
                    })?;
                    let configuration = self
                        .constants
                        .get_mut(name)
                        .ok_or_else(|| Unsupported::new("configuration variable is not proven"))?;
                    crate::native_api::configure(configuration, property, argument)
                        .map_err(|error| Unsupported::new(error.message))?;
                    Shape::Scalar
                }
                Statement::Function { .. } => return Err(Unsupported::new("unlowered function")),
                Statement::Break | Statement::Continue => {
                    if self
                        .loop_boundary
                        .is_none_or(|depth| self.expression_depth > depth)
                    {
                        return Err(Unsupported::new(
                            "loop control in a value subexpression requires fallback",
                        ));
                    }
                    Shape::Scalar
                }
                Statement::Loop {
                    initial,
                    condition,
                    body,
                    repeat,
                    ..
                } => {
                    self.script(initial, display, false)?;
                    let mut writes = BTreeSet::new();
                    loop_writes(body, &mut writes, false)?;
                    loop_writes(repeat, &mut writes, false)?;
                    if expr_mutates_bindings(condition) {
                        return Err(Unsupported::new(
                            "loop conditions cannot mutate variable bindings",
                        ));
                    }
                    let before = self.locals.clone();
                    let before_integers = self.integer_locals.clone();
                    let before_arrays = self.array_locals.clone();
                    for name in &writes {
                        self.constants.remove(name);
                    }
                    self.expr(condition)?;
                    let boundary = self.loop_boundary;
                    self.loop_boundary = Some(self.expression_depth);
                    let shape = self.script(body, display, false)?;
                    self.script(repeat, display, false)?;
                    self.loop_boundary = boundary;
                    for name in &writes {
                        if self.locals.get(name).copied().unwrap_or(Shape::Scalar)
                            != before.get(name).copied().unwrap_or(Shape::Scalar)
                            || (before_integers.contains(name)
                                && !self.integer_locals.contains(name))
                            || (before_arrays.contains(name) && !self.array_locals.contains(name))
                        {
                            return Err(Unsupported::new(
                                "loop assignments require stable primitive type invariants",
                            ));
                        }
                        self.constants.remove(name);
                    }
                    self.integer_locals
                        .retain(|name| before_integers.contains(name));
                    self.array_locals
                        .retain(|name| before_arrays.contains(name));
                    self.expr(condition)?;
                    shape
                }
                Statement::Pipeline(pipeline) => self.pipeline(pipeline, display)?,
                Statement::Assignment { target, value, op } => {
                    self.variable(target, true)?;
                    if matches!(target, Variable::Local(name) if name.eq_ignore_ascii_case("erroractionpreference"))
                        && (!matches!(op, AssignOp::Set | AssignOp::Bind)
                            || !matches!(constant_assignment(value, &self.constants), Some(Value::String(action)) if action.eq_ignore_ascii_case("Stop")))
                    {
                        return Err(Unsupported::new(
                            "ErrorActionPreference supports only a statically known Stop value",
                        ));
                    }
                    let shape = self.script(value, false, false)?;
                    if shape == Shape::Api(ApiType::ChildProcess) {
                        let Variable::Local(name) = target else {
                            return Err(Unsupported::new(
                                "launched processes require local ownership",
                            ));
                        };
                        if !matches!(value.statements.as_slice(), [Statement::Pipeline(Pipeline { stages, redirections })]
                            if redirections.is_empty() && matches!(stages.as_slice(),
                                [Stage::Expression(Expr::Call(target, _))] if matches!(target.as_ref(), Expr::StaticMember(_, member) if member.eq_ignore_ascii_case("Start"))))
                            || self.pending_processes.contains(name)
                        {
                            return Err(Unsupported::new("process aliases and replacing an unawaited process are outside the ownership profile"));
                        }
                        self.pending_processes.insert(name.clone());
                        self.registered_launches += 1;
                    } else if matches!(target, Variable::Local(name) if self.pending_processes.contains(name))
                    {
                        return Err(Unsupported::new(
                            "WaitForExit is required before replacing a launched process variable",
                        ));
                    }
                    if matches!(
                        shape,
                        Shape::Api(ApiType::ProcessStartInfo | ApiType::ArgumentList)
                    ) && !matches!(value.statements.as_slice(), [Statement::Pipeline(Pipeline { stages, redirections })]
                            if redirections.is_empty() && matches!(stages.as_slice(),
                                [Stage::Expression(Expr::Call(target, _))] if matches!(target.as_ref(), Expr::StaticMember(_, name) if name.eq_ignore_ascii_case("new"))))
                    {
                        return Err(Unsupported::new("aliased configuration/ArgumentList values require an alias-aware preflight"));
                    }
                    let integer = self.integer_script(value);
                    let array = matches!(value.statements.as_slice(), [Statement::Pipeline(Pipeline { stages, redirections })]
                        if redirections.is_empty() && matches!(stages.as_slice(), [Stage::Expression(value)] if self.array_expr(value)));
                    let mut constant = constant_assignment(value, &self.constants);
                    if !matches!(op, AssignOp::Set | AssignOp::Bind) {
                        let before = match target {
                            Variable::Local(name) => {
                                self.constants.get(&name.to_ascii_lowercase()).cloned()
                            }
                            Variable::Env(_) => None,
                        };
                        let exact_operands = before.is_some() && constant.is_some();
                        constant = before.zip(constant).and_then(|(left, right)| {
                            constant_arithmetic(
                                left,
                                if *op == AssignOp::Add {
                                    BinaryOp::Add
                                } else {
                                    BinaryOp::Subtract
                                },
                                right,
                            )
                        });
                        if constant.is_none()
                            && (exact_operands
                                || !(matches!(target, Variable::Local(name) if self.integer_locals.contains(name))
                                    && integer))
                        {
                            return Err(Unsupported::new("compound arithmetic requires statically proven values without overflow"));
                        }
                    }
                    match target {
                        Variable::Local(name) => {
                            if array && matches!(op, AssignOp::Set | AssignOp::Bind) {
                                self.array_locals.insert(name.clone());
                            } else {
                                self.array_locals.remove(name);
                            }
                            if integer {
                                self.integer_locals.insert(name.to_ascii_lowercase());
                            } else {
                                self.integer_locals.remove(&name.to_ascii_lowercase());
                            }
                            self.locals.insert(name.to_ascii_lowercase(), shape);
                            if let Some(value) = constant {
                                self.constants.insert(name.to_ascii_lowercase(), value);
                            } else {
                                self.constants.remove(&name.to_ascii_lowercase());
                            }
                        }
                        Variable::Env(name) => {
                            self.environment_changed = true;
                            let key = env_key(name);
                            if let Some(value) = constant {
                                self.constants.insert(key.clone(), value);
                                self.constants.remove(&format!("unknown:{key}"));
                            } else {
                                self.constants.remove(&key);
                                self.constants.insert(format!("unknown:{key}"), Value::Null);
                            }
                            self.filesystem_changed = true;
                            if name.eq_ignore_ascii_case("path")
                                || name.eq_ignore_ascii_case("pathext")
                            {
                                self.lookup_changed = true;
                            }
                        }
                    }
                    check_proof_pool(&self.constants)?;
                    continue;
                }
                Statement::If {
                    branches,
                    otherwise,
                } => {
                    let before = clone_locals(&self.locals, &mut self.proof_copy_bytes)?;
                    let before_integers = self.integer_locals.clone();
                    let before_arrays = self.array_locals.clone();
                    let mut integer_states = Vec::new();
                    let mut array_states = Vec::new();
                    let before_constants =
                        clone_constants(&self.constants, &mut self.proof_copy_bytes)?;
                    let mut states = Vec::new();
                    let mut constant_states = Vec::new();
                    let mut shape = None;
                    let before_display = self.display_classes.clone();
                    let mut branch_display = Vec::new();
                    for (condition, body) in branches {
                        self.locals = clone_locals(&before, &mut self.proof_copy_bytes)?;
                        self.integer_locals = before_integers.clone();
                        self.array_locals = before_arrays.clone();
                        self.constants =
                            clone_constants(&before_constants, &mut self.proof_copy_bytes)?;
                        self.display_classes = before_display.clone();
                        self.expr(condition)?;
                        let branch_shape = self.script(body, display, false)?;
                        shape = Some(shape.map_or(branch_shape, |old| combine(old, branch_shape)));
                        states.push(clone_locals(&self.locals, &mut self.proof_copy_bytes)?);
                        integer_states.push(self.integer_locals.clone());
                        array_states.push(self.array_locals.clone());
                        constant_states.push(clone_constants(
                            &self.constants,
                            &mut self.proof_copy_bytes,
                        )?);
                        for class in &self.display_classes {
                            if !branch_display.contains(class) {
                                branch_display.push(*class);
                            }
                        }
                    }
                    self.locals = before;
                    self.integer_locals = before_integers;
                    self.array_locals = before_arrays;
                    self.constants = before_constants;
                    self.display_classes = before_display;
                    let other_shape = self.script(otherwise, display, false)?;
                    states.push(clone_locals(&self.locals, &mut self.proof_copy_bytes)?);
                    integer_states.push(self.integer_locals.clone());
                    array_states.push(self.array_locals.clone());
                    constant_states.push(clone_constants(
                        &self.constants,
                        &mut self.proof_copy_bytes,
                    )?);
                    for class in &self.display_classes {
                        if !branch_display.contains(class) {
                            branch_display.push(*class);
                        }
                    }
                    self.display_classes = branch_display;
                    self.merge_locals(&states);
                    self.integer_locals
                        .retain(|name| integer_states.iter().all(|state| state.contains(name)));
                    self.array_locals
                        .retain(|name| array_states.iter().all(|state| state.contains(name)));
                    self.constants.retain(|name, value| {
                        constant_states
                            .iter()
                            .all(|state| state.get(name) == Some(value))
                    });
                    for state in &constant_states {
                        for key in state.keys().filter(|key| key.starts_with("env:")) {
                            if !self.constants.contains_key(key) {
                                self.constants.insert(format!("unknown:{key}"), Value::Null);
                            }
                        }
                        for key in state.keys().filter(|key| key.starts_with("unknown:env:")) {
                            self.constants.insert(key.clone(), Value::Null);
                            self.constants.remove(key.trim_start_matches("unknown:"));
                        }
                    }
                    combine(shape.unwrap_or(other_shape), other_shape)
                }
                Statement::Foreach {
                    variable,
                    iterable,
                    body,
                } => {
                    self.variable(&Variable::Local(variable.clone()), true)?;
                    if variable.eq_ignore_ascii_case("erroractionpreference") {
                        return Err(Unsupported::new(
                            "ErrorActionPreference requires a literal Stop assignment, not an iteration binding",
                        ));
                    }
                    let shape = self.expr(iterable)?;
                    if shape == Shape::Block {
                        return Err(Unsupported::new(
                            "foreach requires a finite value collection",
                        ));
                    }
                    let boundary = self.loop_boundary;
                    self.loop_boundary = Some(self.expression_depth);
                    let result = if has_loop_control(body)
                        || constant_expr(iterable, &self.constants).is_none()
                    {
                        let values = match constant_expr(iterable, &self.constants) {
                            Some(value) => match value {
                                Value::Array(values) => values,
                                Value::Null | Value::NoOutput => Vec::new(),
                                value => vec![value],
                            },
                            None if !matches!(shape, Shape::Unknown | Shape::Block) => Vec::new(),
                            None => {
                                return Err(Unsupported::new(
                                    "foreach requires a closed collection domain",
                                ))
                            }
                        };
                        let mut writes = BTreeSet::new();
                        loop_writes(body, &mut writes, false)?;
                        writes.insert(variable.clone());
                        let before = self.locals.clone();
                        let before_integers = self.integer_locals.clone();
                        let before_arrays = self.array_locals.clone();
                        for name in &writes {
                            self.constants.remove(name);
                        }
                        self.locals.insert(variable.clone(), shape);
                        self.integer_locals.remove(variable);
                        self.array_locals.remove(variable);
                        if !values.is_empty()
                            && values.iter().all(|value| value.as_integer().is_some())
                        {
                            self.integer_locals.insert(variable.clone());
                        }
                        let result = self.script(body, display, false)?;
                        for name in &writes {
                            if name != variable
                                && (self.locals.get(name).copied().unwrap_or(Shape::Scalar)
                                    != before.get(name).copied().unwrap_or(Shape::Scalar)
                                    || (before_integers.contains(name)
                                        && !self.integer_locals.contains(name))
                                    || (before_arrays.contains(name)
                                        && !self.array_locals.contains(name)))
                            {
                                return Err(Unsupported::new(
                                    "foreach control requires stable variable domains",
                                ));
                            }
                            self.constants.remove(name);
                        }
                        self.integer_locals
                            .retain(|name| before_integers.contains(name));
                        self.array_locals
                            .retain(|name| before_arrays.contains(name));
                        result
                    } else if let Some(value) = constant_expr(iterable, &self.constants) {
                        let values = match value {
                            Value::Array(values) => values,
                            Value::Null | Value::NoOutput => Vec::new(),
                            value => vec![value],
                        };
                        if values.len() > self.context.limits.max_values {
                            return Err(Unsupported::new("foreach collection limit exceeded"));
                        }
                        let before_locals = clone_locals(&self.locals, &mut self.proof_copy_bytes)?;
                        let before_integers = self.integer_locals.clone();
                        let before_arrays = self.array_locals.clone();
                        let before_constants =
                            clone_constants(&self.constants, &mut self.proof_copy_bytes)?;
                        let mut result = None;
                        if values.is_empty() {
                            self.locals.insert(variable.to_ascii_lowercase(), shape);
                            self.script(body, display, false)?;
                            self.locals = before_locals;
                            self.integer_locals = before_integers;
                            self.array_locals = before_arrays;
                            self.constants = before_constants;
                        } else {
                            for value in values {
                                self.integer_locals.remove(variable);
                                self.array_locals.remove(variable);
                                if value.as_integer().is_some() {
                                    self.integer_locals.insert(variable.clone());
                                }
                                if matches!(value, Value::Array(_)) {
                                    self.array_locals.insert(variable.clone());
                                }
                                self.locals
                                    .insert(variable.to_ascii_lowercase(), value_shape(&value));
                                self.constants.insert(variable.to_ascii_lowercase(), value);
                                let next = self.script(body, display, false)?;
                                result = Some(result.map_or(next, |old| combine(old, next)));
                            }
                        }
                        result.unwrap_or(Shape::Scalar)
                    } else {
                        return Err(Unsupported::new(
                            "foreach currently requires a statically finite collection",
                        ));
                    };
                    self.loop_boundary = boundary;
                    result
                }
                Statement::Return(value) => {
                    if self.expression_depth > 0 {
                        return Err(Unsupported::new(
                            "return inside a value subexpression requires pwsh control flow",
                        ));
                    }
                    if let Some(value) = value {
                        self.pipeline(value, display)?
                    } else {
                        Shape::Scalar
                    }
                }
                Statement::Exit(value) => {
                    if self.expression_depth > 0 {
                        return Err(Unsupported::new(
                            "exit inside a value subexpression requires pwsh control flow",
                        ));
                    }
                    if let Some(value) = value {
                        if !scalar_shape(self.expr(value)?)
                            || !(constant_expr(value, &self.constants)
                                .and_then(|value| value.as_integer())
                                .is_some_and(|value| i32::try_from(value).is_ok())
                                || (self.externals > 0
                                    && matches!(value, Expr::Variable(Variable::Local(name)) if name == "lastexitcode")))
                        {
                            return Err(Unsupported::new("exit requires a scalar value"));
                        }
                    }
                    Shape::Scalar
                }
            };
            check_proof_pool(&self.constants)?;
            self.api_region = previous_api_region;
            output = Some(output.map_or(shape, |old| combine(old, shape)));
        }
        self.depth -= 1;
        Ok(output.unwrap_or(Shape::Scalar))
    }

    fn merge_locals(&mut self, states: &[BTreeMap<String, Shape>]) {
        self.locals.clear();
        for state in states {
            for name in state.keys() {
                let shape = states
                    .iter()
                    .map(|state| state.get(name).copied().unwrap_or(Shape::Scalar))
                    .reduce(combine)
                    .unwrap_or(Shape::Scalar);
                self.locals.insert(name.clone(), shape);
            }
        }
    }

    fn variable(&self, variable: &Variable, assigning: bool) -> Result<Shape, Unsupported> {
        let Variable::Local(name) = variable else {
            return Ok(Shape::Scalar);
        };
        let name = name.to_ascii_lowercase();
        if matches!(name.as_str(), "psscriptroot" | "pscommandpath")
            && self.locals.contains_key(&name)
        {
            return if assigning {
                Err(Unsupported::new(
                    "script path automatic variables are read-only in the native subset",
                ))
            } else {
                Ok(Shape::Text)
            };
        }
        if let Some(result) = crate::native_api::automatic_type(&name) {
            return if assigning {
                Err(Unsupported::new("native identity variables are read-only"))
            } else {
                Ok(api_shape(result))
            };
        }
        if name == "erroractionpreference" {
            return Ok(Shape::Text);
        }
        if name == "matches" {
            return if !assigning && self.constants.contains_key("proof:matches") {
                Ok(Shape::Unknown)
            } else {
                Err(Unsupported::new(
                    "$Matches requires proven scalar initialization; assignment is not qualified",
                ))
            };
        }
        if name == "pwd" {
            return if assigning {
                Err(Unsupported::new(
                    "assigning $PWD requires automatic-variable shadowing support",
                ))
            } else {
                Ok(Shape::PathRecord)
            };
        }
        if matches!(name.as_str(), "_" | "psitem") {
            if assigning {
                return Err(Unsupported::new(
                    "assigning automatic variables is not implemented",
                ));
            }
            return Ok(self.current.unwrap_or(Shape::Scalar));
        }
        if matches!(
            name.as_str(),
            "?" | "lastexitcode" | "true" | "false" | "null"
        ) {
            return if assigning {
                Err(Unsupported::new(
                    "assigning automatic variables is not implemented",
                ))
            } else {
                Ok(Shape::Scalar)
            };
        }
        if name.starts_with("ps")
            || matches!(
                name.as_str(),
                "foreach"
                    | "switch"
                    | "event"
                    | "eventargs"
                    | "eventsubscriber"
                    | "sender"
                    | "errorview"
                    | "logcommandhealthevent"
                    | "logcommandlifecycleevent"
                    | "logenginehealthevent"
                    | "logenginelifecycleevent"
                    | "logproviderhealthevent"
                    | "logproviderlifecycleevent"
                    | "transcript"
                    | "currentlyexecutingcommand"
                    | "psunsupportedconsolehostreadline"
            )
        {
            return Err(Unsupported::new(
                "unsupported automatic or preference variable",
            ));
        }
        if matches!(
            name.as_str(),
            "args"
                | "input"
                | "this"
                | "host"
                | "home"
                | "pwd"
                | "pid"
                | "error"
                | "executioncontext"
                | "pshome"
                | "psversiontable"
                | "psculture"
                | "psuiculture"
                | "pscommandpath"
                | "psscriptroot"
                | "psboundparameters"
                | "myinvocation"
                | "matches"
                | "nestedpromptlevel"
                | "ofs"
                | "stacktrace"
                | "profile"
                | "shellid"
                | "psdebugcontext"
                | "pssenderinfo"
                | "pscmdlet"
                | "psstyle"
                | "enabledexperimentalfeatures"
                | "iswindows"
                | "islinux"
                | "ismacos"
                | "iscoreclr"
                | "consolefilename"
                | "maximumhistorycount"
                | "erroractionpreference"
                | "confirmpreference"
                | "debugpreference"
                | "verbosepreference"
                | "warningpreference"
                | "informationpreference"
                | "progresspreference"
                | "whatifpreference"
                | "psdefaultparametervalues"
                | "psnativecommandargumentpassing"
                | "psnativecommanduseerroractionpreference"
                | "psmoduleautoloadingpreference"
                | "pssessionapplicationname"
                | "pssessionconfigurationname"
                | "pssessionoption"
                | "outputencoding"
                | "formatenumerationlimit"
        ) {
            return Err(Unsupported::new(
                "unsupported automatic or preference variable",
            ));
        }
        Ok(self.locals.get(&name).copied().unwrap_or(Shape::Scalar))
    }

    fn expr(&mut self, expr: &Expr) -> Result<Shape, Unsupported> {
        if self.depth >= self.context.limits.max_depth.min(MAX_DEPTH) {
            return Err(Unsupported::new("validation nesting limit exceeded"));
        }
        self.depth += 1;
        let shape = match expr {
            Expr::StaticMember(ty, name) => api_shape(
                crate::native_api::static_property_type(ty, name)
                    .map_err(|error| Unsupported::new(error.message))?,
            ),
            Expr::Call(target, arguments) => {
                if matches!(target.as_ref(), Expr::StaticMember(ty, name) if crate::native_api::console_write_line(ty, name))
                {
                    if self.current.is_some() || self.loop_boundary.is_some() {
                        return Err(Unsupported::new(
                            "Console.WriteLine in callbacks/loops is not qualified",
                        ));
                    }
                    if arguments.len() != 1 {
                        return Err(Unsupported::new(
                            "Console.WriteLine supports exactly one proven string argument",
                        ));
                    }
                    self.expr(&arguments[0])?;
                    if !self.startup_string(&arguments[0]) {
                        return Err(Unsupported::new(
                            "Console.WriteLine supports exactly one proven string argument",
                        ));
                    }
                    self.depth -= 1;
                    return Ok(Shape::Scalar);
                }
                if self.current.is_some() || self.loop_boundary.is_some() {
                    return Err(Unsupported::new(
                        "native API calls in callbacks/loops require an iteration-aware proof",
                    ));
                }
                let values = arguments
                    .iter()
                    .map(|argument| {
                        self.expr(argument)?;
                        constant_expr(argument, &self.constants).ok_or_else(|| {
                            Unsupported::new("native API arguments require bounded known values")
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let effectful = matches!(target.as_ref(), Expr::StaticMember(_, name) if name.eq_ignore_ascii_case("Start") || name.eq_ignore_ascii_case("new"))
                    || matches!(target.as_ref(), Expr::Member(_, name) if name.eq_ignore_ascii_case("Add") || name.eq_ignore_ascii_case("WaitForExit"));
                if effectful && (!self.api_region || self.expression_depth > 0) {
                    return Err(Unsupported::new("native configuration/launch effects require a straight-line top-level submission"));
                }
                let result = match target.as_ref() {
                    Expr::StaticMember(ty, name) => {
                        if name.eq_ignore_ascii_case("Start") && (self.lookup_changed || self.filesystem_changed) {
                            return Err(Unsupported::new("process launch after lookup/filesystem changes requires a fresh invocation"));
                        }
                        let result = crate::native_api::static_call_type(ty, name, &values, self.context);
                        if matches!(&result, Ok(crate::native_api::ResultType::Object(ApiType::ChildProcess))) {
                            self.launches += 1;
                        }
                        result
                    }
                    Expr::Member(receiver, name) => {
                        let Shape::Api(kind) = self.expr(receiver)? else { return Err(Unsupported::new("method receiver type is not in the native API allowlist")); };
                        let result = crate::native_api::method_type(kind, name, &values);
                        if result.is_ok() && kind == ApiType::ChildProcess {
                            let Expr::Variable(Variable::Local(name)) = receiver.as_ref() else { return Err(Unsupported::new("WaitForExit requires a directly owned local process")); };
                            if !self.pending_processes.remove(name) && !self.persistent {
                                return Err(Unsupported::new("WaitForExit must target a distinct launched process"));
                            }
                        }
                        if result.is_ok() && kind == ApiType::ArgumentList {
                            let Expr::Member(owner, _) = receiver.as_ref() else { return Err(Unsupported::new("ArgumentList.Add requires a direct ProcessStartInfo variable")); };
                            let Expr::Variable(Variable::Local(owner)) = owner.as_ref() else { return Err(Unsupported::new("ArgumentList.Add requires a direct ProcessStartInfo variable")); };
                            let config = self.constants.get_mut(owner).ok_or_else(|| Unsupported::new("ProcessStartInfo configuration is not proven"))?;
                            crate::native_api::add_argument(config, values[0].clone(), &self.context.limits).map_err(|error| Unsupported::new(error.message))?;
                        }
                        result
                    }
                    _ => return Err(Unsupported::new("only allowlisted static and instance calls are supported")),
                }.map_err(|error| Unsupported::new(error.message))?;
                api_shape(result)
            }
            Expr::Literal(value) => value_shape(value),
            Expr::Variable(variable) => self.variable(variable, false)?,
            Expr::Array(values) => {
                let mut shape = None;
                for value in values {
                    let next = self.expr(value)?;
                    shape = Some(shape.map_or(next, |old| combine(old, next)));
                }
                shape.unwrap_or(Shape::Scalar)
            }
            Expr::Hashtable(entries) => {
                let mut flat = true;
                let mut supported = true;
                for (key, value) in entries {
                    if !key.is_ascii() {
                        return Err(Unsupported::new(
                            "non-ASCII hashtable key comparison is not implemented",
                        ));
                    }
                    let shape = self.expr(value)?;
                    flat &= scalar_shape(shape);
                    supported &= !matches!(shape, Shape::Unknown | Shape::Block | Shape::JsonData);
                }
                if !supported {
                    Shape::Unknown
                } else if flat {
                    Shape::FlatRecord
                } else {
                    Shape::Record
                }
            }
            Expr::Member(value, name) => {
                let base_shape = self.expr(value)?;
                if let Shape::Api(kind) = base_shape {
                    self.depth -= 1;
                    return crate::native_api::property_type(kind, name)
                        .map(api_shape)
                        .map_err(|error| Unsupported::new(error.message));
                }
                if base_shape == Shape::JsonData {
                    if name.eq_ignore_ascii_case("datetime")
                        && !crate::formatter::supports_profile(&self.context.rendering)
                    {
                        return Err(Unsupported::new("runtime DateTime ScriptProperty requires the qualified culture/rendering profile"));
                    }
                    if !crate::intrinsics::json::supports_runtime_member(name) {
                        return Err(Unsupported::new("runtime JSON member requires CLR method, enum, TimeSpan, indexer or intrinsic adaptation outside the JSON data model"));
                    }
                    self.depth -= 1;
                    return Ok(Shape::JsonData);
                }
                if matches!(ungroup(value), Expr::Variable(Variable::Local(name)) if name == "matches")
                {
                    if !matches!(name.to_ascii_lowercase().as_str(), "count" | "length") {
                        return Err(Unsupported::new(
                            "named captures require dictionary indexing, not member adaptation",
                        ));
                    }
                    self.depth -= 1;
                    return Ok(Shape::Scalar);
                }
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "gettype"
                        | "tostring"
                        | "getenumerator"
                        | "clone"
                        | "containskey"
                        | "containsvalue"
                        | "equals"
                        | "gethashcode"
                        | "compareto"
                        | "substring"
                        | "replace"
                        | "split"
                        | "trim"
                        | "toupper"
                        | "tolower"
                        | "startswith"
                        | "endswith"
                        | "indexof"
                        | "add"
                        | "remove"
                        | "clear"
                ) {
                    return Err(Unsupported::new("method adaptation is not implemented"));
                }
                if let Some(base) = constant_expr(value, &self.constants) {
                    if let Some(property) =
                        crate::intrinsics::json::adapted_scalar_property(&base, name)
                    {
                        self.depth -= 1;
                        return Ok(value_shape(&property));
                    }
                    match &base {
                        Value::Record(fields)
                            if fields.keys().any(|key| key.eq_ignore_ascii_case(name)) =>
                        {
                            value_shape(base.property(name).unwrap())
                        }
                        Value::Object(object)
                            if object.fields.keys().any(|key| property_name_eq(key, name)) =>
                        {
                            value_shape(base.property(name).unwrap())
                        }
                        Value::Object(object)
                            if object.kind == ObjectKind::OrderedHashtable
                                && matches!(
                                    name.to_ascii_lowercase().as_str(),
                                    "count" | "keys" | "values"
                                ) =>
                        {
                            value_shape(
                                &crate::eval::member(&base, name)
                                    .map_err(|error| Unsupported::new(error.message))?,
                            )
                        }
                        Value::Object(_) if record_property(base_shape, name) => Shape::Scalar,
                        Value::Record(_)
                            if matches!(name.to_ascii_lowercase().as_str(), "count" | "length") =>
                        {
                            Shape::Scalar
                        }
                        Value::Array(_)
                            if matches!(name.to_ascii_lowercase().as_str(), "count" | "length") =>
                        {
                            Shape::Scalar
                        }
                        Value::String(_) if name.eq_ignore_ascii_case("length") => Shape::Scalar,
                        Value::Null | Value::NoOutput if name.eq_ignore_ascii_case("count") => {
                            Shape::Scalar
                        }
                        _ => return Err(Unsupported::new("unsupported adapted property")),
                    }
                } else if self.projected_property(base_shape, name).is_some()
                    || record_property(base_shape, name)
                    || (self.array_expr(value)
                        && matches!(name.to_ascii_lowercase().as_str(), "count" | "length"))
                {
                    self.projected_property(base_shape, name)
                        .or_else(|| runtime_property(base_shape, name))
                        .unwrap_or(Shape::Integer)
                } else {
                    return Err(Unsupported::new(
                        "property is not proven to be an implemented data field",
                    ));
                }
            }
            Expr::Index(value, index) => {
                let shape = self.expr(value)?;
                self.expr(index)?;
                if shape == Shape::JsonData {
                    return Err(Unsupported::new("runtime JSON indexing can require UTF-16 code-unit and index-binding adaptation outside the JSON member model; use member access or ExpandProperty"));
                }
                if matches!(ungroup(value), Expr::Variable(Variable::Local(name)) if name == "matches")
                {
                    if !constant_expr(index, &self.constants)
                        .is_some_and(|value| value.as_integer().is_some())
                        && !matches!(constant_expr(index, &self.constants), Some(Value::String(key)) if key.is_ascii())
                    {
                        return Err(Unsupported::new(
                            "capture index must be a static integer or string",
                        ));
                    }
                    self.depth -= 1;
                    return Ok(Shape::Scalar);
                }
                if (matches!(value.as_ref(), Expr::Array(values) if values.len() == 1)
                    && matches!(index.as_ref(), Expr::Literal(Value::Int(0))))
                    || (self.array_expr(value) && self.integer_expr(index))
                {
                    shape
                } else {
                    let base = constant_expr(value, &self.constants).ok_or_else(|| {
                        Unsupported::new(
                            "indexing requires a statically proven collection or BMP string",
                        )
                    })?;
                    let key = constant_expr(index, &self.constants).ok_or_else(|| {
                        Unsupported::new("indexing requires a statically proven index")
                    })?;
                    match (&base, &key) {
                        (Value::String(text), key)
                            if key.as_integer().is_some()
                                && text.encode_utf16().count() == text.chars().count() => {}
                        (Value::Array(_), key) if key.as_integer().is_some() => {}
                        (Value::Record(_), Value::String(_)) => {}
                        (Value::Object(object), Value::String(_))
                            if object.kind == ObjectKind::OrderedHashtable => {}
                        _ => {
                            return Err(Unsupported::new(
                                "unsupported collection or supplementary Unicode indexing",
                            ))
                        }
                    }
                    if shape == Shape::Record {
                        Shape::Unknown
                    } else {
                        shape
                    }
                }
            }
            Expr::Unary(op, value) => {
                let value_shape = self.expr(value)?;
                if *op == UnaryOp::Negate
                    && constant_expr(expr, &self.constants).is_none()
                    && !(self.integer_expr(value)
                        && constant_expr(value, &self.constants).is_none())
                    && !(matches!(value_shape, Shape::Integer | Shape::Float)
                        && constant_expr(value, &self.constants).is_none())
                {
                    return Err(Unsupported::new(
                        "negation requires a proven value or closed numeric input",
                    ));
                }
                if *op == UnaryOp::Negate && matches!(value_shape, Shape::Integer | Shape::Float) {
                    value_shape
                } else {
                    Shape::Scalar
                }
            }
            Expr::Binary(left, op, right) => {
                let left_shape = self.expr(left)?;
                let initialized = self.constants.get("proof:matches").cloned();
                let right_shape = self.expr(right)?;
                if *op == BinaryOp::Format {
                    let Some(Value::String(template)) = constant_expr(left, &self.constants) else {
                        return Err(Unsupported::new(
                            "format template must be a statically known string",
                        ));
                    };
                    let (arguments, expand_array) = match ungroup(right) {
                        Expr::Array(values) => (values.as_slice(), false),
                        value => (std::slice::from_ref(value), true),
                    };
                    let mut count = 0;
                    for argument in arguments {
                        if let Some(value) = constant_expr(argument, &self.constants) {
                            let values = match &value {
                                Value::Array(values) if expand_array => values.as_slice(),
                                value => std::slice::from_ref(value),
                            };
                            if !values.iter().all(crate::startup::format_scalar) {
                                return Err(Unsupported::new(
                                    "format arguments require proven scalar strings, integers, Boolean or null",
                                ));
                            }
                            count += values.len();
                        } else {
                            if !self.startup_scalar(argument) || self.array_expr(argument) {
                                return Err(Unsupported::new(
                                    "format argument type is not proven scalar",
                                ));
                            }
                            count += 1;
                        }
                    }
                    crate::startup::validate_format(&template, count)
                        .map_err(|error| Unsupported::new(error.message))?;
                    self.depth -= 1;
                    return Ok(Shape::Text);
                }
                if matches!(op, BinaryOp::And | BinaryOp::Or) {
                    self.constants.remove("proof:matches");
                    if let Some(value) = initialized {
                        self.constants.insert("proof:matches".into(), value);
                    }
                }
                if crate::operators::is_regex(*op) {
                    if expr_mutates_bindings(left) || expr_mutates_bindings(right) {
                        return Err(Unsupported::new("regex operands cannot mutate bindings"));
                    }
                    let left = constant_expr(left, &self.constants)
                        .ok_or_else(|| Unsupported::new("regex input must be statically proven"))?;
                    let right = constant_expr(right, &self.constants).ok_or_else(|| {
                        Unsupported::new("regex pattern must be statically proven")
                    })?;
                    self.prove_regex(&left, *op, &right)?;
                } else if matches!(op, BinaryOp::Is | BinaryOp::IsNot) {
                    if expr_mutates_bindings(left) || expr_mutates_bindings(right) {
                        return Err(Unsupported::new("type operands cannot mutate bindings"));
                    }
                    let left = constant_expr(left, &self.constants)
                        .or_else(|| self.integer_expr(left).then_some(Value::Int(0)))
                        .or_else(|| match left_shape {
                            Shape::Float => Some(Value::Float(0.0)),
                            Shape::Integer => Some(Value::Int(0)),
                            Shape::Text => Some(Value::String(String::new())),
                            Shape::Boolean => Some(Value::Bool(false)),
                            Shape::EnvironmentRecord | Shape::EnvironmentProfileRecord => {
                                Some(Value::Object(NativeObject::new(
                                    ObjectKind::Environment,
                                    BTreeMap::new(),
                                )))
                            }
                            Shape::Api(kind) => Some(Value::Object(NativeObject::new(
                                ObjectKind::Api(kind),
                                BTreeMap::new(),
                            ))),
                            _ => None,
                        })
                        .ok_or_else(|| Unsupported::new("type input must be statically proven"))?;
                    let right = constant_expr(right, &self.constants).ok_or_else(|| {
                        Unsupported::new("type name must be statically recognized")
                    })?;
                    crate::operators::type_test(&left, *op, &right)
                        .map_err(|error| Unsupported::new(error.message))?;
                } else if is_comparison(*op) {
                    if !matches!(
                        (left_shape, right_shape),
                        (Shape::Integer, Shape::Integer) | (Shape::Boolean, Shape::Boolean)
                    ) {
                        self.prove_comparison(left, *op, right)?;
                    }
                } else if is_membership(*op) {
                    self.prove_membership(left, *op, right)?;
                } else if is_wildcard(*op) {
                    self.prove_wildcard(left, *op, right, left_shape)?;
                }
                let runtime_numeric = (constant_expr(left, &self.constants).is_none()
                    || constant_expr(right, &self.constants).is_none())
                    && (self.integer_expr(left)
                        || matches!(left_shape, Shape::Integer | Shape::Float))
                    && (self.integer_expr(right)
                        || matches!(right_shape, Shape::Integer | Shape::Float));
                if matches!(op, BinaryOp::Add | BinaryOp::Subtract)
                    && constant_expr(expr, &self.constants).is_none()
                    && (!(self.integer_expr(left) && self.integer_expr(right))
                        || (constant_expr(left, &self.constants).is_some()
                            && constant_expr(right, &self.constants).is_some()))
                    && !runtime_numeric
                {
                    return Err(Unsupported::new(
                        "arithmetic requires statically proven values without overflow",
                    ));
                }
                if matches!(op, BinaryOp::Add | BinaryOp::Subtract) && runtime_numeric {
                    if left_shape == Shape::Float || right_shape == Shape::Float {
                        Shape::Float
                    } else {
                        Shape::Integer
                    }
                } else if matches!(op, BinaryOp::Add) {
                    combine(left_shape, right_shape)
                } else {
                    Shape::Scalar
                }
            }
            Expr::Interpolated(parts) => {
                for part in parts {
                    if let StringPart::Expression(expr) = part {
                        if !text_shape(self.expr(expr)?) {
                            return Err(Unsupported::new(
                                "record interpolation is not implemented",
                            ));
                        }
                    }
                }
                Shape::Scalar
            }
            Expr::Subexpression(script) | Expr::Collect(script) => {
                self.expression_depth += 1;
                let shape = self.script(script, false, false)?;
                self.expression_depth -= 1;
                shape
            }
            Expr::Block(script) => {
                let locals = clone_locals(&self.locals, &mut self.proof_copy_bytes)?;
                let integers = self.integer_locals.clone();
                let arrays = self.array_locals.clone();
                let constants = clone_constants(&self.constants, &mut self.proof_copy_bytes)?;
                self.script(script, false, false)?;
                self.locals = locals;
                self.integer_locals = integers;
                self.array_locals = arrays;
                self.constants = constants;
                Shape::Block
            }
        };
        self.depth -= 1;
        Ok(shape)
    }

    fn pipeline(&mut self, pipeline: &Pipeline, display: bool) -> Result<Shape, Unsupported> {
        let native_spans = crate::eval::native_spans(pipeline);
        let streamed_native_input = native_spans.last().is_some_and(|span| {
            span.start > 0
                && span.end == pipeline.stages.len()
                && (span.start == 1
                    || crate::eval::has_streaming_stages(&pipeline.stages[..span.start]))
        });
        if !native_spans.is_empty() {
            if native_spans.iter().map(|span| span.len()).sum::<usize>()
                > self.context.limits.max_depth.min(64)
                || !pipeline.redirections.is_empty()
            {
                return Err(Unsupported::new(
                    "native pipeline stage count/redirection form is not qualified",
                ));
            }
            if native_spans
                .iter()
                .any(|span| span.end < pipeline.stages.len())
                || !display
            {
                crate::process::pipeline::validate_text_profile()
                    .map_err(|error| Unsupported::new(error.message))?;
            }
        }
        if pipeline.stages.is_empty() {
            return Err(Unsupported::new("empty pipeline"));
        }
        let merged_errors = pipeline.redirections.iter().any(|redirect| {
            redirect.stream == 2 && matches!(redirect.target, RedirectTarget::Stream(1))
        });
        let merged_write_error = merged_errors
            && matches!(pipeline.stages.as_slice(),
            [Stage::Command(command)] if crate::intrinsics::canonical(&command.name) == "write-error");
        if merged_errors
            && !merged_write_error
            && !pipeline
                .stages
                .iter()
                .all(|stage| stage_has_no_diagnostics(stage, &self.constants))
        {
            return Err(Unsupported::new(
                "mixed success/error stream ordering requires an event-aware pipeline plan",
            ));
        }
        for (index, stage) in pipeline.stages.iter().enumerate() {
            if matches!(stage, Stage::Command(command)
                if crate::intrinsics::canonical(&command.name) == "select-object"
                    && command.arguments.iter().any(|arg| matches!(arg, Argument::Named(name, _) if name.eq_ignore_ascii_case("first"))))
                && pipeline.stages[..index].iter().any(|stage| {
                    !matches!(stage,Stage::Command(command) if crate::eval::is_native(command))
                        && !stage_is_effect_free(stage, &self.constants)
                        && !(crate::eval::has_streaming_tail(pipeline)
                            && stage_is_pure_callback(stage, &self.constants))
                })
            {
                return Err(Unsupported::new(
                    "Select-Object -First cannot short-circuit effectful upstream work",
                ));
            }
        }
        let outer_rows = self.incoming_object_rows;
        let mut object_rows = false;
        let mut shape = Shape::Scalar;
        let mut proven_input = None;
        let mut exact_input = true;
        for (index, stage) in pipeline.stages.iter().enumerate() {
            shape = match stage {
                Stage::Invoke { .. } => {
                    return Err(Unsupported::new("unlowered command invocation"))
                }
                Stage::Expression(expr) => {
                    if index != 0 {
                        return Err(Unsupported::new("expression after pipeline operator"));
                    }
                    self.expr(expr)?
                }
                Stage::Block(script) | Stage::ScriptFile { body: script, .. } => {
                    if index != 0 {
                        return Err(Unsupported::new(
                            "literal blocks cannot consume pipeline input",
                        ));
                    }
                    let locals = clone_locals(&self.locals, &mut self.proof_copy_bytes)?;
                    let integers = self.integer_locals.clone();
                    let arrays = self.array_locals.clone();
                    let constants = clone_constants(&self.constants, &mut self.proof_copy_bytes)?;
                    if let Stage::ScriptFile { path, .. } = stage {
                        if self.filesystem_changed || self.lookup_changed {
                            return Err(Unsupported::new(
                                "script invocation after filesystem or lookup changes requires fallback",
                            ));
                        }
                        for (name, value) in [
                            ("pscommandpath", path.to_str()),
                            (
                                "psscriptroot",
                                path.parent().and_then(std::path::Path::to_str),
                            ),
                        ] {
                            let value =
                                value.ok_or_else(|| Unsupported::new("non-Unicode script path"))?;
                            self.locals.insert(name.into(), Shape::Text);
                            self.constants
                                .insert(name.into(), Value::String(value.into()));
                        }
                    }
                    let expression_depth = self.expression_depth;
                    self.expression_depth = 0;
                    let api_region = self.api_region;
                    self.api_region = false;
                    let shape = self.script(script, false, false)?;
                    self.api_region = api_region;
                    self.expression_depth = expression_depth;
                    self.locals = locals;
                    self.integer_locals = integers;
                    self.array_locals = arrays;
                    self.constants = child_scope_constants(constants, &self.constants);
                    check_proof_pool(&self.constants)?;
                    shape
                }
                Stage::Command(command) => {
                    if shape == Shape::NativeBytes && !crate::eval::is_native(command) {
                        shape = Shape::Text;
                        proven_input = None;
                        exact_input = true;
                    }
                    if !exact_input
                        && shape != Shape::JsonData
                        && matches!(
                            crate::intrinsics::canonical(&command.name).as_str(),
                            "convertto-json" | "convertfrom-json"
                        )
                    {
                        return Err(Unsupported::new(
                            "JSON input after a filter needs an exact value proof",
                        ));
                    }
                    self.incoming_object_rows = object_rows;
                    let matches_initialized = self.constants.contains_key("proof:matches");
                    let shape = self.command(
                        command,
                        shape,
                        CommandUsage {
                            piped: index > 0,
                            external: native_spans.iter().any(|span| span.contains(&index))
                                && pipeline.redirections.is_empty(),
                            merged_write_error,
                            direct_display: display
                                && (pipeline.stages.len() == 1
                                    || crate::eval::has_streaming_tail(pipeline)
                                    || streamed_native_input)
                                && pipeline.redirections.is_empty(),
                        },
                        if exact_input
                            || !matches!(
                                crate::intrinsics::canonical(&command.name).as_str(),
                                "convertto-json" | "convertfrom-json"
                            )
                        {
                            proven_input.as_ref()
                        } else {
                            None
                        },
                    )?;
                    // Proven pipeline input is an over-approximation after
                    // filtering. Do not infer that a callback actually ran.
                    if !matches_initialized {
                        self.constants.remove("proof:matches");
                    }
                    shape
                }
            };
            proven_input = match stage {
                Stage::Expression(expr) => constant_expr(expr, &self.constants),
                Stage::Block(script) | Stage::ScriptFile { body: script, .. }
                    if native_spans.iter().any(|span| span.start == index + 1) =>
                {
                    constant_script(script, &self.constants)
                }
                Stage::Command(command)
                    if crate::intrinsics::canonical(&command.name) == "where-object" =>
                {
                    let input = proof_arguments(command, &self.constants)
                        .ok()
                        .and_then(|args| args.get("inputobject").cloned())
                        .map(|value| Value::Array(vec![value]))
                        .or(proven_input);
                    if exact_input {
                        if let Some(value) = input.as_ref().and_then(|input| {
                            constant_pipeline_stage(command, input, &self.constants)
                        }) {
                            Some(value)
                        } else {
                            exact_input = false;
                            input
                        }
                    } else {
                        input
                    }
                }
                Stage::Command(command)
                    if matches!(
                        crate::intrinsics::canonical(&command.name).as_str(),
                        "sort-object" | "select-object" | "measure-object"
                    ) =>
                {
                    let empty = Value::Array(Vec::new());
                    prove_transform_command(
                        command,
                        proven_input
                            .as_ref()
                            .or_else(|| (index == 0).then_some(&empty)),
                        self.context,
                        &self.constants,
                    )
                    .ok()
                }
                Stage::Command(command)
                    if crate::intrinsics::canonical(&command.name) == "write-output" =>
                {
                    let empty = Value::Array(Vec::new());
                    prove_transform_command(
                        command,
                        proven_input
                            .as_ref()
                            .or_else(|| (index == 0).then_some(&empty)),
                        self.context,
                        &self.constants,
                    )
                    .ok()
                }
                Stage::Command(command)
                    if matches!(
                        crate::intrinsics::canonical(&command.name).as_str(),
                        "convertto-json" | "convertfrom-json"
                    ) =>
                {
                    let command = validation_command(
                        command,
                        &crate::intrinsics::canonical(&command.name),
                        &self.constants,
                    )?;
                    crate::intrinsics::json::prove(
                        &command,
                        if exact_input {
                            proven_input.as_ref()
                        } else {
                            None
                        },
                    )
                    .ok()
                    .map(Value::Array)
                }
                Stage::Command(command) if exact_input => proven_input
                    .as_ref()
                    .and_then(|input| constant_pipeline_stage(command, input, &self.constants)),
                _ => None,
            };
            if let Some(value) = &proven_input {
                self.proof_copy_bytes =
                    self.proof_copy_bytes
                        .checked_add(proof_value_cost(value, MAX_PROOF_VALUE, 0).ok_or_else(
                            || Unsupported::new("pipeline proof value budget exceeded"),
                        )?)
                        .filter(|bytes| *bytes <= MAX_PROOF_POOL)
                        .ok_or_else(|| Unsupported::new("pipeline proof pool budget exceeded"))?;
            }
            object_rows = match stage {
                Stage::Command(command)
                    if matches!(
                        crate::intrinsics::canonical(&command.name).as_str(),
                        "where-object" | "sort-object"
                    ) =>
                {
                    object_rows
                }
                Stage::Command(command) => {
                    matches!(
                        crate::intrinsics::canonical(&command.name).as_str(),
                        "get-childitem"
                            | "get-item"
                            | "new-item"
                            | "get-location"
                            | "resolve-path"
                            | "select-object"
                            | "measure-object"
                            | "select-string"
                    ) && display_mask(shape).count_ones() == 1
                        && display_mask(shape) & !1 != 0
                }
                _ => false,
            };
        }
        if merged_write_error {
            shape = Shape::ErrorRecord;
        }
        if !native_spans.is_empty() {
            self.filesystem_changed = true;
            if shape == Shape::NativeBytes {
                shape = Shape::Text;
            }
        }
        for redirection in &pipeline.redirections {
            if !matches!(redirection.stream, 1 | 2) {
                return Err(Unsupported::new("unsupported redirection stream"));
            }
            if let RedirectTarget::File(expr) = &redirection.target {
                self.expr(expr)?;
                let path = static_string(expr)
                    .ok_or_else(|| Unsupported::new("redirection path must be a static string"))?;
                validate_path(&path, false)?;
                crate::intrinsics::content::literal_path(&path, self.context)
                    .map_err(|error| Unsupported::new(error.message))?;
                self.filesystem_changed = true;
            }
            if matches!(redirection.target, RedirectTarget::Stream(stream) if stream != 1 || redirection.stream != 2 || redirection.append)
            {
                return Err(Unsupported::new("unsupported stream merge"));
            }
        }
        let output_redirected = pipeline.redirections.iter().any(|r| r.stream == 1);
        if display || output_redirected {
            if proven_input
                .as_ref()
                .is_some_and(|value| !crate::formatter::supports_value(value))
            {
                return Err(Unsupported::new(
                    "unsupported automatic output value payload",
                ));
            }
            if output_redirected {
                self.display_in_file(shape)?;
            } else {
                self.display(shape)?;
            }
        }
        self.incoming_object_rows = outer_rows;
        Ok(if output_redirected {
            Shape::Scalar
        } else {
            shape
        })
    }

    fn display(&mut self, shape: Shape) -> Result<(), Unsupported> {
        if let Shape::Api(kind) = shape {
            return if kind == ApiType::Version
                && crate::formatter::supports_profile(&self.context.rendering)
            {
                Ok(())
            } else {
                Err(Unsupported::new(
                    "this native API object requires explicit supported property projection",
                ))
            };
        }
        if scalar_shape(shape) {
            return Ok(());
        }
        if shape == Shape::JsonData {
            if !crate::formatter::supports_profile(&self.context.rendering) {
                return Err(Unsupported::new(
                    "runtime JSON display requires the qualified rendering profile",
                ));
            }
            if self
                .display_classes
                .iter()
                .any(|class| *class != DisplayClass::Json)
            {
                return Err(Unsupported::new(
                    "runtime JSON mixed with non-JSON object views requires a cross-view plan",
                ));
            }
            if !self.display_classes.contains(&DisplayClass::Json) {
                self.display_classes.push(DisplayClass::Json);
            }
            return Ok(());
        }
        if matches!(shape, Shape::Block | Shape::Unknown) {
            return Err(Unsupported::new("unsupported automatic output value shape"));
        }
        if !crate::formatter::supports_profile(&self.context.rendering) {
            return Err(Unsupported::new(
                "unsupported automatic output rendering profile",
            ));
        }
        let mask = display_mask(shape);
        if mask.count_ones() > 1 {
            return Err(Unsupported::new(
                "mixed automatic output views require an emission-order plan",
            ));
        }
        for (bit, class) in [
            (1, DisplayClass::Hashtable),
            (2, DisplayClass::Object(ObjectKind::FileSystem)),
            (4, DisplayClass::Object(ObjectKind::PathInfo)),
            (8, DisplayClass::Object(ObjectKind::Selected)),
            (16, DisplayClass::Object(ObjectKind::Measure)),
            (32, DisplayClass::Object(ObjectKind::Match)),
            (64, DisplayClass::ErrorRecord),
            (128, DisplayClass::Object(ObjectKind::Environment)),
        ] {
            if mask & bit == 0 {
                continue;
            }
            if let DisplayClass::Object(kind) = class {
                if !crate::formatter::supports_kind(kind) {
                    return Err(Unsupported::new("unsupported automatic output object kind"));
                }
                if class == DisplayClass::ErrorRecord
                    && !crate::formatter::supports_value(&Value::ErrorRecord(
                        NativeErrorRecord::new("Write-Error", ""),
                    ))
                {
                    return Err(Unsupported::new(
                        "unsupported automatic error-record output",
                    ));
                }
            }
            for previous in &self.display_classes {
                let supported = match (*previous, class) {
                    (DisplayClass::Object(previous), DisplayClass::Object(next)) => {
                        crate::formatter::supports_transition(previous, next)
                    }
                    _ => *previous == class,
                };
                if !supported {
                    return Err(Unsupported::new(
                        "unsupported automatic output cross-view transition",
                    ));
                }
            }
            if !self.display_classes.contains(&class) {
                self.display_classes.push(class);
            }
        }
        self.displays_filesystem |= mask & 2 != 0;
        Ok(())
    }

    fn display_in_file(&mut self, shape: Shape) -> Result<(), Unsupported> {
        let terminal_views = std::mem::take(&mut self.display_classes);
        let result = self.display(shape);
        self.display_classes = terminal_views;
        result
    }

    fn command(
        &mut self,
        command: &Command,
        input: Shape,
        usage: CommandUsage,
        proven_input: Option<&Value>,
    ) -> Result<Shape, Unsupported> {
        let CommandUsage {
            piped,
            external,
            merged_write_error,
            direct_display,
        } = usage;
        let name = crate::intrinsics::canonical(&command.name);
        if self.expression_depth > 0 && name == "write-error" && !merged_write_error {
            return Err(Unsupported::new(
                "error-producing value subexpressions require pwsh",
            ));
        }
        let spec = crate::intrinsics::spec(&name).or_else(|| crate::eval::spec(&name));
        let Some(spec) = spec else {
            let pager = cfg!(windows) && name == "more" && piped && command.arguments.is_empty();
            if !command.name.contains(['\\', '/', '.'])
                && (command.name.contains('-') || unsupported_alias(&name))
                && !pager
            {
                return Err(Unsupported::new(format!(
                    "unknown or unsupported command: {}",
                    command.name
                )));
            }
            crate::process::resolve_executable(
                if pager { "more.com" } else { &command.name },
                self.context,
            )
            .map_err(|error| Unsupported {
                reason: format!(
                    "unknown or unsupported command: {} ({})",
                    command.name, error.reason
                ),
                offset: error.offset,
            })?;
            if !external || self.lookup_changed {
                return Err(Unsupported::new(
                    "external execution requires a qualified native segment and unchanged lookup state",
                ));
            }
            if piped && input != Shape::NativeBytes {
                self.display_in_file(input)?;
            }
            let windows_legacy_arguments = cfg!(windows)
                && std::path::Path::new(&command.name)
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        ["cmd", "cscript", "find", "sqlcmd", "wscript"]
                            .iter()
                            .any(|legacy| name.eq_ignore_ascii_case(legacy))
                    });
            for argument in &command.arguments {
                let expr = match argument {
                    Argument::Positional(expr) => expr,
                    Argument::Named(_, Some(_)) => {
                        return Err(Unsupported::new(
                            "native named colon arguments are not implemented",
                        ));
                    }
                    Argument::Named(_, None) => continue,
                };
                self.expr(expr)?;
                let argument = constant_expr(expr, &self.constants);
                if matches!(argument, Some(Value::Null)) {
                    return Err(Unsupported::new(
                        "native null argument binding requires pwsh",
                    ));
                }
                let value = static_scalar(expr)
                    .or_else(|| match argument {
                        Some(
                            value @ (Value::String(_)
                            | Value::Int32(_)
                            | Value::Int(_)
                            | Value::UInt64(_)
                            | Value::Bool(_)),
                        ) => value.text().ok(),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        Unsupported::new("external arguments require bounded known scalar values")
                    })?;
                if value.contains(['"', '\0', '\r', '\n']) {
                    return Err(Unsupported::new("unsupported native argument quoting"));
                }
                if value == "--%" || (windows_legacy_arguments && value.is_empty()) {
                    return Err(Unsupported::new(
                        "native stop-parsing or Windows legacy empty-argument binding requires pwsh",
                    ));
                }
            }
            self.externals += 1;
            self.filesystem_changed = true;
            return Ok(Shape::NativeBytes);
        };
        let args = bind(command, spec)?;
        validate_binding(&name, &args)?;
        if name == "clear-host" {
            return if self.context.clear_host
                && !piped
                && args.positional.is_empty()
                && args.named.is_empty()
                && args.switches.is_empty()
            {
                Ok(Shape::Scalar)
            } else {
                Err(Unsupported::new(
                    "Clear-Host requires an interactive host and no arguments/input",
                ))
            };
        }
        if matches!(name.as_str(), "write-host" | "write-warning") {
            if piped {
                return Err(Unsupported::new(
                    "host message pipeline binding is not qualified",
                ));
            }
            let args = proof_arguments(command, &self.constants)?;
            if name == "write-host" {
                crate::eval::host_message(&args, self.context.limits.max_output_bytes)
                    .map_err(|error| Unsupported::new(error.message))?;
            } else {
                let message = args
                    .get("message")
                    .or_else(|| args.positional.first())
                    .ok_or_else(|| Unsupported::new("Write-Warning requires a message"))?;
                message
                    .text()
                    .map_err(|error| Unsupported::new(error.message))?;
                if args.get("message").is_some() && !args.positional.is_empty() {
                    return Err(Unsupported::new("Write-Warning message specified twice"));
                }
            }
            return Ok(Shape::Scalar);
        }
        let explicit_input = if matches!(
            name.as_str(),
            "where-object" | "select-object" | "sort-object" | "measure-object"
        ) {
            args.named
                .get("inputobject")
                .map(|expr| {
                    if piped {
                        return Err(Unsupported::new(
                            "explicit InputObject cannot be combined with pipeline input",
                        ));
                    }
                    constant_expr(expr, &self.constants)
                        .map(|value| Value::Array(vec![value]))
                        .ok_or_else(|| {
                            Unsupported::new("InputObject requires a bounded value proof")
                        })
                })
                .transpose()?
        } else {
            None
        };
        let proven_input = explicit_input.as_ref().or(proven_input);
        let input = explicit_input.as_ref().map(value_shape).unwrap_or(input);
        let calculated = name == "select-object"
            && args
                .named
                .get("property")
                .copied()
                .or_else(|| args.positional.first().copied())
                .is_some_and(has_calculation);
        if name == "write-output"
            && piped
            && (!args.positional.is_empty() || args.named.contains_key("inputobject"))
        {
            return Err(Unsupported::new(
                "Write-Output with both pipeline input and explicit InputObject requires pwsh binding diagnostics",
            ));
        }
        if args.positional.len() + args.named.len() > 1
            && args
                .positional
                .iter()
                .chain(args.named.values())
                .any(|expr| !matches!(expr, Expr::Block(_)) && expr_has_regex(expr))
        {
            return Err(Unsupported::new(
                "multiple arguments with regex effects require an evaluation-order plan",
            ));
        }
        for expr in args.positional.iter().chain(args.named.values()) {
            if calculated && has_calculation(expr) {
                let mut blocks = Vec::new();
                calculation_blocks(expr, &mut blocks)?;
                for block in blocks {
                    if proven_input.is_some() {
                        self.validate_callback(block, input, proven_input)?;
                    } else {
                        runtime_calculation(block, input, &self.constants)?;
                    }
                }
                continue;
            }
            if !matches!(expr, Expr::Block(_)) && expr_mutates_bindings(expr) {
                return Err(Unsupported::new(
                    "argument expressions that mutate bindings require an evaluation-order plan",
                ));
            }
            if let Expr::Block(script) = expr {
                if matches!(name.as_str(), "where-object" | "foreach-object")
                    && script_mutates_bindings(script)
                {
                    return Err(Unsupported::new(
                        "pipeline callbacks that mutate bindings require an iteration-aware plan",
                    ));
                }
                if matches!(name.as_str(), "where-object" | "foreach-object") {
                    continue;
                }
                let old_current = self.current;
                self.current = Some(input);
                self.script(script, false, false)?;
                self.current = old_current;
            } else {
                self.expr(expr)?;
            }
        }
        if name == "write-error" {
            let message = args
                .named
                .get("message")
                .copied()
                .or_else(|| args.positional.first().copied())
                .ok_or_else(|| Unsupported::new("missing Write-Error message"))?;
            if !text_shape(self.expr(message)?) {
                return Err(Unsupported::new(
                    "Write-Error message requires supported scalar text conversion",
                ));
            }
        }
        let validation_command = validation_command(command, &name, &self.constants)?;
        let validation_args = bind(&validation_command, spec)?;
        fn environment_path(expr: &Expr) -> bool {
            match expr {
                Expr::Literal(Value::String(path)) => crate::intrinsics::environment::path_name(path).is_some(),
                Expr::Literal(Value::Array(values)) => values.iter().any(|value| matches!(value, Value::String(path) if crate::intrinsics::environment::path_name(path).is_some())),
                Expr::Array(values) => values.iter().any(environment_path),
                _ => false,
            }
        }
        let provider_args = if validation_args
            .named
            .get("literalpath")
            .or_else(|| validation_args.named.get("path"))
            .copied()
            .or_else(|| validation_args.positional.first().copied())
            .is_some_and(environment_path)
        {
            Some(proof_arguments(&validation_command, &self.constants)?)
        } else {
            None
        };
        if let Some(provider_args) = provider_args.filter(crate::intrinsics::environment::handles) {
            if piped || self.current.is_some() {
                return Err(Unsupported::new(
                    "environment provider pipeline/callback binding requires pwsh",
                ));
            }
            crate::intrinsics::environment::validate(&name, &provider_args, self.context)
                .map_err(|error| Unsupported::new(error.message))?;
            if matches!(name.as_str(), "get-childitem" | "get-item") && !provider_args.flag("name")
            {
                return Ok(
                    if !self.environment_changed
                        && self.context.environment.keys().all(|name| {
                            name.to_str().is_some_and(|name| {
                                name.bytes().all(|byte| (32..=126).contains(&byte))
                            })
                        })
                    {
                        Shape::EnvironmentProfileRecord
                    } else {
                        Shape::EnvironmentRecord
                    },
                );
            }
            if crate::intrinsics::environment::mutates(&name) {
                self.environment_changed = true;
                self.constants
                    .insert("unknown:environment".into(), Value::Null);
                let keys: Vec<_> = self
                    .constants
                    .keys()
                    .filter(|key| key.starts_with("env:"))
                    .cloned()
                    .collect();
                for key in keys {
                    self.constants.remove(&key);
                    self.constants.insert(format!("unknown:{key}"), Value::Null);
                }
                for variable in self
                    .context
                    .environment
                    .keys()
                    .filter_map(|name| name.to_str())
                {
                    self.constants
                        .insert(format!("unknown:{}", env_key(variable)), Value::Null);
                }
                // A wildcard may change PATH/PATHEXT; never reuse an executable proof.
                self.lookup_changed = true;
                let source = provider_args
                    .get("literalpath")
                    .or_else(|| provider_args.get("path"))
                    .or_else(|| provider_args.positional.first());
                if let Some(Value::String(path)) = source {
                    if let Some(variable) = crate::intrinsics::environment::path_name(path) {
                        let key = env_key(variable);
                        self.constants.insert(format!("unknown:{key}"), Value::Null);
                        if !crate::intrinsics::filesystem::has_provider_wildcards(variable) {
                            let known = if matches!(name.as_str(), "clear-item" | "remove-item") {
                                Some(Value::Null)
                            } else if name == "set-item" {
                                provider_args
                                    .get("value")
                                    .or_else(|| provider_args.positional.get(1))
                                    .map(|value| {
                                        if matches!(value, Value::Null) {
                                            Ok(Value::Null)
                                        } else {
                                            value.text().map(Value::String)
                                        }
                                    })
                                    .transpose()
                                    .map_err(|error| Unsupported::new(error.message))?
                            } else {
                                None
                            };
                            if let Some(known) = known {
                                self.constants.remove(&format!("unknown:{key}"));
                                self.constants.insert(key, known);
                            }
                        }
                    }
                }
                return Ok(if name == "new-item" || provider_args.flag("passthru") {
                    Shape::EnvironmentRecord
                } else {
                    Shape::Scalar
                });
            }
            return Ok(if name == "test-path" {
                Shape::Boolean
            } else {
                Shape::Text
            });
        }
        if crate::intrinsics::environment::spec(&name).is_some() {
            return Err(Unsupported::new(
                "this item command requires an explicit native Env: path",
            ));
        }
        if matches!(
            name.as_str(),
            "get-content" | "set-content" | "add-content" | "out-file"
        ) && validation_args.positional.is_empty()
            && !["path", "literalpath", "filepath"]
                .iter()
                .any(|key| validation_args.named.contains_key(*key))
        {
            return Err(Unsupported::new(
                "an explicit static filesystem source is required",
            ));
        }
        if matches!(name.as_str(), "set-content" | "add-content")
            && !piped
            && !args.named.contains_key("value")
            && args.positional.len() < 2
        {
            return Err(Unsupported::new("missing content value"));
        }
        if name == "write-output"
            && !piped
            && args.positional.is_empty()
            && !args.named.contains_key("inputobject")
        {
            return Err(Unsupported::new("missing InputObject"));
        }
        for key in ["property", "expandproperty"] {
            if let Some(value) = validation_args.named.get(key) {
                if !(literal_properties(value) || calculated && key == "property") {
                    return Err(Unsupported::new(
                        "projection properties must be static literal names",
                    ));
                }
            }
        }
        if !calculated
            && matches!(name.as_str(), "select-object" | "measure-object")
            && validation_args
                .positional
                .first()
                .is_some_and(|value| !literal_properties(value))
        {
            return Err(Unsupported::new(
                "projection properties must be static literal names",
            ));
        }
        for key in ["first", "totalcount"] {
            if let Some(value) = validation_args.named.get(key) {
                if !matches!(value, Expr::Literal(value) if value.as_integer().is_some_and(|value| value >= 0))
                {
                    return Err(Unsupported::new(
                        "count parameters must be static nonnegative integers",
                    ));
                }
            }
        }
        if filesystem_command(&name) {
            self.filesystem(&name, &validation_args)?;
        }
        let mut streamed_names = None;
        if crate::intrinsics::filesystem::spec(&name).is_some() {
            if piped {
                return Err(Unsupported::new(
                    "filesystem pipeline source binding is not implemented",
                ));
            }
            let wildcard_read = matches!(name.as_str(), "get-item" | "test-path")
                && !validation_args.named.contains_key("literalpath")
                && validation_args
                    .named
                    .get("path")
                    .or_else(|| validation_args.positional.first())
                    .is_some_and(|path| {
                        static_string(path).is_none_or(|path| path.contains(['*', '?', '[', ']']))
                    });
            let wildcard_location = name == "set-location"
                && !validation_args.named.contains_key("literalpath")
                && validation_args
                    .named
                    .get("path")
                    .or_else(|| validation_args.positional.first())
                    .is_some_and(|path| {
                        static_string(path)
                            .as_deref()
                            .is_none_or(crate::intrinsics::filesystem::has_provider_wildcards)
                    });
            if wildcard_location && self.current.is_some() {
                return Err(Unsupported::new(
                    "wildcard Set-Location in a callback requires an iteration-aware location plan",
                ));
            }
            if (name == "get-childitem" || wildcard_read || wildcard_location)
                && (self.lookup_changed || self.filesystem_changed)
            {
                return Err(Unsupported::new(
                    "listing after filesystem or lookup mutations requires pwsh preflight",
                ));
            }
            if direct_display && name == "get-childitem" {
                streamed_names = crate::intrinsics::filesystem::validate_stream_source(
                    &validation_command,
                    self.context,
                    false,
                )?;
            }
            if streamed_names.is_none() {
                crate::intrinsics::filesystem::validate(&validation_command, self.context)?;
            }
            if name == "set-location" {
                self.lookup_changed = true;
            }
            if matches!(name.as_str(), "get-item" | "new-item")
                || (name == "get-childitem" && !args.literal_flag("name"))
            {
                let bytes =
                    command_proof_cost(&validation_command, &self.constants).ok_or_else(|| {
                        Unsupported::new("filesystem display source proof budget exceeded")
                    })?;
                self.proof_copy_bytes = self
                    .proof_copy_bytes
                    .checked_add(bytes)
                    .filter(|bytes| *bytes <= MAX_PROOF_POOL)
                    .ok_or_else(|| {
                        Unsupported::new("filesystem display source snapshot budget exceeded")
                    })?;
                self.filesystem_sources
                    .push((validation_command.clone(), streamed_names.is_some()));
                self.filesystem_display_uncertain |= self.lookup_changed;
            }
        }
        if crate::intrinsics::content::spec(&name).is_some() {
            crate::intrinsics::content::validate(&validation_command, self.context)?;
        }
        if matches!(
            name.as_str(),
            "new-item"
                | "copy-item"
                | "move-item"
                | "rename-item"
                | "remove-item"
                | "set-content"
                | "add-content"
                | "out-file"
        ) {
            self.filesystem_changed = true;
        }
        if matches!(name.as_str(), "convertto-json" | "convertfrom-json") {
            let source = args
                .named
                .get("inputobject")
                .copied()
                .or_else(|| args.positional.first().copied());
            let runtime_input = if piped {
                proven_input.is_none()
                    && match name.as_str() {
                        "convertfrom-json" => matches!(input, Shape::Scalar | Shape::Text),
                        _ => matches!(
                            input,
                            Shape::JsonData
                                | Shape::Scalar
                                | Shape::Text
                                | Shape::Integer
                                | Shape::Float
                                | Shape::Boolean
                        ),
                    }
            } else if let Some(source) = source {
                constant_expr(source, &self.constants).is_none()
                    && match name.as_str() {
                        "convertfrom-json" => {
                            matches!(self.expr(source)?, Shape::Scalar | Shape::Text)
                        }
                        _ => matches!(
                            self.expr(source)?,
                            Shape::JsonData
                                | Shape::Scalar
                                | Shape::Text
                                | Shape::Integer
                                | Shape::Float
                                | Shape::Boolean
                        ),
                    }
            } else {
                false
            };
            if runtime_input {
                if piped && source.is_some() {
                    return Err(Unsupported::new(
                        "JSON pipeline and explicit InputObject binding requires pwsh",
                    ));
                }
                let mut probe = Command {
                    name: name.clone(),
                    arguments: Vec::new(),
                };
                for (key, expr) in &args.named {
                    let value = if *key == "inputobject" {
                        Value::String("null".into())
                    } else {
                        constant_expr(expr, &self.constants).ok_or_else(|| {
                            Unsupported::new("runtime JSON options must be proven constants")
                        })?
                    };
                    probe
                        .arguments
                        .push(Argument::Named(key.clone(), Some(Expr::Literal(value))));
                }
                if !args.positional.is_empty() {
                    probe
                        .arguments
                        .push(Argument::Positional(Expr::Literal(Value::String(
                            "null".into(),
                        ))));
                }
                let placeholder = Value::String("null".into());
                crate::intrinsics::json::prove(&probe, piped.then_some(&placeholder))?;
                return Ok(if name == "convertfrom-json" {
                    Shape::JsonData
                } else {
                    Shape::Scalar
                });
            }
            if piped && proven_input.is_none() {
                return Err(Unsupported::new("JSON pipeline data domain is not proven"));
            }
            let values = crate::intrinsics::json::prove(
                &validation_command,
                if piped { proven_input } else { None },
            )?;
            let value = Value::Array(values);
            self.proof_copy_bytes = self
                .proof_copy_bytes
                .checked_add(
                    proof_value_cost(&value, MAX_PROOF_VALUE, 0)
                        .and_then(|bytes| bytes.checked_mul(2))
                        .ok_or_else(|| Unsupported::new("JSON output proof budget exceeded"))?,
                )
                .filter(|bytes| *bytes <= MAX_PROOF_POOL)
                .ok_or_else(|| Unsupported::new("JSON aggregate proof budget exceeded"))?;
            let shape = value_shape(&value);
            return Ok(if name == "convertfrom-json" && shape == Shape::Unknown {
                Shape::JsonData
            } else {
                shape
            });
        }
        if name == "out-file" {
            if piped {
                self.display_in_file(input)?;
            }
            if let Some(value) = args.named.get("inputobject") {
                let shape = self.expr(value)?;
                self.display_in_file(shape)?;
            }
        }
        if matches!(name.as_str(), "set-content" | "add-content") {
            if piped && !scalar_shape(input) {
                return Err(Unsupported::new(
                    "record serialization to text is not implemented",
                ));
            }
            if let Some(value) = args
                .named
                .get(if name == "out-file" {
                    "inputobject"
                } else {
                    "value"
                })
                .copied()
                .or_else(|| {
                    if name == "out-file" {
                        None
                    } else {
                        args.positional.get(1).copied()
                    }
                })
            {
                if self.integer_expr(value) {
                    return Err(Unsupported::new(
                        "content integer serialization is not in the string-only profile",
                    ));
                }
                if !scalar_shape(self.expr(value)?) {
                    return Err(Unsupported::new(
                        "record serialization to text is not implemented",
                    ));
                }
            }
        }
        if name == "select-string" {
            let pattern = validation_args
                .named
                .get("pattern")
                .copied()
                .or_else(|| validation_args.positional.first().copied());
            if !pattern.is_some_and(|expr| {
                constant_expr(expr, &self.constants)
                    .is_some_and(|value| literal_match_patterns(&value))
            }) {
                return Err(Unsupported::new(
                    "Select-String patterns require static ASCII/CJK tokens in the qualified grammar",
                ));
            }
            let bound = proof_arguments(command, &self.constants)?;
            let file_input = bound.get("path").is_some()
                || bound.get("literalpath").is_some()
                || bound.positional.len() > usize::from(bound.get("pattern").is_none());
            let values = match proven_input {
                Some(Value::Array(values)) => values.as_slice(),
                Some(value) => std::slice::from_ref(value),
                None if file_input => &[],
                None if input == Shape::Text => &[],
                None => {
                    return Err(Unsupported::new(
                        "Select-String requires a bounded pipeline or file input proof",
                    ))
                }
            };
            if !file_input && proven_input.is_some() {
                let result = crate::intrinsics::execute(
                    "select-string",
                    &bound,
                    values,
                    &mut self.context.clone(),
                )
                .map_err(|error| Unsupported::new(error.message))?;
                if !result.errors.is_empty() || !result.error_records.is_empty() {
                    return Err(Unsupported::new(
                        "Select-String source requires diagnostic-free input",
                    ));
                }
            }
        }
        if let Some(encoding) = args.named.get("encoding") {
            let encoding = static_string(encoding)
                .ok_or_else(|| Unsupported::new("encoding must be static"))?;
            if !matches!(
                encoding.to_ascii_lowercase().as_str(),
                "utf8" | "utf8nobom" | "unicode"
            ) {
                return Err(Unsupported::new("unsupported encoding"));
            }
        }
        match name.as_str() {
            "sort-object" | "measure-object"
                if name == "sort-object"
                    || [
                        "sum",
                        "minimum",
                        "maximum",
                        "average",
                        "standarddeviation",
                        "allstats",
                    ]
                    .iter()
                    .any(|key| args.literal_flag(key)) =>
            {
                if proven_input.is_none() && piped {
                    validate_runtime_transform(command, input, self.context, &self.constants)?;
                    return Ok(if name == "sort-object" {
                        input
                    } else {
                        Shape::MeasureRecord
                    });
                }
                let empty = Value::Array(Vec::new());
                let values = prove_transform_command(
                    command,
                    proven_input.or_else(|| (!piped).then_some(&empty)),
                    self.context,
                    &self.constants,
                )?;
                Ok(if name == "sort-object" {
                    input
                } else {
                    value_shape(&values)
                })
            }
            "select-object" if calculated => {
                if proven_input.is_none() {
                    let fields = validate_runtime_projection(command, input, &self.constants)?;
                    return self.projection_shape(fields);
                }
                let values =
                    prove_transform_command(command, proven_input, self.context, &self.constants)?;
                Ok(value_shape(&values))
            }
            "where-object" | "foreach-object" => {
                let block = args
                    .named
                    .get(if name == "where-object" {
                        "filterscript"
                    } else {
                        "process"
                    })
                    .copied()
                    .or_else(|| args.positional.first().copied());
                let result = if let Some(Expr::Block(script)) = block {
                    if name == "where-object"
                        && (args
                            .named
                            .keys()
                            .any(|name| name != "filterscript" && name != "inputobject")
                            || !args.switches.is_empty()
                            || args.positional.len()
                                > usize::from(!args.named.contains_key("filterscript")))
                    {
                        return Err(Unsupported::new(
                            "FilterScript cannot be combined with property operators",
                        ));
                    }
                    self.validate_callback(script, input, proven_input)?
                } else if name == "where-object" {
                    self.validate_property_filter(&args, input, proven_input)?;
                    Shape::Scalar
                } else {
                    return Err(Unsupported::new(
                        "pipeline callback must be a literal script block",
                    ));
                };
                Ok(if name == "where-object" {
                    input
                } else {
                    result
                })
            }
            "select-object" if args.named.contains_key("expandproperty") => {
                if args.named.contains_key("property") || !args.positional.is_empty() {
                    return Err(Unsupported::new(
                        "combined Select-Object projections are not implemented",
                    ));
                }
                let property = static_string(args.named["expandproperty"])
                    .ok_or_else(|| Unsupported::new("projection property must be static"))?;
                if property.is_empty() || property.contains(['*', '?', '[']) {
                    return Err(Unsupported::new("unsupported projection property"));
                }
                if input == Shape::JsonData {
                    if !crate::intrinsics::json::supports_runtime_member(&property)
                        || (property.eq_ignore_ascii_case("datetime")
                            && !crate::formatter::supports_profile(&self.context.rendering))
                    {
                        return Err(Unsupported::new(
                            "runtime JSON projection requires unsupported CLR adaptation",
                        ));
                    }
                    return Ok(Shape::JsonData);
                }
                if let Some(value) = proven_input
                    .and_then(|input| constant_pipeline_stage(command, input, &self.constants))
                {
                    return Ok(value_shape(&value));
                }
                if let Some(shape) = self.projected_property(input, &property) {
                    return Ok(shape);
                }
                if !proven_property(input, proven_input, &property) {
                    return Err(Unsupported::new(
                        "expanded property is not an implemented data field",
                    ));
                }
                Ok(runtime_property(input, &property).unwrap_or(Shape::Scalar))
            }
            "select-object" => {
                let property = validation_args
                    .named
                    .get("property")
                    .copied()
                    .or_else(|| validation_args.positional.first().copied());
                if let Some(property) = property {
                    let properties = constant_expr(property, &self.constants)
                        .ok_or_else(|| Unsupported::new("projection properties must be static"))?;
                    let properties = match properties {
                        Value::Array(values) => values,
                        value => vec![value],
                    };
                    let mut seen_properties: Vec<String> = Vec::new();
                    for property in properties {
                        let Value::String(property) = property else {
                            return Err(Unsupported::new("projection property must be a name"));
                        };
                        if seen_properties
                            .iter()
                            .any(|old| property_name_eq(old, &property))
                        {
                            return Err(Unsupported::new(
                                "case-colliding projection properties require pwsh diagnostics",
                            ));
                        }
                        seen_properties.push(property.clone());
                        if input == Shape::JsonData
                            && crate::intrinsics::json::supports_runtime_member(&property)
                            && (!property.eq_ignore_ascii_case("datetime")
                                || crate::formatter::supports_profile(&self.context.rendering))
                        {
                            continue;
                        }
                        if self.projected_property(input, &property).is_none()
                            && !proven_property(input, proven_input, &property)
                        {
                            return Err(Unsupported::new(
                                "projected property is not an implemented data field",
                            ));
                        }
                    }
                    if matches!(input, Shape::ProjectedScalars(_)) {
                        let fields = seen_properties
                            .into_iter()
                            .map(|name| {
                                let shape =
                                    self.projected_property(input, &name).ok_or_else(|| {
                                        Unsupported::new("projection field schema is not proven")
                                    })?;
                                Ok((name.to_ascii_lowercase(), shape))
                            })
                            .collect::<Result<BTreeMap<_, _>, Unsupported>>()?;
                        self.projection_shape(fields)
                    } else if input == Shape::JsonData {
                        Ok(Shape::JsonData)
                    } else if properties_are_strings(property, input, proven_input, &self.constants)
                    {
                        let mask = selected_property_mask(property, &self.constants);
                        Ok(Shape::SelectedStrings(mask))
                    } else {
                        Ok(Shape::SelectedRecord)
                    }
                } else {
                    Ok(input)
                }
            }
            "get-item" | "new-item" => Ok(Shape::FileRecord),
            "get-content" => Ok(Shape::Text),
            "get-location" => Ok(Shape::PathRecord),
            "measure-object" => Ok(Shape::MeasureRecord),
            "get-childitem" => Ok(if args.literal_flag("name") {
                Shape::Text
            } else if let Some(ascii) = streamed_names {
                if ascii {
                    Shape::ProfileRecord
                } else {
                    Shape::FileRecord
                }
            } else if crate::intrinsics::filesystem::names_are_ascii(
                &validation_command,
                self.context,
            )? {
                Shape::ProfileRecord
            } else {
                Shape::FileRecord
            }),
            "resolve-path" => Ok(if args.literal_flag("relative") {
                Shape::Text
            } else {
                Shape::PathRecord
            }),
            "select-string" => Ok(if args.literal_flag("quiet") || args.literal_flag("raw") {
                Shape::Scalar
            } else {
                Shape::MatchRecord
            }),
            "sort-object" => Ok(input),
            "write-output" => {
                let mut shape = if piped { Some(input) } else { None };
                for expr in args.positional.iter().chain(args.named.get("inputobject")) {
                    let next = self.expr(expr)?;
                    shape = Some(shape.map_or(next, |old| combine(old, next)));
                }
                Ok(shape.unwrap_or(Shape::Scalar))
            }
            "copy-item" | "move-item" | "rename-item" if args.literal_flag("passthru") => {
                Ok(Shape::Record)
            }
            _ => Ok(Shape::Scalar),
        }
    }

    fn filesystem(&self, name: &str, args: &Arguments<'_>) -> Result<(), Unsupported> {
        // Read-only filesystem commands prove literal/leaf-pattern forms and
        // bounded recursive enumeration in the shared filesystem preflight.
        if matches!(
            name,
            "get-childitem" | "get-item" | "test-path" | "set-location"
        ) {
            return Ok(());
        }
        for (parameter, value) in &args.named {
            if matches!(
                parameter.as_str(),
                "path" | "literalpath" | "destination" | "newname" | "filepath"
            ) {
                validate_paths(value, name == "remove-item")?;
            }
        }
        // Content setters' second positional argument is data, not a path.
        let paths = match name {
            "set-content" | "add-content" | "new-item" | "rename-item" => {
                args.positional.len().min(1)
            }
            "select-string" => {
                if let Some(path) = args.positional.get(1) {
                    validate_paths(path, false)?;
                }
                0
            }
            _ => args.positional.len(),
        };
        for value in args.positional.iter().take(paths) {
            validate_paths(value, name == "remove-item")?;
        }
        Ok(())
    }
}

fn value_shape(value: &Value) -> Shape {
    match value {
        Value::DateTime(_) => Shape::JsonData,
        Value::Float(_) => Shape::Float,
        Value::ErrorRecord(_) => Shape::ErrorRecord,
        Value::Object(object)
            if matches!(object.display, Some(ObjectDisplay::Json { .. }))
                && !crate::formatter::supports_value(value) =>
        {
            Shape::Unknown
        }
        Value::Object(object) => match object.kind {
            ObjectKind::Api(kind) => Shape::Api(kind),
            ObjectKind::Environment => Shape::EnvironmentRecord,
            ObjectKind::FileSystem => Shape::FileRecord,
            ObjectKind::PathInfo => Shape::PathRecord,
            ObjectKind::Selected
                if object
                    .fields
                    .values()
                    .all(|value| matches!(value, Value::String(_))) =>
            {
                Shape::SelectedStrings(
                    object
                        .fields
                        .keys()
                        .fold(0, |mask, name| mask | selected_field(name)),
                )
            }
            ObjectKind::Selected => Shape::SelectedRecord,
            ObjectKind::Measure => Shape::MeasureRecord,
            ObjectKind::Match => Shape::MatchRecord,
            ObjectKind::RegexCaptures => Shape::Unknown,
            ObjectKind::OrderedHashtable => Shape::FlatRecord,
        },
        Value::Record(fields) => {
            if fields
                .values()
                .any(|value| matches!(value_shape(value), Shape::Block | Shape::Unknown))
            {
                Shape::Unknown
            } else if fields
                .values()
                .all(|value| value_shape(value) == Shape::Scalar)
            {
                Shape::FlatRecord
            } else {
                Shape::Record
            }
        }
        Value::Block(_) => Shape::Block,
        Value::Array(values) => values
            .iter()
            .map(value_shape)
            .reduce(combine)
            .unwrap_or(Shape::Scalar),
        _ => Shape::Scalar,
    }
}

fn env_key(name: &str) -> String {
    format!(
        "env:{}",
        if cfg!(windows) {
            name.to_ascii_lowercase()
        } else {
            name.into()
        }
    )
}

fn record_property(shape: Shape, name: &str) -> bool {
    if let Shape::Api(kind) = shape {
        return crate::native_api::property_type(kind, name).is_ok();
    }
    let name = name.to_ascii_lowercase();
    if matches!(name.as_str(), "count" | "length")
        && matches!(
            shape,
            Shape::FlatRecord
                | Shape::ProfileRecord
                | Shape::FileRecord
                | Shape::PathRecord
                | Shape::MeasureRecord
                | Shape::MatchRecord
                | Shape::SelectedRecord
                | Shape::SelectedStrings(_)
                | Shape::EnvironmentRecord
                | Shape::EnvironmentProfileRecord
        )
    {
        return true;
    }
    if matches!(shape, Shape::SelectedStrings(mask) if mask & selected_field(&name) != 0) {
        return true;
    }
    match shape {
        Shape::Text => name == "length",
        Shape::EnvironmentRecord | Shape::EnvironmentProfileRecord => {
            matches!(name.as_str(), "name" | "key" | "value")
        }
        Shape::FileRecord | Shape::ProfileRecord => matches!(
            name.as_str(),
            "name" | "fullname" | "psiscontainer" | "length"
        ),
        Shape::PathRecord => matches!(name.as_str(), "path" | "providerpath"),
        Shape::MeasureRecord => matches!(
            name.as_str(),
            "count" | "sum" | "average" | "maximum" | "minimum" | "standarddeviation"
        ),
        Shape::MatchRecord => matches!(name.as_str(), "line" | "linenumber" | "path"),
        _ => false,
    }
}

fn proven_property(shape: Shape, input: Option<&Value>, name: &str) -> bool {
    fn constant_property(value: &Value, name: &str) -> bool {
        match value {
            Value::Record(_) | Value::Object(_) => value
                .property(name)
                .is_some_and(|value| value_shape(value) == Shape::Scalar),
            Value::Array(values) => {
                !values.is_empty() && values.iter().all(|value| constant_property(value, name))
            }
            Value::String(_) => name.eq_ignore_ascii_case("length"),
            _ => false,
        }
    }
    record_property(shape, name) || input.is_some_and(|value| constant_property(value, name))
}

fn selected_field(name: &str) -> u8 {
    match name.to_ascii_lowercase().as_str() {
        "name" => 1,
        "fullname" => 2,
        "path" => 4,
        "providerpath" => 8,
        "line" => 16,
        _ => 0,
    }
}

fn property_is_string(shape: Shape, input: Option<&Value>, name: &str) -> bool {
    if let Some(value) = input {
        return match value {
            Value::Array(values) => values
                .iter()
                .all(|value| property_is_string(value_shape(value), Some(value), name)),
            _ => matches!(value.property(name), Some(Value::String(_))),
        };
    }
    match shape {
        Shape::FileRecord | Shape::ProfileRecord => {
            matches!(name.to_ascii_lowercase().as_str(), "name" | "fullname")
        }
        Shape::PathRecord => matches!(name.to_ascii_lowercase().as_str(), "path" | "providerpath"),
        Shape::MatchRecord => matches!(name.to_ascii_lowercase().as_str(), "line" | "path"),
        Shape::SelectedStrings(mask) => mask & selected_field(name) != 0,
        _ => false,
    }
}

fn properties_are_strings(
    expr: &Expr,
    shape: Shape,
    input: Option<&Value>,
    constants: &BTreeMap<String, Value>,
) -> bool {
    match constant_expr(expr, constants) {
        Some(Value::String(name)) => property_is_string(shape, input, &name),
        Some(Value::Array(values)) => values.iter().all(
            |value| matches!(value, Value::String(name) if property_is_string(shape, input, name)),
        ),
        _ => false,
    }
}

fn selected_property_mask(expr: &Expr, constants: &BTreeMap<String, Value>) -> u8 {
    match constant_expr(expr, constants) {
        Some(Value::String(name)) => selected_field(&name),
        Some(Value::Array(values)) => values.iter().fold(0, |mask, value| match value {
            Value::String(name) => mask | selected_field(name),
            _ => mask,
        }),
        _ => 0,
    }
}

fn intrinsic_adapter(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "psobject" | "psbase" | "psadapted" | "psextended" | "pstypenames"
    )
}

fn adapted_property_is_proven(value: &Value, name: &str) -> bool {
    if value.property(name).is_some() {
        return true;
    }
    if intrinsic_adapter(name) {
        return false;
    }
    match value {
        Value::Record(_) => !matches!(
            name.to_ascii_lowercase().as_str(),
            "keys"
                | "values"
                | "isreadonly"
                | "isfixedsize"
                | "issynchronized"
                | "syncroot"
                | "item"
                | "comparer"
                | "equalitycomparer"
        ),
        Value::Object(object) if object.kind == ObjectKind::Selected => true,
        Value::Object(object) if object.kind == ObjectKind::OrderedHashtable => matches!(
            name.to_ascii_lowercase().as_str(),
            "count" | "keys" | "values" | "length"
        ),
        Value::Object(_) => record_property(value_shape(value), name),
        Value::String(_) => !name.eq_ignore_ascii_case("chars"),
        Value::Array(_) => matches!(name.to_ascii_lowercase().as_str(), "count" | "length"),
        Value::NoOutput
        | Value::Null
        | Value::Int32(_)
        | Value::Int(_)
        | Value::UInt64(_)
        | Value::Bool(_) => true,
        _ => false,
    }
}

fn constant_assignment(script: &Script, constants: &BTreeMap<String, Value>) -> Option<Value> {
    if let [Statement::Pipeline(pipeline)] = script.statements.as_slice() {
        if let [Stage::Expression(expr)] = pipeline.stages.as_slice() {
            if pipeline.redirections.is_empty() {
                return constant_expr(expr, constants);
            }
        }
        if matches!(pipeline.stages.as_slice(), [Stage::Command(command)]
            if crate::intrinsics::canonical(&command.name) == "write-error")
            && !pipeline.redirections.iter().any(|redirect| {
                redirect.stream == 2 && matches!(redirect.target, RedirectTarget::Stream(1))
            })
        {
            return Some(Value::NoOutput);
        }
    }
    constant_script(script, constants)
}

fn validation_command(
    command: &Command,
    name: &str,
    constants: &BTreeMap<String, Value>,
) -> Result<Command, Unsupported> {
    let mut used = PROOF_NODE_BYTES;
    for argument in &command.arguments {
        let expression = match argument {
            Argument::Positional(expr) | Argument::Named(_, Some(expr)) => Some(expr),
            Argument::Named(_, None) => None,
        };
        let cost = expression
            .and_then(|expr| proof_expr_cost(expr, constants, MAX_PROOF_VALUE, 0))
            .unwrap_or(PROOF_NODE_BYTES);
        used = used
            .checked_add(cost)
            .filter(|used| *used <= MAX_PROOF_POOL)
            .ok_or_else(|| Unsupported::new("command constant proof budget exceeded"))?;
    }
    fn ast(value: Value) -> Expr {
        match value {
            Value::Array(values) => Expr::Array(values.into_iter().map(ast).collect()),
            value => Expr::Literal(value),
        }
    }
    let concrete = |expr: &Expr| {
        constant_expr(expr, constants)
            .map(ast)
            .unwrap_or_else(|| expr.clone())
    };
    Ok(Command {
        name: name.into(),
        arguments: command
            .arguments
            .iter()
            .map(|arg| match arg {
                Argument::Positional(expr) => Argument::Positional(concrete(expr)),
                Argument::Named(name, value) => {
                    Argument::Named(name.clone(), value.as_ref().map(concrete))
                }
            })
            .collect(),
    })
}

fn command_proof_cost(command: &Command, constants: &BTreeMap<String, Value>) -> Option<usize> {
    let mut used = PROOF_NODE_BYTES.checked_add(command.name.len())?;
    for argument in &command.arguments {
        let cost = match argument {
            Argument::Positional(expr) => proof_expr_cost(expr, constants, MAX_PROOF_POOL, 0)?,
            Argument::Named(name, value) => name.len().checked_add(match value {
                Some(expr) => proof_expr_cost(expr, constants, MAX_PROOF_POOL, 0)?,
                None => PROOF_NODE_BYTES,
            })?,
        };
        used = used
            .checked_add(cost)
            .filter(|used| *used <= MAX_PROOF_POOL)?;
    }
    Some(used)
}

fn child_scope_constants(
    mut before: BTreeMap<String, Value>,
    after: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let environment_key = |key: &str| key.starts_with("env:") || key.starts_with("unknown:env:");
    before.retain(|key, _| !environment_key(key));
    before.extend(
        after
            .iter()
            .filter(|(key, _)| environment_key(key))
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    before
}

fn has_calculation(expr: &Expr) -> bool {
    match expr {
        Expr::Hashtable(_) => true,
        Expr::Array(values) => values.iter().any(has_calculation),
        _ => false,
    }
}

fn calculation_blocks<'a>(expr: &'a Expr, blocks: &mut Vec<&'a Script>) -> Result<(), Unsupported> {
    fn pure(expr: &Expr) -> bool {
        match expr {
            Expr::Literal(_) | Expr::Variable(Variable::Local(_)) => true,
            Expr::Member(value, _) | Expr::Unary(_, value) => pure(value),
            Expr::Index(left, right) | Expr::Binary(left, _, right) => {
                !expr_has_regex(expr) && pure(left) && pure(right)
            }
            Expr::Array(values) => values.iter().all(pure),
            Expr::Interpolated(parts) => parts.iter().all(|part| match part {
                StringPart::Text(_) => true,
                StringPart::Expression(expr) => pure(expr),
            }),
            _ => false,
        }
    }
    match expr {
        Expr::Array(values) => {
            for value in values {
                calculation_blocks(value, blocks)?;
            }
        }
        Expr::Hashtable(fields) => {
            for (key, value) in fields {
                if matches!(key.to_ascii_lowercase().as_str(), "e" | "expression") {
                    let Expr::Block(script) = value else {
                        return Err(Unsupported::new(
                            "calculated Expression must be a literal block",
                        ));
                    };
                    if !matches!(script.statements.as_slice(), [Statement::Pipeline(pipeline)]
                        if pipeline.redirections.is_empty()
                            && matches!(pipeline.stages.as_slice(), [Stage::Expression(expr)] if pure(expr)))
                    {
                        return Err(Unsupported::new(
                            "calculated properties require one pure expression",
                        ));
                    }
                    blocks.push(script);
                }
            }
        }
        Expr::Literal(Value::String(_)) => {}
        _ => {
            return Err(Unsupported::new(
                "calculated projections require literal property specifications",
            ))
        }
    }
    Ok(())
}

fn proof_argument(expr: &Expr, constants: &BTreeMap<String, Value>) -> Option<Value> {
    match expr {
        Expr::Block(script) => Some(Value::Block(script.clone())),
        Expr::Array(values) => values
            .iter()
            .map(|expr| proof_argument(expr, constants))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        Expr::Hashtable(fields) => fields
            .iter()
            .map(|(key, value)| Some((key.clone(), proof_argument(value, constants)?)))
            .collect::<Option<BTreeMap<_, _>>>()
            .map(Value::Record),
        expr => constant_expr(expr, constants),
    }
}

fn proof_arguments(
    command: &Command,
    constants: &BTreeMap<String, Value>,
) -> Result<BoundArgs, Unsupported> {
    let name = crate::intrinsics::canonical(&command.name);
    let spec = crate::eval::spec(&name)
        .or_else(|| crate::intrinsics::spec(&name))
        .ok_or_else(|| Unsupported::new("unknown proof command"))?;
    let args = bind(command, spec)?;
    let mut bound = BoundArgs::default();
    for expr in args.positional {
        bound.positional.push(
            proof_argument(expr, constants).ok_or_else(|| {
                Unsupported::new("command arguments require a bounded value proof")
            })?,
        );
    }
    for (name, expr) in args.named {
        bound.named.insert(
            name,
            proof_argument(expr, constants).ok_or_else(|| {
                Unsupported::new("command arguments require a bounded value proof")
            })?,
        );
    }
    for name in args.switches {
        bound.named.insert(name, Value::Bool(true));
    }
    Ok(bound)
}

fn prove_transform_command(
    command: &Command,
    input: Option<&Value>,
    context: &Context,
    constants: &BTreeMap<String, Value>,
) -> Result<Value, Unsupported> {
    let args = proof_arguments(command, constants)?;
    let explicit_input = args
        .get("inputobject")
        .map(|value| Value::Array(vec![value.clone()]));
    let input = explicit_input.as_ref().or(input);
    let input =
        input.ok_or_else(|| Unsupported::new("transform requires a bounded input-domain proof"))?;
    proof_value_cost(input, MAX_PROOF_VALUE, 0)
        .ok_or_else(|| Unsupported::new("transform proof value budget exceeded"))?;
    let values = match input {
        Value::Array(values) => values.as_slice(),
        Value::NoOutput => &[],
        value => std::slice::from_ref(value),
    };
    let name = crate::intrinsics::canonical(&command.name);
    if matches!(name.as_str(), "sort-object" | "measure-object") {
        if let Some(properties) = args.get("property").or_else(|| args.positional.first()) {
            let properties = match properties {
                Value::Array(values) => values.as_slice(),
                value => std::slice::from_ref(value),
            };
            for property in properties {
                let Value::String(property) = property else {
                    return Err(Unsupported::new(
                        "ordering/measurement properties require literal names",
                    ));
                };
                if values
                    .iter()
                    .any(|value| !adapted_property_is_proven(value, property))
                {
                    return Err(Unsupported::new(
                        "ordering/measurement property is outside the closed data model",
                    ));
                }
            }
        }
    }
    crate::eval::prove_transform(&name, &args, values, context, constants)
        .map(Value::Array)
        .map_err(|error| Unsupported::new(error.message))
}

fn validate_runtime_transform(
    command: &Command,
    input: Shape,
    context: &Context,
    constants: &BTreeMap<String, Value>,
) -> Result<(), Unsupported> {
    let name = crate::intrinsics::canonical(&command.name);
    let args = proof_arguments(command, constants)?;
    let defaults = object_kind(input).map(ObjectKind::type_defaults);
    let properties = if name == "sort-object" {
        crate::eval::ordering_properties_for_type(
            &args,
            defaults.unwrap_or_else(|| Value::Null.type_defaults()),
        )
    } else {
        crate::eval::property_names(&args)
    }
    .map_err(|error| Unsupported::new(error.message))?;
    if name == "measure-object" && properties.len() > 1 {
        return Err(Unsupported::new("only one measure property is supported"));
    }
    let kinds = if properties.is_empty()
        && name == "sort-object"
        && defaults
            .is_some_and(|defaults| defaults.comparison == DefaultComparison::StringConversion)
    {
        vec![Some(Shape::Text)]
    } else if properties.is_empty() {
        vec![Some(input)]
    } else {
        properties
            .iter()
            .map(|property| runtime_property(input, property))
            .collect()
    };
    for kind in kinds {
        match (name.as_str(), kind) {
            ("sort-object", Some(Shape::Text)) => {
                crate::intrinsics::filesystem::ordering_keys(&[], context)
                    .map_err(|error| Unsupported::new(error.message))?;
            }
            ("sort-object", Some(Shape::Integer | Shape::Float | Shape::Boolean)) => {}
            ("measure-object", Some(Shape::Integer | Shape::Float | Shape::Boolean)) => {}
            _ => return Err(Unsupported::new("runtime transform requires closed homogeneous scalar fields; coercion needs a value proof")),
        }
    }
    Ok(())
}

fn runtime_property(input: Shape, name: &str) -> Option<Shape> {
    if let Shape::Api(kind) = input {
        return crate::native_api::property_type(kind, name)
            .ok()
            .map(api_shape);
    }
    let name = name.to_ascii_lowercase();
    match (input, name.as_str()) {
        (Shape::EnvironmentRecord | Shape::EnvironmentProfileRecord, "name" | "key" | "value") => {
            Some(Shape::Text)
        }
        (Shape::FileRecord | Shape::ProfileRecord, "name" | "fullname")
        | (Shape::PathRecord, "path" | "providerpath")
        | (Shape::MatchRecord, "line" | "path") => Some(Shape::Text),
        (Shape::FileRecord | Shape::ProfileRecord | Shape::Text, "length")
        | (Shape::MeasureRecord, "count")
        | (Shape::MatchRecord, "linenumber") => Some(Shape::Integer),
        (Shape::MeasureRecord, "sum" | "average" | "minimum" | "maximum" | "standarddeviation") => {
            Some(Shape::Float)
        }
        (Shape::FileRecord | Shape::ProfileRecord, "psiscontainer") => Some(Shape::Boolean),
        (Shape::SelectedStrings(mask), _) if mask & selected_field(&name) != 0 => Some(Shape::Text),
        _ => None,
    }
}

fn runtime_calculation(
    script: &Script,
    input: Shape,
    constants: &BTreeMap<String, Value>,
) -> Result<Shape, Unsupported> {
    fn kind(expr: &Expr, input: Shape, constants: &BTreeMap<String, Value>) -> Option<Shape> {
        if let Some(value) = constant_expr(expr, constants) {
            return match value {
                Value::String(_) => Some(Shape::Text),
                Value::Int32(_) | Value::Int(_) | Value::UInt64(_) => Some(Shape::Integer),
                Value::Float(_) => Some(Shape::Float),
                Value::Bool(_) => Some(Shape::Boolean),
                Value::Null | Value::NoOutput => Some(Shape::Scalar),
                _ => None,
            };
        }
        match expr {
            Expr::Variable(Variable::Local(name)) if name == "_" || name == "psitem" => Some(input),
            Expr::Member(value, name) => runtime_property(kind(value, input, constants)?, name),
            Expr::Unary(UnaryOp::Not, value) => {
                kind(value, input, constants)?;
                Some(Shape::Boolean)
            }
            Expr::Unary(UnaryOp::Negate, value)
                if kind(value, input, constants)? == Shape::Integer =>
            {
                Some(Shape::Integer)
            }
            Expr::Binary(left, op @ (BinaryOp::Add | BinaryOp::Subtract), right) => {
                match (
                    kind(left, input, constants)?,
                    kind(right, input, constants)?,
                ) {
                    (Shape::Integer, Shape::Integer) => Some(Shape::Integer),
                    (Shape::Integer | Shape::Float, Shape::Float)
                    | (Shape::Float, Shape::Integer) => Some(Shape::Float),
                    (Shape::Text, right) if *op == BinaryOp::Add && scalar_shape(right) => {
                        Some(Shape::Text)
                    }
                    _ => None,
                }
            }
            Expr::Interpolated(parts)
                if parts.iter().all(|part| match part {
                    StringPart::Text(_) => true,
                    StringPart::Expression(value) => {
                        kind(value, input, constants).is_some_and(scalar_shape)
                    }
                }) =>
            {
                Some(Shape::Text)
            }
            _ => None,
        }
    }
    let [Statement::Pipeline(pipeline)] = script.statements.as_slice() else {
        return Err(Unsupported::new(
            "runtime calculation requires one pure expression",
        ));
    };
    let [Stage::Expression(expression)] = pipeline.stages.as_slice() else {
        return Err(Unsupported::new(
            "runtime calculation requires one pure expression",
        ));
    };
    kind(expression, input, constants).filter(|shape| scalar_shape(*shape))
        .ok_or_else(|| Unsupported::new("calculation requires closed scalar types; value-sensitive operations need a value proof"))
}

fn validate_runtime_projection(
    command: &Command,
    input: Shape,
    constants: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Shape>, Unsupported> {
    let args = proof_arguments(command, constants)?;
    if args.get("expandproperty").is_some() {
        return Err(Unsupported::new(
            "combined calculated and expanded projections are unsupported",
        ));
    }
    let mut fields = BTreeMap::new();
    for (name, script) in
        crate::eval::selection_properties(&args).map_err(|error| Unsupported::new(error.message))?
    {
        let shape = if let Some(script) = script {
            runtime_calculation(&script, input, constants)?
        } else {
            runtime_property(input, &name)
                .ok_or_else(|| Unsupported::new("projection requires a closed scalar data field"))?
        };
        fields.insert(name.to_ascii_lowercase(), shape);
    }
    Ok(fields)
}

fn literal_match_patterns(value: &Value) -> bool {
    match value {
        Value::String(text) => crate::intrinsics::content::match_text_profile(text),
        Value::Array(values) => !values.is_empty() && values.iter().all(literal_match_patterns),
        _ => false,
    }
}

fn literal_properties(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(Value::String(name)) => valid_identifier(name),
        Expr::Array(values) => !values.is_empty() && values.iter().all(literal_properties),
        _ => false,
    }
}

fn unsupported_alias(name: &str) -> bool {
    matches!(
        name,
        "asnp"
            | "clc"
            | "clear"
            | "clhy"
            | "cli"
            | "clp"
            | "cls"
            | "clv"
            | "cnsn"
            | "compare"
            | "cpp"
            | "cvpa"
            | "dbp"
            | "diff"
            | "ebp"
            | "epal"
            | "epcsv"
            | "epsn"
            | "erase"
            | "etsn"
            | "exsn"
            | "fc"
            | "fl"
            | "ft"
            | "fw"
            | "gal"
            | "gbp"
            | "gcb"
            | "gcm"
            | "gcs"
            | "gdr"
            | "ghy"
            | "gjb"
            | "gm"
            | "gmo"
            | "gp"
            | "gps"
            | "gpv"
            | "group"
            | "gsn"
            | "gsnp"
            | "gsv"
            | "gu"
            | "gv"
            | "h"
            | "history"
            | "icm"
            | "iex"
            | "ihy"
            | "ii"
            | "ipal"
            | "ipcsv"
            | "ipmo"
            | "ipsn"
            | "irm"
            | "ise"
            | "iwmi"
            | "iwr"
            | "kill"
            | "lp"
            | "man"
            | "md"
            | "mkdir"
            | "more"
            | "mount"
            | "nal"
            | "ndr"
            | "nmo"
            | "nsn"
            | "nv"
            | "oh"
            | "popd"
            | "ps"
            | "pushd"
            | "rbp"
            | "rcjb"
            | "rcsn"
            | "rd"
            | "rdr"
            | "rjb"
            | "rmdir"
            | "rmo"
            | "rni"
            | "rnp"
            | "rp"
            | "rsn"
            | "rsnp"
            | "rujb"
            | "rv"
            | "rvpa"
            | "sajb"
            | "sal"
            | "saps"
            | "sasv"
            | "sbp"
            | "scb"
            | "set"
            | "shcm"
            | "si"
            | "sleep"
            | "sp"
            | "spjb"
            | "spps"
            | "spsv"
            | "start"
            | "stz"
            | "su"
            | "sv"
            | "tee"
            | "trcm"
            | "wjb"
    )
}

pub(crate) fn function_argument_has_effects(value: &Expr) -> bool {
    if matches!(ungroup(value), Expr::Subexpression(Script { statements })
        if matches!(statements.as_slice(), [Statement::Pipeline(Pipeline { stages, redirections })]
            if redirections.is_empty() && matches!(stages.as_slice(), [Stage::Block(_)])))
    {
        return false;
    }
    expr_mutates_bindings(value) || expr_has_regex(value)
}

fn has_loop_control(script: &Script) -> bool {
    script.statements.iter().any(|statement| match statement {
        Statement::Break | Statement::Continue | Statement::Return(_) | Statement::Exit(_) => true,
        Statement::If {
            branches,
            otherwise,
        } => branches.iter().any(|(_, body)| has_loop_control(body)) || has_loop_control(otherwise),
        Statement::Foreach { body, .. } | Statement::Loop { body, .. } => has_loop_control(body),
        _ => false,
    })
}

fn loop_writes(
    script: &Script,
    writes: &mut BTreeSet<String>,
    child: bool,
) -> Result<(), Unsupported> {
    fn expr(value: &Expr, writes: &mut BTreeSet<String>, child: bool) -> Result<(), Unsupported> {
        match value {
            Expr::Array(values) => {
                for value in values {
                    expr(value, writes, child)?;
                }
            }
            Expr::Hashtable(values) => {
                for (_, value) in values {
                    expr(value, writes, child)?;
                }
            }
            Expr::Member(value, _) | Expr::Unary(_, value) => expr(value, writes, child)?,
            Expr::Index(left, right) | Expr::Binary(left, _, right) => {
                expr(left, writes, child)?;
                expr(right, writes, child)?;
            }
            Expr::Interpolated(parts) => {
                for part in parts {
                    if let StringPart::Expression(value) = part {
                        expr(value, writes, child)?;
                    }
                }
            }
            Expr::Block(script) | Expr::Subexpression(script) | Expr::Collect(script) => {
                loop_writes(script, writes, child)?
            }
            _ => {}
        }
        Ok(())
    }
    fn pipeline(
        value: &Pipeline,
        writes: &mut BTreeSet<String>,
        child: bool,
    ) -> Result<(), Unsupported> {
        for stage in &value.stages {
            match stage {
                Stage::Invoke { .. } => {
                    return Err(Unsupported::new("unlowered command invocation"))
                }
                Stage::Expression(value) => expr(value, writes, child)?,
                Stage::Block(script) | Stage::ScriptFile { body: script, .. } => {
                    loop_writes(script, writes, true)?
                }
                Stage::Command(command) => {
                    for argument in &command.arguments {
                        if let Argument::Positional(value) | Argument::Named(_, Some(value)) =
                            argument
                        {
                            expr(value, writes, child)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
    for statement in &script.statements {
        match statement {
            Statement::Assignment { target, value, .. } => {
                match target {
                    Variable::Env(_) => {
                        return Err(Unsupported::new(
                            "loop environment mutation requires invariant environment proofs",
                        ))
                    }
                    Variable::Local(name) if !child => {
                        writes.insert(name.clone());
                    }
                    _ => {}
                }
                loop_writes(value, writes, child)?;
            }
            Statement::Pipeline(value) => pipeline(value, writes, child)?,
            Statement::If {
                branches,
                otherwise,
            } => {
                for (condition, body) in branches {
                    expr(condition, writes, child)?;
                    loop_writes(body, writes, child)?;
                }
                loop_writes(otherwise, writes, child)?;
            }
            Statement::Foreach {
                variable,
                iterable,
                body,
            } => {
                if !child {
                    writes.insert(variable.clone());
                }
                expr(iterable, writes, child)?;
                loop_writes(body, writes, child)?;
            }
            Statement::Loop {
                initial,
                condition,
                body,
                repeat,
                ..
            } => {
                loop_writes(initial, writes, child)?;
                expr(condition, writes, child)?;
                loop_writes(body, writes, child)?;
                loop_writes(repeat, writes, child)?;
            }
            Statement::Return(Some(value)) => pipeline(value, writes, child)?,
            Statement::Exit(Some(value)) => expr(value, writes, child)?,
            _ => {}
        }
    }
    Ok(())
}

fn script_mutates_bindings(script: &Script) -> bool {
    fn expr(value: &Expr) -> bool {
        expr_mutates_bindings(value)
    }
    fn pipeline(pipeline: &Pipeline) -> bool {
        pipeline.stages.iter().any(|stage| match stage {
            Stage::Invoke { .. } => true,
            Stage::Expression(value) => expr(value),
            Stage::Block(script) | Stage::ScriptFile { body: script, .. } => {
                loop_writes(script, &mut BTreeSet::new(), true).is_err()
            }
            Stage::Command(command) => command.arguments.iter().any(|arg| match arg {
                Argument::Positional(value) | Argument::Named(_, Some(value)) => expr(value),
                _ => false,
            }),
        }) || pipeline
            .redirections
            .iter()
            .any(|redirect| matches!(&redirect.target, RedirectTarget::File(value) if expr(value)))
    }
    script.statements.iter().any(|statement| match statement {
        Statement::Assignment { .. }
        | Statement::SetMember { .. }
        | Statement::Foreach { .. }
        | Statement::Loop { .. }
        | Statement::Function { .. } => true,
        Statement::Break | Statement::Continue => false,
        Statement::Pipeline(value) => pipeline(value),
        Statement::Return(value) => value.as_ref().is_some_and(|value| pipeline(value)),
        Statement::Exit(value) => value.as_ref().is_some_and(expr),
        Statement::If {
            branches,
            otherwise,
        } => {
            branches
                .iter()
                .any(|(condition, body)| expr(condition) || script_mutates_bindings(body))
                || script_mutates_bindings(otherwise)
        }
    })
}

fn expr_mutates_bindings(value: &Expr) -> bool {
    match value {
        Expr::Call(target, arguments) => {
            matches!(target.as_ref(), Expr::StaticMember(_, name) if name.eq_ignore_ascii_case("Start") || name.eq_ignore_ascii_case("new"))
                || matches!(target.as_ref(), Expr::Member(_, name) if name.eq_ignore_ascii_case("Add") || name.eq_ignore_ascii_case("WaitForExit"))
                || expr_mutates_bindings(target)
                || arguments.iter().any(expr_mutates_bindings)
        }
        Expr::Array(values) => values.iter().any(expr_mutates_bindings),
        Expr::Hashtable(values) => values.iter().any(|(_, value)| expr_mutates_bindings(value)),
        Expr::Member(value, _) | Expr::Unary(_, value) => expr_mutates_bindings(value),
        Expr::Index(value, index) | Expr::Binary(value, _, index) => {
            expr_mutates_bindings(value) || expr_mutates_bindings(index)
        }
        Expr::Interpolated(parts) => parts.iter().any(
            |part| matches!(part, StringPart::Expression(value) if expr_mutates_bindings(value)),
        ),
        Expr::Block(script) | Expr::Subexpression(script) | Expr::Collect(script) => {
            script_mutates_bindings(script)
        }
        _ => false,
    }
}

fn expr_has_regex(value: &Expr) -> bool {
    expr_has_effect(value, false)
}

fn expr_may_warn(value: &Expr) -> bool {
    expr_has_effect(value, true)
}

fn expr_has_effect(value: &Expr, warning: bool) -> bool {
    fn script(value: &Script, warning: bool) -> bool {
        value.statements.iter().any(|statement| match statement {
            Statement::SetMember { target, value } => {
                expr_has_effect(target, warning) || expr_has_effect(value, warning)
            }
            Statement::Function {
                parameters, body, ..
            } => {
                parameters.iter().any(|(_, value)| {
                    value
                        .as_ref()
                        .is_some_and(|value| expr_has_effect(value, warning))
                }) || script(body, warning)
            }
            Statement::Loop {
                initial,
                condition,
                body,
                repeat,
                ..
            } => {
                script(initial, warning)
                    || expr_has_effect(condition, warning)
                    || script(body, warning)
                    || script(repeat, warning)
            }
            Statement::Break | Statement::Continue => false,
            Statement::Pipeline(value) => pipeline(value, warning),
            Statement::Assignment { value, .. } => script(value, warning),
            Statement::If {
                branches,
                otherwise,
            } => {
                branches.iter().any(|(condition, body)| {
                    expr_has_effect(condition, warning) || script(body, warning)
                }) || script(otherwise, warning)
            }
            Statement::Foreach { iterable, body, .. } => {
                expr_has_effect(iterable, warning) || script(body, warning)
            }
            Statement::Return(value) => {
                value.as_ref().is_some_and(|value| pipeline(value, warning))
            }
            Statement::Exit(value) => value
                .as_ref()
                .is_some_and(|value| expr_has_effect(value, warning)),
        })
    }
    fn pipeline(value: &Pipeline, warning: bool) -> bool {
        value.stages.iter().any(|stage| match stage {
            Stage::Invoke { .. } => true,
            Stage::Expression(value) => expr_has_effect(value, warning),
            Stage::Block(value) | Stage::ScriptFile { body: value, .. } => script(value, warning),
            Stage::Command(command) => (warning && crate::intrinsics::canonical(&command.name) == "convertto-json") || command.arguments.iter().any(|argument| match argument {
                Argument::Positional(value) | Argument::Named(_, Some(value)) => expr_has_effect(value, warning),
                _ => false,
            }),
        }) || value.redirections.iter().any(|redirect|
            matches!(&redirect.target, RedirectTarget::File(value) if expr_has_effect(value, warning)))
    }
    match value {
        Expr::Binary(_, operator, _) if !warning && crate::operators::is_regex(*operator) => true,
        Expr::Binary(left, _, right) | Expr::Index(left, right) => {
            expr_has_effect(left, warning) || expr_has_effect(right, warning)
        }
        Expr::Member(value, _) | Expr::Unary(_, value) => expr_has_effect(value, warning),
        Expr::Array(values) => values.iter().any(|value| expr_has_effect(value, warning)),
        Expr::Hashtable(values) => values
            .iter()
            .any(|(_, value)| expr_has_effect(value, warning)),
        Expr::Interpolated(parts) => parts.iter().any(
            |part| matches!(part, StringPart::Expression(value) if expr_has_effect(value, warning)),
        ),
        Expr::Subexpression(value) | Expr::Collect(value) | Expr::Block(value) => {
            script(value, warning)
        }
        _ => false,
    }
}

fn proof_value_cost(value: &Value, limit: usize, depth: usize) -> Option<usize> {
    if depth >= MAX_DEPTH || limit < PROOF_NODE_BYTES {
        return None;
    }
    let mut used = PROOF_NODE_BYTES;
    let mut add = |amount: usize| {
        used = used.checked_add(amount).filter(|used| *used <= limit)?;
        Some(())
    };
    match value {
        Value::String(text) | Value::BigInt(text) => add(text.len())?,
        Value::ErrorRecord(error) => {
            add(error.command.len())?;
            add(error.message.len())?;
        }
        Value::Array(values) => {
            for value in values {
                add(proof_value_cost(value, limit, depth + 1)?)?;
            }
        }
        Value::Record(fields) => {
            for (key, value) in fields {
                add(key.len())?;
                add(proof_value_cost(value, limit, depth + 1)?)?;
            }
        }
        Value::Object(object) => {
            add(object.display.as_ref().map_or(0, ObjectDisplay::heap_bytes))?;
            for (key, value) in &object.fields {
                add(key.len())?;
                add(proof_value_cost(value, limit, depth + 1)?)?;
            }
        }
        Value::Block(_) => return None,
        _ => {}
    }
    Some(used)
}

fn check_proof_pool(constants: &BTreeMap<String, Value>) -> Result<(), Unsupported> {
    proof_pool_cost(constants).map(|_| ())
}

fn proof_pool_cost(constants: &BTreeMap<String, Value>) -> Result<usize, Unsupported> {
    let mut used = 0usize;
    for (name, value) in constants {
        used = used
            .checked_add(name.len())
            .and_then(|used| used.checked_add(PROOF_NODE_BYTES))
            .and_then(|used| {
                proof_value_cost(value, MAX_PROOF_POOL.saturating_sub(used), 0)
                    .and_then(|cost| used.checked_add(cost))
            })
            .filter(|used| *used <= MAX_PROOF_POOL)
            .ok_or_else(|| Unsupported::new("constant pool proof budget exceeded"))?;
    }
    Ok(used)
}

fn clone_constants(
    constants: &BTreeMap<String, Value>,
    copied: &mut usize,
) -> Result<BTreeMap<String, Value>, Unsupported> {
    *copied = copied
        .checked_add(proof_pool_cost(constants)?)
        .filter(|copied| *copied <= MAX_PROOF_POOL)
        .ok_or_else(|| Unsupported::new("constant snapshot proof budget exceeded"))?;
    Ok(constants.clone())
}

fn clone_locals(
    locals: &BTreeMap<String, Shape>,
    copied: &mut usize,
) -> Result<BTreeMap<String, Shape>, Unsupported> {
    let bytes = locals
        .keys()
        .try_fold(0usize, |used, key| {
            used.checked_add(key.len())?.checked_add(PROOF_NODE_BYTES)
        })
        .ok_or_else(|| Unsupported::new("local snapshot proof budget exceeded"))?;
    *copied = copied
        .checked_add(bytes)
        .filter(|copied| *copied <= MAX_PROOF_POOL)
        .ok_or_else(|| Unsupported::new("local snapshot proof budget exceeded"))?;
    Ok(locals.clone())
}

fn proof_script_cost(
    script: &Script,
    constants: &BTreeMap<String, Value>,
    limit: usize,
    depth: usize,
) -> Option<usize> {
    if depth >= MAX_DEPTH {
        return None;
    }
    let mut used = PROOF_NODE_BYTES;
    for statement in &script.statements {
        let Statement::Pipeline(pipeline) = statement else {
            return None;
        };
        if !pipeline.redirections.is_empty() {
            return None;
        }
        for stage in &pipeline.stages {
            let cost = match stage {
                Stage::Expression(expr) => {
                    proof_expr_cost(expr, constants, limit.saturating_sub(used), depth + 1)?
                }
                Stage::Command(command)
                    if matches!(
                        crate::intrinsics::canonical(&command.name).as_str(),
                        "convertto-json" | "convertfrom-json"
                    ) =>
                {
                    command_proof_cost(command, constants)?
                }
                _ => return None,
            };
            used = used.checked_add(cost).filter(|used| *used <= limit)?;
        }
    }
    Some(used)
}

// Prove a conservative retained-size bound before cloning any constant subtree.
fn proof_expr_cost(
    expr: &Expr,
    constants: &BTreeMap<String, Value>,
    limit: usize,
    depth: usize,
) -> Option<usize> {
    if depth >= MAX_DEPTH || limit < PROOF_NODE_BYTES {
        return None;
    }
    let child = |expr: &Expr| proof_expr_cost(expr, constants, limit, depth + 1);
    let mut used = PROOF_NODE_BYTES;
    let mut add = |amount: usize| {
        used = used.checked_add(amount).filter(|used| *used <= limit)?;
        Some(())
    };
    match expr {
        Expr::StaticMember(ty, name) => {
            add(ty.len())?;
            add(name.len())?;
        }
        Expr::Call(target, arguments) => {
            add(child(target)?)?;
            for argument in arguments {
                add(child(argument)?)?;
            }
        }
        Expr::Literal(value) => return proof_value_cost(value, limit, depth + 1),
        Expr::Variable(Variable::Local(name)) => {
            return proof_value_cost(constants.get(name)?, limit, depth + 1)
        }
        Expr::Variable(Variable::Env(name)) => {
            if name.len() > limit {
                return None;
            }
            let key = env_key(name);
            if constants.contains_key(&format!("unknown:{key}"))
                || constants.contains_key("unknown:environment") && !constants.contains_key(&key)
            {
                return None;
            }
            return constants.get(&key).map_or(Some(PROOF_NODE_BYTES), |value| {
                proof_value_cost(value, limit, depth + 1)
            });
        }
        Expr::Array(values) => {
            for value in values {
                add(child(value)?)?;
            }
        }
        Expr::Hashtable(values) => {
            for (key, value) in values {
                add(key.len())?;
                add(child(value)?)?;
            }
        }
        Expr::Member(value, name) => {
            add(child(value)?)?;
            add(name.len())?;
        }
        Expr::Binary(value, operator, pattern) if is_wildcard(*operator) => {
            add(child(value)?.checked_mul(2)?)?;
            add(child(pattern)?)?;
        }
        Expr::Index(value, index) | Expr::Binary(value, _, index) => {
            add(child(value)?)?;
            add(child(index)?)?;
        }
        Expr::Unary(_, value) => add(child(value)?)?,
        Expr::Interpolated(parts) => {
            for part in parts {
                add(match part {
                    StringPart::Text(text) => text.len(),
                    StringPart::Expression(value) => child(value)?,
                })?;
            }
        }
        Expr::Subexpression(script) | Expr::Collect(script) => {
            add(proof_script_cost(script, constants, limit, depth + 1)?)?
        }
        Expr::Block(_) => return None,
    }
    Some(used)
}

fn constant_pipeline_stage(
    command: &Command,
    input: &Value,
    constants: &BTreeMap<String, Value>,
) -> Option<Value> {
    let name = crate::intrinsics::canonical(&command.name);
    if !matches!(
        name.as_str(),
        "where-object" | "foreach-object" | "select-object"
    ) {
        return None;
    }
    let args = bind(command, crate::eval::spec(&name)?).ok()?;
    let Value::Array(rows) = input else {
        return None;
    };
    let mut output = Vec::new();
    let mut used = PROOF_NODE_BYTES;
    let mut append = |value: Value| {
        used = used.checked_add(proof_value_cost(
            &value,
            MAX_PROOF_VALUE.checked_sub(used)?,
            0,
        )?)?;
        output.push(value);
        Some(())
    };
    let argument = |expr: Option<&Expr>| -> Option<Option<Value>> {
        match expr {
            None => Some(None),
            Some(expr) => Some(Some(constant_expr(expr, constants)?)),
        }
    };
    if name == "select-object" {
        let first = argument(args.named.get("first").copied())?;
        let limit = match first {
            None => usize::MAX,
            Some(value) => usize::try_from(value.as_integer()?).ok()?,
        };
        let property = args
            .named
            .get("property")
            .copied()
            .or_else(|| args.positional.first().copied());
        let names = match argument(property)? {
            None => Vec::new(),
            Some(Value::String(name)) => vec![name],
            Some(Value::Array(values)) => values
                .into_iter()
                .map(|value| match value {
                    Value::String(name) => Some(name),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        let expand = match argument(args.named.get("expandproperty").copied())? {
            None => None,
            Some(Value::String(name)) => Some(name),
            _ => return None,
        };
        for row in rows
            .iter()
            .filter(|row| !matches!(row, Value::Null | Value::NoOutput))
            .take(limit)
        {
            if let Some(name) = &expand {
                match crate::eval::adapted_membership_property(row, name).ok()? {
                    Value::Null | Value::NoOutput => {}
                    Value::Array(values) => {
                        for value in values {
                            if !matches!(value, Value::Null | Value::NoOutput) {
                                append(value)?;
                            }
                        }
                    }
                    value => append(value)?,
                }
            } else if names.is_empty() {
                append(row.clone())?;
            } else {
                let mut fields = BTreeMap::new();
                let mut order = Vec::new();
                for name in &names {
                    let resolved = crate::eval::projection_property_name(row, name);
                    fields.insert(
                        resolved.clone(),
                        crate::eval::adapted_membership_property(row, name).ok()?,
                    );
                    order.push(resolved);
                }
                append(Value::Object(
                    NativeObject::new(ObjectKind::Selected, fields).with_display(
                        ObjectDisplay::Selected {
                            property_order: order,
                        },
                    ),
                ))?;
            }
        }
    } else {
        let parameter = if name == "where-object" {
            "filterscript"
        } else {
            "process"
        };
        let Expr::Block(block) = args
            .named
            .get(parameter)
            .copied()
            .or_else(|| args.positional.first().copied())?
        else {
            return None;
        };
        let mut row_constants = constants.clone();
        for row in rows {
            row_constants.insert("_".into(), row.clone());
            row_constants.insert("psitem".into(), row.clone());
            let value = constant_script(block, &row_constants)?;
            if name == "where-object" {
                if crate::eval::truth(&value) {
                    append(row.clone())?;
                }
            } else {
                match value {
                    Value::NoOutput => {}
                    Value::Array(values) => {
                        for value in values {
                            append(value)?;
                        }
                    }
                    value => append(value)?,
                }
            }
        }
    }
    Some(Value::Array(output))
}

fn constant_script(script: &Script, constants: &BTreeMap<String, Value>) -> Option<Value> {
    proof_script_cost(script, constants, MAX_PROOF_VALUE, 0)?;
    let mut values = Vec::new();
    let mut retained = PROOF_NODE_BYTES;
    for statement in &script.statements {
        let Statement::Pipeline(pipeline) = statement else {
            return None;
        };
        if !pipeline.redirections.is_empty() {
            return None;
        }
        let mut rows = None;
        for stage in &pipeline.stages {
            let next = match stage {
                Stage::Expression(expr) if rows.is_none() => {
                    match constant_expr(expr, constants)? {
                        Value::NoOutput => Vec::new(),
                        Value::Array(items) => items,
                        value => vec![value],
                    }
                }
                Stage::Command(command)
                    if matches!(
                        crate::intrinsics::canonical(&command.name).as_str(),
                        "convertto-json" | "convertfrom-json"
                    ) =>
                {
                    let name = crate::intrinsics::canonical(&command.name);
                    let command = validation_command(command, &name, constants).ok()?;
                    crate::intrinsics::json::prove(&command, rows.as_ref()).ok()?
                }
                _ => return None,
            };
            let mut used = PROOF_NODE_BYTES;
            for value in &next {
                used = used.checked_add(proof_value_cost(
                    value,
                    MAX_PROOF_VALUE.checked_sub(used)?,
                    0,
                )?)?;
            }
            rows = Some(Value::Array(next));
        }
        if let Some(Value::Array(items)) = rows {
            for value in &items {
                retained = retained.checked_add(proof_value_cost(
                    value,
                    MAX_PROOF_VALUE.checked_sub(retained)?,
                    0,
                )?)?;
            }
            values.extend(items);
        }
        if values.len() > 100_000 {
            return None;
        }
    }
    Some(match values.len() {
        0 => Value::NoOutput,
        1 => values.remove(0),
        _ => Value::Array(values),
    })
}

fn constant_expr(expr: &Expr, constants: &BTreeMap<String, Value>) -> Option<Value> {
    proof_expr_cost(expr, constants, MAX_PROOF_VALUE, 0)?;
    match expr {
        Expr::Call(target, arguments) => {
            let Expr::StaticMember(ty, name) = target.as_ref() else {
                return None;
            };
            if !ty.eq_ignore_ascii_case("System.Diagnostics.ProcessStartInfo")
                || !name.eq_ignore_ascii_case("new")
            {
                return None;
            }
            let arguments = arguments
                .iter()
                .map(|argument| constant_expr(argument, constants))
                .collect::<Option<Vec<_>>>()?;
            crate::native_api::configuration(&arguments).ok()
        }
        Expr::Literal(value) => Some(value.clone()),
        Expr::Variable(Variable::Local(name)) => constants.get(&name.to_ascii_lowercase()).cloned(),
        Expr::Variable(Variable::Env(name)) => {
            let key = env_key(name);
            if constants.contains_key(&format!("unknown:{key}"))
                || constants.contains_key("unknown:environment") && !constants.contains_key(&key)
            {
                None
            } else {
                Some(constants.get(&key).cloned().unwrap_or(Value::Null))
            }
        }
        Expr::Array(items) => items
            .iter()
            .map(|expr| constant_expr(expr, constants))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        Expr::Hashtable(items) => items
            .iter()
            .map(|(key, expr)| {
                Some((
                    key.clone(),
                    match constant_expr(expr, constants)? {
                        Value::NoOutput => Value::Null,
                        value => value,
                    },
                ))
            })
            .collect::<Option<BTreeMap<_, _>>>()
            .map(Value::Record),
        Expr::Unary(UnaryOp::Negate, value) => match constant_expr(value, constants)? {
            Value::UInt64(value) => Some(Value::Float(-(value as f64))),
            Value::Int32(value) => Some(
                value
                    .checked_neg()
                    .map(Value::Int32)
                    .unwrap_or_else(|| Value::Float(-f64::from(value))),
            ),
            Value::Int(value) => value.checked_neg().map(Value::Int),
            Value::Float(value) if value.is_finite() => Some(Value::Float(-value)),
            _ => None,
        },
        Expr::Binary(left, op @ (BinaryOp::Add | BinaryOp::Subtract), right) => {
            constant_arithmetic(
                constant_expr(left, constants)?,
                *op,
                constant_expr(right, constants)?,
            )
        }
        Expr::Binary(left, operator, right) if is_membership(*operator) => crate::eval::membership(
            &constant_expr(left, constants)?,
            *operator,
            &constant_expr(right, constants)?,
        )
        .ok()
        .map(Value::Bool),
        Expr::Binary(left, operator, right) if is_comparison(*operator) => {
            crate::eval::comparison_operator(
                &constant_expr(left, constants)?,
                *operator,
                &constant_expr(right, constants)?,
            )
            .ok()
        }
        Expr::Binary(left, operator, right) if is_wildcard(*operator) => crate::eval::wildcard(
            &constant_expr(left, constants)?,
            *operator,
            &constant_expr(right, constants)?,
        )
        .ok(),
        Expr::Binary(left, operator, right) if crate::operators::is_regex(*operator) => {
            crate::operators::regex(
                &constant_expr(left, constants)?,
                *operator,
                &constant_expr(right, constants)?,
            )
            .ok()
            .map(|(value, _)| value)
        }
        Expr::Binary(left, operator @ (BinaryOp::Is | BinaryOp::IsNot), right) => {
            crate::operators::type_test(
                &constant_expr(left, constants)?,
                *operator,
                &constant_expr(right, constants)?,
            )
            .ok()
        }
        Expr::Member(value, name) => {
            let value = constant_expr(value, constants)?;
            if let Some(value) = value.property(name) {
                return Some(value.clone());
            }
            if let Some(property) = crate::intrinsics::json::adapted_scalar_property(&value, name) {
                return Some(property);
            }
            if matches!(&value, Value::Object(object) if object.kind == ObjectKind::OrderedHashtable)
            {
                return crate::eval::member(&value, name).ok();
            }
            match (value, name.to_ascii_lowercase().as_str()) {
                (Value::Array(items), "count" | "length") => {
                    Some(Value::Int32(items.len().try_into().ok()?))
                }
                (Value::Record(items), "count") => Some(Value::Int32(items.len().try_into().ok()?)),
                (Value::Record(_), "length") => Some(Value::Int32(1)),
                (Value::String(text), "length") => {
                    Some(Value::Int32(text.encode_utf16().count().try_into().ok()?))
                }
                (Value::Record(_), _) | (Value::Null | Value::NoOutput, _) => Some(Value::Null),
                _ => None,
            }
        }
        Expr::Index(value, index) => {
            let value = constant_expr(value, constants)?;
            let index = constant_expr(index, constants)?;
            if let (Value::Object(object), Value::String(key)) = (&value, &index) {
                if object.kind == ObjectKind::OrderedHashtable {
                    return Some(object.fields.get(key).cloned().unwrap_or(Value::Null));
                }
            }
            if let Value::Record(_) = value {
                return Some(
                    value
                        .property(&index.text().ok()?)
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            let mut index = index.as_integer()?;
            let values = match value {
                Value::Array(values) => values,
                Value::String(text) if text.encode_utf16().count() == text.chars().count() => text
                    .chars()
                    .map(|ch| Value::String(ch.to_string()))
                    .collect(),
                _ => return None,
            };
            if index < 0 {
                index = index.checked_add(values.len().try_into().ok()?)?;
            }
            Some(
                usize::try_from(index)
                    .ok()
                    .and_then(|index| values.get(index))
                    .cloned()
                    .unwrap_or(Value::Null),
            )
        }
        Expr::Subexpression(script) => constant_script(script, constants),
        Expr::Collect(script) => Some(Value::Array(match constant_script(script, constants)? {
            Value::NoOutput => Vec::new(),
            Value::Array(values) => values,
            value => vec![value],
        })),
        Expr::Interpolated(parts) => {
            let mut text = String::new();
            for part in parts {
                let part = match part {
                    StringPart::Text(text) => text.clone(),
                    StringPart::Expression(expr) => constant_expr(expr, constants)?.text().ok()?,
                };
                if part.len() > (16 * 1024 * 1024usize).saturating_sub(text.len()) {
                    return None;
                }
                text.push_str(&part);
            }
            Some(Value::String(text))
        }
        _ => None,
    }
}

fn constant_arithmetic(left: Value, op: BinaryOp, right: Value) -> Option<Value> {
    let left_cost = proof_value_cost(&left, MAX_PROOF_VALUE, 0)?;
    proof_value_cost(&right, MAX_PROOF_VALUE.checked_sub(left_cost)?, 0)?;
    match (left, right) {
        (
            left @ (Value::Int32(_) | Value::Int(_) | Value::UInt64(_) | Value::Float(_)),
            right @ (Value::Int32(_) | Value::Int(_) | Value::UInt64(_) | Value::Float(_)),
        ) => crate::eval::arithmetic(left, op, right).ok(),
        (Value::String(mut left), right) if op == BinaryOp::Add => {
            let right = right.text().ok()?;
            if right.len() > (16 * 1024 * 1024usize).saturating_sub(left.len()) {
                return None;
            }
            left.push_str(&right);
            Some(Value::String(left))
        }
        (Value::Array(mut left), right) if op == BinaryOp::Add => {
            let right = match right {
                Value::Array(values) => values,
                Value::NoOutput => Vec::new(),
                value => vec![value],
            };
            if right.len() > 100_000usize.saturating_sub(left.len()) {
                return None;
            }
            left.extend(right);
            Some(Value::Array(left))
        }
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Comparable {
    Null,
    Int,
    Bool,
    Ascii,
}

fn comparison_kind(
    expr: &Expr,
    constants: &BTreeMap<String, Value>,
    current: Option<Shape>,
) -> Option<Comparable> {
    let expr = ungroup(expr);
    if let Some(value) = constant_expr(expr, constants) {
        return match value {
            Value::Null | Value::NoOutput => Some(Comparable::Null),
            Value::Int32(_) | Value::Int(_) | Value::UInt64(_) => Some(Comparable::Int),
            Value::Bool(_) => Some(Comparable::Bool),
            Value::String(value) if value.is_ascii() => Some(Comparable::Ascii),
            _ => None,
        };
    }
    match expr {
        Expr::Binary(_, operator, _) if is_membership(*operator) => Some(Comparable::Bool),
        Expr::Variable(Variable::Local(name)) if name == "?" => Some(Comparable::Bool),
        Expr::Variable(Variable::Local(name)) if name == "lastexitcode" => Some(Comparable::Int),
        Expr::Member(value, name)
            if matches!(current, Some(Shape::ProfileRecord | Shape::FileRecord))
                && matches!(ungroup(value), Expr::Variable(Variable::Local(name)) if name == "_" || name == "psitem") =>
        {
            match name.to_ascii_lowercase().as_str() {
                "name" if current == Some(Shape::ProfileRecord) => Some(Comparable::Ascii),
                "length" => Some(Comparable::Int),
                "psiscontainer" => Some(Comparable::Bool),
                _ => None,
            }
        }
        _ => None,
    }
}

fn stage_is_effect_free(stage: &Stage, constants: &BTreeMap<String, Value>) -> bool {
    let safe_expr = |expr: &Expr| {
        !expr_has_regex(expr)
            && !expr_may_warn(expr)
            && (matches!(expr, Expr::Variable(_)) || constant_expr(expr, constants).is_some())
    };
    match stage {
        Stage::Expression(expr) => safe_expr(expr),
        Stage::Command(command) => {
            matches!(
                crate::intrinsics::canonical(&command.name).as_str(),
                "get-childitem"
                    | "get-item"
                    | "get-location"
                    | "resolve-path"
                    | "test-path"
                    | "get-content"
                    | "convertfrom-json"
                    | "write-output"
                    | "select-object"
                    | "measure-object"
            ) && command.arguments.iter().all(|arg| match arg {
                Argument::Positional(expr) | Argument::Named(_, Some(expr)) => safe_expr(expr),
                Argument::Named(_, None) => true,
            })
        }
        Stage::Block(_) | Stage::ScriptFile { .. } | Stage::Invoke { .. } => false,
    }
}

fn stage_is_pure_callback(stage: &Stage, constants: &BTreeMap<String, Value>) -> bool {
    fn pure(expression: &Expr) -> bool {
        match expression {
            Expr::Literal(_) | Expr::Variable(_) => true,
            Expr::Array(values) => values.iter().all(pure),
            Expr::Member(value, _) | Expr::Unary(_, value) => pure(value),
            Expr::Index(left, right) | Expr::Binary(left, _, right) => pure(left) && pure(right),
            Expr::Interpolated(parts) => parts.iter().all(|part| match part {
                StringPart::Text(_) => true,
                StringPart::Expression(expression) => pure(expression),
            }),
            _ => false,
        }
    }
    fn stage_pure(stage: &Stage) -> bool {
        match stage {
            Stage::Expression(expression) => !expr_has_regex(expression) && pure(expression),
            Stage::Command(command)
                if crate::intrinsics::canonical(&command.name) == "write-output" =>
            {
                command.arguments.iter().all(|argument| match argument {
                    Argument::Positional(expression) | Argument::Named(_, Some(expression)) => {
                        !expr_has_regex(expression) && pure(expression)
                    }
                    Argument::Named(_, None) => true,
                })
            }
            _ => false,
        }
    }
    matches!(stage, Stage::Command(command)
    if matches!(crate::intrinsics::canonical(&command.name).as_str(), "where-object" | "foreach-object")
    && command.arguments.iter().all(|argument| match argument {
        Argument::Positional(Expr::Block(script)) | Argument::Named(_, Some(Expr::Block(script))) =>
            script.statements.iter().all(|statement| matches!(statement,
                Statement::Pipeline(pipeline) if pipeline.redirections.is_empty()
                    && matches!(pipeline.stages.as_slice(), [stage] if stage_pure(stage)))),
        Argument::Positional(expression) | Argument::Named(_, Some(expression)) =>
            !expr_has_regex(expression) && constant_expr(expression, constants).is_some(),
        Argument::Named(_, None) => true,
    }))
}

fn stage_has_no_diagnostics(stage: &Stage, constants: &BTreeMap<String, Value>) -> bool {
    match stage {
        Stage::Expression(_) => stage_is_effect_free(stage, constants),
        Stage::Command(command)
            if crate::intrinsics::canonical(&command.name) == "write-output" =>
        {
            stage_is_effect_free(stage, constants)
        }
        _ => false,
    }
}

struct Arguments<'a> {
    positional: Vec<&'a Expr>,
    named: BTreeMap<String, &'a Expr>,
    switches: BTreeSet<String>,
}

impl Arguments<'_> {
    fn literal_flag(&self, name: &str) -> bool {
        self.switches.contains(name)
            || matches!(self.named.get(name), Some(Expr::Literal(Value::Bool(true))))
    }
}

fn bind(command: &Command, spec: CommandSpec) -> Result<Arguments<'_>, Unsupported> {
    let mut result = Arguments {
        positional: Vec::new(),
        named: BTreeMap::new(),
        switches: BTreeSet::new(),
    };
    let mut supplied = BTreeSet::new();
    let mut arguments = command.arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument {
            Argument::Positional(expr) => result.positional.push(expr),
            Argument::Named(name, explicit) => {
                let name = name.to_ascii_lowercase();
                let Some((_, kind)) = spec
                    .parameters
                    .iter()
                    .find(|(parameter, _)| parameter.eq_ignore_ascii_case(&name))
                else {
                    return Err(Unsupported::new(format!("unknown parameter -{name}")));
                };
                if !supplied.insert(name.clone()) {
                    return Err(Unsupported::new("duplicate named parameter"));
                }
                match (kind, explicit) {
                    (ParameterKind::Switch, None) => {
                        result.switches.insert(name);
                    }
                    (ParameterKind::Switch, Some(expr)) => {
                        if !matches!(expr, Expr::Literal(Value::Bool(_))) {
                            return Err(Unsupported::new("switch values must be literal booleans"));
                        }
                        result.named.insert(name, expr);
                    }
                    (ParameterKind::Value, Some(expr)) => {
                        result.named.insert(name, expr);
                    }
                    (ParameterKind::Value, None) => {
                        let Some(Argument::Positional(expr)) = arguments.next() else {
                            return Err(Unsupported::new("missing named parameter value"));
                        };
                        result.named.insert(name, expr);
                    }
                }
            }
        }
    }
    if result.positional.len() > spec.max_positionals {
        return Err(Unsupported::new("too many positional arguments"));
    }
    Ok(result)
}

fn validate_binding(name: &str, args: &Arguments<'_>) -> Result<(), Unsupported> {
    if name == "where-object"
        && !args.named.contains_key("filterscript")
        && !matches!(args.positional.first(), Some(Expr::Block(_)))
    {
        return Ok(());
    }
    let slots: &[&[&str]] = match name {
        "set-content" | "add-content" => &[&["path", "literalpath"], &["value"]],
        "select-string" => &[&["pattern"], &["path", "literalpath"]],
        "copy-item" | "move-item" => &[&["path", "literalpath"], &["destination"]],
        "rename-item" => &[&["path", "literalpath"], &["newname"]],
        "join-path" => &[&["path"], &["childpath"]],
        "out-file" => &[&["filepath", "literalpath"]],
        "write-output" | "convertto-json" | "convertfrom-json" => &[&["inputobject"]],
        "where-object" => &[&["filterscript"]],
        "foreach-object" => &[&["process"]],
        "select-object" | "sort-object" | "measure-object" => &[&["property"]],
        "write-error" => &[&["message"]],
        name if filesystem_command(name) => &[&["path", "literalpath"]],
        _ => &[],
    };
    for (index, aliases) in slots.iter().enumerate() {
        let count = aliases
            .iter()
            .filter(|name| args.named.contains_key(**name))
            .count();
        if count > 1 || (count > 0 && args.positional.len() > index) {
            return Err(Unsupported::new(
                "mixed or duplicate positional/named binding is not implemented",
            ));
        }
    }
    if matches!(name, "where-object" | "foreach-object")
        && args.positional.is_empty()
        && !args.named.contains_key(if name == "where-object" {
            "filterscript"
        } else {
            "process"
        })
    {
        return Err(Unsupported::new("missing pipeline script block"));
    }
    if name == "write-error" {
        if let Some(action) = args.named.get("erroraction") {
            if !matches!(
                static_string(action).as_deref(),
                Some(
                    "Continue"
                        | "continue"
                        | "Stop"
                        | "stop"
                        | "SilentlyContinue"
                        | "silentlycontinue"
                        | "Ignore"
                        | "ignore"
                )
            ) {
                return Err(Unsupported::new("unsupported ErrorAction"));
            }
        }
    }
    Ok(())
}

fn static_string(expr: &Expr) -> Option<String> {
    if let Expr::Literal(Value::String(value)) = expr {
        Some(value.clone())
    } else {
        None
    }
}

fn filesystem_command(name: &str) -> bool {
    matches!(
        name,
        "get-childitem"
            | "get-item"
            | "new-item"
            | "copy-item"
            | "move-item"
            | "rename-item"
            | "remove-item"
            | "set-location"
            | "get-location"
            | "resolve-path"
            | "test-path"
            | "get-content"
            | "set-content"
            | "add-content"
            | "select-string"
            | "out-file"
    )
}

fn static_scalar(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Literal(
            value @ (Value::String(_)
            | Value::Int(_)
            | Value::Int32(_)
            | Value::UInt64(_)
            | Value::Bool(_)),
        ) => value.text().ok(),
        Expr::Unary(UnaryOp::Negate, value) => match value.as_ref() {
            Expr::Literal(value) => value
                .as_integer()?
                .checked_neg()
                .map(|value| value.to_string()),
            _ => None,
        },
        _ => None,
    }
}

fn validate_paths(expr: &Expr, allow_env: bool) -> Result<(), Unsupported> {
    match expr {
        Expr::Literal(Value::String(path)) => validate_path(path, allow_env),
        Expr::Array(values) => {
            for value in values {
                validate_paths(value, allow_env)?;
            }
            Ok(())
        }
        _ => Err(Unsupported::new(
            "filesystem sources must be static literal paths",
        )),
    }
}

fn validate_path(path: &str, allow_env: bool) -> Result<(), Unsupported> {
    if allow_env && path.to_ascii_lowercase().starts_with("env:") && valid_identifier(&path[4..]) {
        return Ok(());
    }
    if path.is_empty()
        || path.contains(['*', '?', '[', ']', '\0'])
        || path.starts_with('~')
        || path.starts_with("\\\\")
        || path.starts_with("//")
        || path.contains("::")
    {
        return Err(Unsupported::new("unsupported filesystem source form"));
    }
    if let Some((drive, tail)) = path.split_once(':') {
        if !cfg!(windows)
            || drive.len() != 1
            || !drive.as_bytes()[0].is_ascii_alphabetic()
            || !(tail.starts_with('\\') || tail.starts_with('/'))
            || tail.contains(':')
        {
            return Err(Unsupported::new(
                "custom providers, alternate streams and drive-relative paths are not implemented",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicate_operator_spellings_and_where_flags_share_comparison_grammar() {
        let cases = [
            ("eq", BinaryOp::Eq),
            ("ieq", BinaryOp::Eq),
            ("ne", BinaryOp::Ne),
            ("ine", BinaryOp::Ne),
            ("gt", BinaryOp::Gt),
            ("igt", BinaryOp::Gt),
            ("ge", BinaryOp::Ge),
            ("ige", BinaryOp::Ge),
            ("lt", BinaryOp::Lt),
            ("ilt", BinaryOp::Lt),
            ("le", BinaryOp::Le),
            ("ile", BinaryOp::Le),
            ("ceq", BinaryOp::CEq),
            ("cne", BinaryOp::CNe),
            ("cgt", BinaryOp::CGt),
            ("cge", BinaryOp::CGe),
            ("clt", BinaryOp::CLt),
            ("cle", BinaryOp::CLe),
            ("contains", BinaryOp::Contains),
            ("icontains", BinaryOp::Contains),
            ("notcontains", BinaryOp::NotContains),
            ("inotcontains", BinaryOp::NotContains),
            ("in", BinaryOp::In),
            ("iin", BinaryOp::In),
            ("notin", BinaryOp::NotIn),
            ("inotin", BinaryOp::NotIn),
            ("ccontains", BinaryOp::CContains),
            ("cnotcontains", BinaryOp::CNotContains),
            ("cin", BinaryOp::CIn),
            ("cnotin", BinaryOp::CNotIn),
            ("like", BinaryOp::Like),
            ("ilike", BinaryOp::Like),
            ("notlike", BinaryOp::NotLike),
            ("inotlike", BinaryOp::NotLike),
            ("clike", BinaryOp::CLike),
            ("cnotlike", BinaryOp::CNotLike),
        ];
        for (name, expected) in cases {
            for name in [name.to_owned(), name.to_ascii_uppercase()] {
                let source = format!("'a' -{name} 'b'");
                let script = parse(&source).unwrap();
                let Statement::Pipeline(pipeline) = &script.statements[0] else {
                    panic!()
                };
                assert!(
                    matches!(pipeline.stages.as_slice(),
                    [Stage::Expression(Expr::Binary(_, actual, _))] if *actual == expected),
                    "{source}"
                );
                let script = parse(&format!("Where-Object Tags -{name} 'api'")).unwrap();
                let Statement::Pipeline(pipeline) = &script.statements[0] else {
                    panic!()
                };
                let Stage::Command(command) = &pipeline.stages[0] else {
                    panic!()
                };
                assert!(matches!(&command.arguments[1], Argument::Named(name, None)
                    if Some(name.as_str()) == predicate_parameter(expected)));
            }
        }
        let script = parse("1,2 -contains 1 -and 'src' -like '*src*' -or $false").unwrap();
        let Statement::Pipeline(pipeline) = &script.statements[0] else {
            panic!()
        };
        let Stage::Expression(Expr::Binary(and, BinaryOp::Or, _)) = &pipeline.stages[0] else {
            panic!()
        };
        let Expr::Binary(contains, BinaryOp::And, like) = and.as_ref() else {
            panic!()
        };
        assert!(
            matches!(contains.as_ref(), Expr::Binary(left, BinaryOp::Contains, _) if matches!(left.as_ref(), Expr::Array(_)))
        );
        assert!(matches!(like.as_ref(), Expr::Binary(_, BinaryOp::Like, _)));
    }

    #[test]
    fn known_membership_and_callback_domains_are_admitted_before_execution() {
        let context = Context::current().unwrap();
        for (source, expected) in [
            ("'abc' -contains 'a'", "False"),
            ("'abc' -contains 'abc'", "True"),
        ] {
            let script = parse(source).unwrap();
            validate(&script, &context).unwrap();
            let mut output = CapturedOutput::default();
            crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
            assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
        }
    }

    #[test]
    fn comparisons_keep_filtered_values_and_work_in_expression_contexts() {
        let context = Context::current().unwrap();
        for (source, expected) in [
            ("'A' -ceq 'a'", "False"),
            ("'A' -ieq 'a'", "True"),
            ("'A' -cgt 'a'", "True"),
            ("'a' -clt 'A'", "True"),
            ("@(1,2,3) -lt 3", "1\n2"),
            ("(,1) -eq 1", "1"),
            ("@('A','a','B') -cgt 'a'", "A\nB"),
            ("$x = 1,2,3 -lt 3; $x", "1\n2"),
            ("if ((2 -le 3)) { 'yes' }", "yes"),
            ("foreach ($x in 1,2) { $x -gt 1 }", "False\nTrue"),
            ("1,2 | ForEach-Object { $_ -gt 1 }", "False\nTrue"),
            ("Write-Output (1,2,3 -lt 3)", "1\n2"),
            ("$x=(1,2),3; $x[0].Count", "2"),
        ] {
            let script = parse(source).unwrap();
            validate(&script, &context).unwrap_or_else(|error| panic!("{source}: {error}"));
            let mut output = CapturedOutput::default();
            crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
            assert_eq!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .replace("\r\n", "\n")
                    .trim(),
                expected,
                "{source}"
            );
        }
        let input = "@(@{Value=1};@{Value=3})";
        for filter in [
            "Where-Object -Property Value -LT 3",
            "Where-Object Value -ILT 3",
            "Where-Object -Property Value -CLT:$true -Value 3",
            "Where-Object { $_.Value -lt 3 }",
        ] {
            let source = format!("{input} | {filter} | Select-Object -ExpandProperty Value");
            let script = parse(&source).unwrap();
            validate(&script, &context).unwrap_or_else(|error| panic!("{source}: {error}"));
            let mut output = CapturedOutput::default();
            crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                "1",
                "{source}"
            );
        }
    }
    #[test]
    fn literal_membership_and_callback_properties_are_admitted() {
        let context = Context::current().unwrap();
        for source in [
            "@() -contains $null",
            "(,$null) -contains $null",
            "'x' -notcontains 'xx'",
            "1,2 -contains '02'",
            "'API' -iin 'api','web'",
            "$true -contains 'false'",
            "$a=1,2; $a -ccontains 2",
            "1,2,3 | Where-Object { $_ -gt 1 }",
            "1,2,3 | ForEach-Object { $_ + 2 }",
        ] {
            validate(&parse(source).unwrap(), &context)
                .unwrap_or_else(|error| panic!("{source}: {error}"));
        }
        let records = "@(@{Name='one';Tags=@('api','worker')};@{Name='two';Tags=@('web')})";
        for filter in [
            "Where-Object { $_.Tags -contains 'api' }",
            "Where-Object Tags -Contains 'api'",
            "Where-Object -Property Tags -IContains:$true -Value 'api'",
            "? -FilterScript { $_.Tags -contains 'api' }",
        ] {
            let source = format!("{records} | {filter} | Select-Object -ExpandProperty Name");
            let script = parse(&source).unwrap();
            validate(&script, &context).unwrap_or_else(|error| panic!("{source}: {error}"));
            let mut output = CapturedOutput::default();
            crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                "one",
                "{source}"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn selected_fullname_wildcards_keep_objects_for_all_where_forms() {
        let mut context = Context::current().unwrap();
        context.rendering.supported = true;
        context.rendering.width = 120;
        let script = parse("'abc' -like '*a*'").unwrap();
        validate(&script, &context).unwrap();
        let mut output = CapturedOutput::default();
        crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "True");
        for filter in [
            "Where-Object { $_ -like '*src*' }",
            "Where-Object FullName -Like '*src*'",
            "Where-Object -Property FullName -Like '*src*'",
            "Where-Object -Property FullName -ILike:$true -Value '*src*'",
        ] {
            let source = format!(
                "@{{FullName='src/file.rs'}} | Select-Object -Property FullName | {filter}"
            );
            let script = parse(&source).unwrap();
            validate(&script, &context).unwrap_or_else(|error| panic!("{source}: {error}"));
            let mut output = CapturedOutput::default();
            crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(
                text.contains("FullName") && text.contains("src/file.rs"),
                "{source}: {text}"
            );
        }
    }

    #[test]
    fn unsupported_predicate_domains_reject_the_whole_invocation() {
        let context = Context::current().unwrap();
        for tail in [
            "@{} -contains @{}",
            "@(@(1,2),3) -contains 1",
            "1,2 -contains '2.0'",
            "'é' -contains 'É'",
            "'text' -like '['",
            "'text' -like '[z-a]'",
            "Where-Object -Property Tags -Contains 'x'",
            "'text' -match 't(?=ext)'",
            "1 -is [decimal]",
        ] {
            let source = format!("'prefix'; {tail}");
            assert!(
                validate(&parse(&source).unwrap(), &context).is_err(),
                "{source}"
            );
        }
        assert!(parse("'text' -replace 'x','y'").is_err());
    }

    #[test]
    fn unknown_command_preflight_diagnostic_precedes_source_effects() {
        let mut context = Context::current().unwrap();
        context.set_env("NATIVE_FRONTEND_EFFECT", None);
        let source = "$env:NATIVE_FRONTEND_EFFECT='changed'; 'prefix'; 'input' | select-property -Property FullName";
        let error = crate::plan(source, &context).err().unwrap();
        assert_eq!(
            error.reason,
            "unknown or unsupported command: select-property"
        );
        assert!(context.env("NATIVE_FRONTEND_EFFECT").is_none());
        assert_eq!(
            crate::intrinsics::canonical("select-property"),
            "select-property"
        );
        let missing = context
            .cwd
            .join("native_pwsh_missing_8530d52dcd0341818c59d0ba79da0d3b.exe");
        assert!(!missing.exists());
        let source = format!(
            "'input' | & '{}'",
            missing.to_str().unwrap().replace('\'', "''")
        );
        let error = crate::plan(&source, &context).err().unwrap();
        assert!(
            error.reason.starts_with("unknown or unsupported command:"),
            "{}",
            error.reason
        );
        assert!(!error.reason.contains("external execution requires"));
        context.rendering.supported = true;
        context.rendering.width = 120;
        crate::plan(
            "@{FullName='known'} | Select-Object -Property FullName",
            &context,
        )
        .unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn resolved_native_commands_admit_strings_chains_and_capture() {
        let context = Context::current().unwrap();
        let executable = std::path::PathBuf::from(context.env("SystemRoot").unwrap())
            .join("System32")
            .join("where.exe");
        let native = format!(
            "& '{}' /q missing",
            executable.to_str().unwrap().replace('\'', "''")
        );
        for source in [
            format!("'input' | {native}"),
            format!("{native} | {native}"),
            format!("{native}; {native}; $?; $LASTEXITCODE"),
        ] {
            crate::plan(&source, &context).unwrap();
        }
        if crate::process::pipeline::validate_text_profile().is_ok() {
            for source in [
                format!("{native} | Measure-Object | Select-Object -ExpandProperty Count"),
                format!("$lines={native}; $lines | Select-Object -First 1"),
            ] {
                crate::plan(&source, &context).unwrap();
            }
        }
    }

    #[test]
    fn basic_get_childitem_arguments_are_literal_paths() {
        let cases = [
            ("", None, None),
            (".", None, Some(".")),
            ("-Path .", Some("Path"), Some(".")),
            ("-LiteralPath .", Some("LiteralPath"), Some(".")),
            ("'.'", None, Some(".")),
            ("\".\"", None, Some(".")),
            ("-Path '.'", Some("Path"), Some(".")),
            ("-LiteralPath \".\"", Some("LiteralPath"), Some(".")),
            ("..", None, Some("..")),
            (".github", None, Some(".github")),
            ("-Path .github", Some("Path"), Some(".github")),
            (
                "-LiteralPath .config\\child",
                Some("LiteralPath"),
                Some(".config\\child"),
            ),
            (".Name", None, Some(".Name")),
            ("-Path ..", Some("Path"), Some("..")),
            ("-LiteralPath ..", Some("LiteralPath"), Some("..")),
            ("'..'", None, Some("..")),
            ("..\\relative", None, Some("..\\relative")),
            ("-Path ..\\relative", Some("Path"), Some("..\\relative")),
            (
                "-LiteralPath ..\\relative",
                Some("LiteralPath"),
                Some("..\\relative"),
            ),
            ("child", None, Some("child")),
            (".\\child", None, Some(".\\child")),
            ("child\\nested", None, Some("child\\nested")),
            ("'child folder'", None, Some("child folder")),
            (
                "-LiteralPath \"child folder\"",
                Some("LiteralPath"),
                Some("child folder"),
            ),
        ];
        for name in ["gci", "Get-ChildItem"] {
            for (suffix, parameter, path) in cases {
                let source = format!("{name} {suffix}");
                let script = parse(&source).unwrap_or_else(|error| panic!("{source}: {error}"));
                let [Statement::Pipeline(pipeline)] = script.statements.as_slice() else {
                    panic!("{source}")
                };
                let [Stage::Command(command)] = pipeline.stages.as_slice() else {
                    panic!("{source}")
                };
                assert_eq!(command.name, name, "{source}");
                assert!(pipeline.redirections.is_empty(), "{source}");
                let mut expected = Vec::new();
                if let Some(parameter) = parameter {
                    expected.push(Argument::Named(parameter.into(), None));
                }
                if let Some(path) = path {
                    expected.push(Argument::Positional(Expr::Literal(Value::String(
                        path.into(),
                    ))));
                }
                assert_eq!(command.arguments, expected, "{source}");
            }
        }
    }

    #[test]
    fn bare_dot_arguments_do_not_enable_dot_sourcing_or_change_member_index_syntax() {
        for source in [
            ".",
            ". .\\script.ps1",
            ". 'script.ps1'",
            ". { 'x' }",
            "gci .[0]",
            "gci ...",
            "gci ..Name",
            "gci ..#name",
            "gci .#name",
            "gci .<#comment#>",
        ] {
            assert!(parse(source).is_err(), "{source}");
        }
        let script = parse("$x.Name; $x[0]").unwrap();
        let Statement::Pipeline(member) = &script.statements[0] else {
            panic!()
        };
        assert!(
            matches!(member.stages.as_slice(), [Stage::Expression(Expr::Member(_, name))] if name == "Name")
        );
        let Statement::Pipeline(index) = &script.statements[1] else {
            panic!()
        };
        assert!(matches!(
            index.stages.as_slice(),
            [Stage::Expression(Expr::Index(_, _))]
        ));
        for source in ["1..3", "Write-Output 1..3", ". ..\\script.ps1", ". .."] {
            assert!(parse(source).is_err(), "{source}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn unicode_listing_does_not_claim_ascii_name_comparison_proof() {
        let mut context = Context::current().unwrap();
        assert!(
            crate::formatter::supports_profile(&context.rendering),
            "pinned host rendering profile is unsupported: {:?}",
            context.rendering
        );
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = std::env::temp_dir().join(format!(
            ".frontend-name-proof-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&root).unwrap();
        let fixture = Fixture(root);
        std::fs::write(fixture.0.join("alpha.txt"), b"").unwrap();
        std::fs::write(fixture.0.join("名字.txt"), b"").unwrap();
        context.cwd = fixture.0.clone();
        let command = Command {
            name: "get-childitem".into(),
            arguments: Vec::new(),
        };
        crate::intrinsics::filesystem::validate(&command, &context)
            .unwrap_or_else(|error| panic!("pinned host filesystem capability failed: {error}"));
        assert!(!crate::intrinsics::filesystem::names_are_ascii(&command, &context).unwrap());
        validate(&parse("Get-ChildItem").unwrap(), &context).unwrap();
        let source = "'prefix'; Get-ChildItem | Where-Object { $_.Name -eq 'alpha.txt' } | Select-Object -ExpandProperty Name";
        assert!(validate(&parse(source).unwrap(), &context).is_err());
        std::fs::remove_file(fixture.0.join("名字.txt")).unwrap();
        assert!(crate::intrinsics::filesystem::names_are_ascii(&command, &context).unwrap());
        validate(&parse(source).unwrap(), &context).unwrap();
    }

    #[test]
    fn parses_complete_scripts_and_nested_interpolation() {
        let script = parse("# head\n$x = 1,2; if ($x[0] -eq 1) {\n\"a$($x[0] + 2)b\"\n} else { 'no' }; foreach ($n in @(1;2)) { $n }").unwrap();
        assert_eq!(script.statements.len(), 3);
        assert!(matches!(script.statements[1], Statement::If { .. }));
        assert!(matches!(script.statements[2], Statement::Foreach { .. }));
    }

    #[test]
    fn parses_quoting_comments_and_redirections() {
        let script =
            parse("<# a <# nested #> comment #>\nWrite-Output 'it''s' \"a`\"b\" > 'out.txt' 2>&1")
                .unwrap();
        let Statement::Pipeline(pipeline) = &script.statements[0] else {
            panic!()
        };
        assert_eq!(pipeline.redirections.len(), 2);
        let Stage::Command(command) = &pipeline.stages[0] else {
            panic!()
        };
        assert_eq!(
            command.arguments[0],
            Argument::Positional(Expr::Literal(Value::String("it's".into())))
        );
        assert_eq!(
            command.arguments[1],
            Argument::Positional(Expr::Literal(Value::String("a\"b".into())))
        );
    }

    #[test]
    fn parses_command_blocks_hashtables_and_calls() {
        let script = parse("& { Get-ChildItem -File | Where-Object { $_.Extension -eq '.rs' } | % { $_.Name } }; $h = @{ Name='x'; Count=2 }; & 'tool.exe' 'literal'").unwrap();
        assert_eq!(script.statements.len(), 3);
    }

    #[test]
    fn rejects_unknown_tokens_and_incomplete_syntax() {
        for source in [
            "'oops",
            "$x =",
            "if ($true) { 1",
            "1 |",
            "1 && 2",
            "[int]1",
            "$global:x",
            "foo @args",
            "foo --%",
            "1..3",
            "1 -replace 'x'",
            "$x++ + 1",
            "a\"b\"",
            "foreach ($x 1) {}",
            "@{a=1;a=2}",
        ] {
            assert!(parse(source).is_err(), "unexpected admission: {source}");
        }
    }

    #[test]
    fn recognized_method_syntax_still_requires_an_allowlisted_receiver_and_member() {
        let context = Context::current().unwrap();
        for source in ["$x.Method()", "[System.Type]::GetType('System.String')"] {
            let script = parse(source).unwrap();
            assert!(validate(&script, &context).is_err(), "{source}");
        }
    }

    #[test]
    fn required_grammar_positions_accept_newlines_not_empty_statements() {
        for source in [
            "if($true); {'body'}",
            "if($false){'first'} elseif($true); {'second'}",
            "if($false){'first'} else; {'second'}",
            "foreach($value in @('body')); {$value}",
            "function Emit-Value; {'body'}",
            "&; {'body'}",
            "&\n{'body'}",
            "$value=@{Name=;'body'}",
            "$value=;'body'",
            "Write-Output 'first',;'second'",
            "'first',;'second'",
            "1 +; 2",
            "(;'body')",
            "$value=@{\n;Name='body'}",
            "function Emit-Unused {if($true); {'body'}}; 'after'",
            "if($false){$value=;\n'body'}",
            "if($false){'first'}; else {'second'}",
            "if($false){'first'}; elseif($true){'second'}",
            "function Emit-Value {; param($value='body') $value}; Emit-Value",
        ] {
            assert!(parse(source).is_err(), "{source}");
        }
        for source in [
            "if($false)\n{'first'}\nelseif($false)\n{'second'}\nelse\n{'third'}",
            "foreach($value in @('body'))\n{$value}",
            "$value=\n1 +\n2",
            "Write-Output 'first',\n'second'",
            "'first',\n'second'",
            "(\n'body')",
            "$value=@{\nName=\n'body'\n\nOther='other';;}",
            "function Emit-Value {param($value='body');; $value}; Emit-Value",
            "function Emit-Value {;; 'body'}; Emit-Value",
            "& {; 'body'}; @(;'body'); $(;'body')",
        ] {
            assert!(parse(source).is_ok(), "{source}");
        }
    }

    #[test]
    fn validates_all_branches_and_subexpressions_before_execution() {
        let context = Context::current().unwrap();
        for source in [
            "$x='ready'; if ($false) { No-Such-Native-Command -Bogus }",
            "$x='ready'; \"$(No-Such-Native-Command)\"",
            "$x='ready'; & { No-Such-Native-Command }",
            "$x='ready'; $PROFILE",
            "$x='ready'; $PSVersionTable",
        ] {
            assert!(
                validate(&parse(source).unwrap(), &context).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn admits_closed_record_display_and_rejects_dynamic_sources() {
        let mut context = Context::current().unwrap();
        context.rendering.supported = true;
        context.rendering.width = 120;
        for source in [
            "@{Name='x'}",
            "$x=@{Name='x'}; $x",
            "@{Name='x'}; 'between'; @{Name='y'}",
            "$x=@(@{Name='x'}; 'tail'); $x",
            "@{Name='x'} | Out-File 'not-created'",
            "@{Name='x'} | Out-File 'not-created'; Get-Location",
            "@{Name='x'} > 'not-created'; Get-Location",
        ] {
            validate(&parse(source).unwrap(), &context).unwrap();
        }
        for source in [
            "Get-Content $path",
            "@{Script={ 'not rendered' }}",
            "{ 'not rendered' }",
        ] {
            assert!(
                validate(&parse(source).unwrap(), &context).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn binding_is_exact_and_distinguishes_switches() {
        const PARAMS: &[(&str, ParameterKind)] = &[
            ("path", ParameterKind::Value),
            ("force", ParameterKind::Switch),
        ];
        let spec = CommandSpec {
            parameters: PARAMS,
            max_positionals: 0,
        };
        for source in [
            "C -Pa x",
            "C -Path",
            "C -Force:value",
            "C -Path x -PATH y",
            "C extra",
        ] {
            let script = parse(source);
            if let Ok(script) = script {
                let Statement::Pipeline(pipeline) = &script.statements[0] else {
                    panic!()
                };
                let Stage::Command(command) = &pipeline.stages[0] else {
                    panic!()
                };
                assert!(bind(command, spec).is_err(), "{source}");
            }
        }
        let script = parse("C -Force:$false -Path x").unwrap();
        let Statement::Pipeline(pipeline) = &script.statements[0] else {
            panic!()
        };
        let Stage::Command(command) = &pipeline.stages[0] else {
            panic!()
        };
        let args = bind(command, spec).unwrap();
        assert!(!args.literal_flag("force"));
        assert_eq!(static_string(args.named["path"]).as_deref(), Some("x"));
    }

    #[test]
    fn rejects_excessive_nesting_without_recursing_unboundedly() {
        let source = format!("{}1{}", "(".repeat(100), ")".repeat(100));
        assert!(parse(&source).is_err());
    }

    #[test]
    fn finite_loops_prove_arithmetic_and_preserve_scope() {
        let context = Context::current().unwrap();
        let source = "$sum=0; foreach ($n in @(1;2;3)) { $sum += $n }; & { $sum=99; $sum }; $sum";
        let script = parse(source).unwrap();
        validate(&script, &context).unwrap();
        let mut output = CapturedOutput::default();
        crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .replace("\r\n", "\n"),
            "99\n6\n"
        );
    }

    #[test]
    fn rejects_unproven_arithmetic_culture_and_buffering_domains() {
        let mut context = Context::current().unwrap();
        context.set_env("UNKNOWN_STRING", Some("punctuation!".into()));
        for source in [
            "9223372036854775807 + 1",
            "$x=9223372036854775807; $x+=1",
            "$x=$env:UNKNOWN_NUMBER; $x + 1",
            "'café' -eq 'cafe'",
            "$env:UNKNOWN_STRING -gt 'x'",
            "1,'two' | Sort-Object",
            "1,'bad' | Measure-Object -Sum",
            "1,2 | ForEach-Object { Write-Output $_; 'effect' >> 'trace.txt' } | Select-Object -First 1",
            "$x=0; 1,2 | ForEach-Object { $x+=1 }; $x",
            "Get-Content 'not-read' | Measure-Object -Sum",
            "'x' | Select-String -SimpleMatch -Quiet -Pattern $pattern",
            "$env:NATIVE_FRONTEND_EFFECT='changed'; $(exit 1)",
            "$env:NATIVE_FRONTEND_EFFECT='changed'; $(return 1)",
        ] {
            assert!(
                validate(&parse(source).unwrap(), &context).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn block_storage_preserves_renderable_data_shapes() {
        let mut context = Context::current().unwrap();
        context.rendering.supported = true;
        context.rendering.width = 120;
        validate(
            &parse("if ($true) { Get-Location } else { 1,2 | Measure-Object }").unwrap(),
            &context,
        )
        .unwrap();
        for source in [
            "$x=@{a=1}; $block={ $x=1 }; $x",
            "$x=@{a=1}; & { $x=1 }; $x",
            "$x=@{a=@{b=1}}; $x.a",
        ] {
            validate(&parse(source).unwrap(), &context).unwrap();
        }
        for source in ["'x'.GetType", "$x=@{a={ 'not rendered' }}; $x"] {
            assert!(
                validate(&parse(source).unwrap(), &context).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn rendering_profile_and_cross_view_fail_before_preceding_effects() {
        let mut context = Context::current().unwrap();
        context.set_env("NATIVE_FRONTEND_EFFECT", None);
        context.rendering.supported = false;
        assert!(validate(
            &parse("$env:NATIVE_FRONTEND_EFFECT='changed'; @{Name='x'}").unwrap(),
            &context
        )
        .is_err());
        assert!(context.env("NATIVE_FRONTEND_EFFECT").is_none());
        context.rendering.supported = true;
        context.rendering.width = 120;
        assert!(validate(
            &parse("$env:NATIVE_FRONTEND_EFFECT='changed'; Get-Location; 1,2 | Measure-Object")
                .unwrap(),
            &context
        )
        .is_err());
        assert!(context.env("NATIVE_FRONTEND_EFFECT").is_none());
    }

    #[test]
    fn write_error_ea_alias_is_canonical_but_native_arguments_stay_exact() {
        let script = parse("Write-Error 'boom' -EA Stop").unwrap();
        let Statement::Pipeline(pipeline) = &script.statements[0] else {
            panic!()
        };
        let Stage::Command(command) = &pipeline.stages[0] else {
            panic!()
        };
        assert!(
            matches!(&command.arguments[1], Argument::Named(name, None) if name == "erroraction")
        );
        validate(&script, &Context::current().unwrap()).unwrap();
        assert!(validate(
            &parse("Write-Error 'boom' -EA Stop -ErrorAction Continue").unwrap(),
            &Context::current().unwrap()
        )
        .is_err());
    }

    #[test]
    fn captured_environment_constants_are_concretized_only_for_preflight() {
        let mut context = Context::current().unwrap();
        context.set_env("NATIVE_FRONTEND_ROOT", Some("known-root".into()));
        let script =
            parse("$root=$env:NATIVE_FRONTEND_ROOT; Get-Content -LiteralPath $root").unwrap();
        let before = script.clone();
        validate(&script, &context).unwrap();
        assert_eq!(script, before);
        let mut constants = BTreeMap::new();
        constants.insert("root".into(), Value::String("known-root".into()));
        let Statement::Pipeline(pipeline) = &script.statements[1] else {
            panic!()
        };
        let Stage::Command(command) = &pipeline.stages[0] else {
            panic!()
        };
        let concrete = validation_command(command, "get-content", &constants).unwrap();
        assert_eq!(
            concrete.arguments[1],
            Argument::Positional(Expr::Literal(Value::String("known-root".into())))
        );
        assert!(matches!(
            command.arguments[1],
            Argument::Positional(Expr::Variable(_))
        ));
    }

    #[test]
    fn native_admission_preserves_lookup_and_redirection_boundaries() {
        let context = Context::current().unwrap();
        for source in [
            "$env:PATH='changed'; cmd.exe /c echo",
            "$env:PATHEXT='.BAD'; cmd.exe /c echo",
            "Set-Location '.'; cmd.exe /c echo",
            "cmd.exe /c echo > 'not-created'",
            "cmd.exe /c echo | ForEach-Object { Get-ChildItem }",
            "cmd.exe /c echo; Get-ChildItem",
        ] {
            assert!(
                validate(&parse(source).unwrap(), &context).is_err(),
                "{source}"
            );
        }
        assert!(validate(
            &parse("cmd.exe /c echo | Where-Object { $true } | cmd.exe /c echo").unwrap(),
            &context
        )
        .is_ok());
        let script = parse("tool.exe -CaseSensitive").unwrap();
        let Statement::Pipeline(pipeline) = &script.statements[0] else {
            panic!()
        };
        let Stage::Command(command) = &pipeline.stages[0] else {
            panic!()
        };
        assert_eq!(
            command.arguments[0],
            Argument::Named("CaseSensitive".into(), None)
        );
    }

    #[test]
    fn parses_command_conditions_and_keeps_comma_precedence() {
        let script = parse("if (Test-Path 'literal') { 1,2 + 3 }").unwrap();
        let Statement::If { branches, .. } = &script.statements[0] else {
            panic!()
        };
        assert!(matches!(branches[0].0, Expr::Subexpression(_)));
        let Statement::Pipeline(pipeline) = &branches[0].1.statements[0] else {
            panic!()
        };
        assert!(
            matches!(&pipeline.stages[0], Stage::Expression(Expr::Binary(left, BinaryOp::Add, _)) if matches!(left.as_ref(), Expr::Array(_)))
        );
        for source in [
            "$true; $false; $null; $_; $PSItem; $?; $LASTEXITCODE",
            "$h=@{a=1}; $h.a",
        ] {
            validate(&parse(source).unwrap(), &Context::current().unwrap()).unwrap();
        }
    }

    #[test]
    fn rejects_adapters_and_non_bmp_indexing_before_preceding_effects() {
        let mut context = Context::current().unwrap();
        context.set_env("NATIVE_FRONTEND_EFFECT", None);
        for tail in [
            "$h=@{a=1}; $h.Keys",
            "$h=@{a=1}; $h.Values",
            "'😀'[0]",
            "$s=Get-Content 'not-read'; $s[0]",
            "Get-Item '.' | ForEach-Object { $_.Extension }",
        ] {
            let source = format!("$env:NATIVE_FRONTEND_EFFECT='changed'; {tail}");
            assert!(crate::plan(&source, &context).is_err(), "{source}");
            assert!(context.env("NATIVE_FRONTEND_EFFECT").is_none());
        }
        for (source, expected) in [
            ("'😀'.Length", "2"),
            ("'a'[0]", "a"),
            ("$h=@{Keys='data'}; $h.Keys", "data"),
            ("$a=@(1); $a[0]", "1"),
            ("$a=,1; $a.Count", "1"),
        ] {
            let script = parse(source).unwrap();
            validate(&script, &context).unwrap();
            let mut output = CapturedOutput::default();
            crate::eval::execute(&script, &mut context.clone(), &mut output).unwrap();
            assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
        }
    }

    #[test]
    fn constant_proofs_bound_values_pools_and_snapshots_before_copying() {
        let mut constants = BTreeMap::new();
        constants.insert("s".into(), Value::String("x".repeat(256)));
        let expr = Expr::Array(vec![
            Expr::Variable(Variable::Local("s".into())),
            Expr::Variable(Variable::Local("s".into())),
        ]);
        assert!(proof_expr_cost(&expr, &constants, 512, 0).is_none());
        let repeated = Expr::Array(
            (0..100)
                .map(|_| Expr::Variable(Variable::Local("s".into())))
                .collect(),
        );
        assert!(constant_expr(&repeated, &constants).is_none());
        let mut copied = MAX_PROOF_POOL;
        assert!(clone_constants(&constants, &mut copied).is_err());
        constants.insert("s".into(), Value::String("x".repeat(MAX_PROOF_VALUE / 2)));
        let command = Command {
            name: "write-output".into(),
            arguments: (0..140)
                .map(|_| Argument::Positional(Expr::Variable(Variable::Local("s".into()))))
                .collect(),
        };
        assert!(validation_command(&command, "write-output", &constants).is_err());
    }

    #[test]
    fn binding_mutations_cannot_invalidate_earlier_argument_or_branch_proofs() {
        let mut context = Context::current().unwrap();
        context.set_env("NATIVE_BRANCH_VALUE", None);
        for source in [
            "$x=@{a=1}; Write-Output $x $($x=1)",
            "if ($true) { $env:NATIVE_BRANCH_VALUE='😀' } else { $env:NATIVE_BRANCH_VALUE='plain' }; $env:NATIVE_BRANCH_VALUE -eq 'x'",
        ] {
            assert!(validate(&parse(source).unwrap(), &context).is_err(), "{source}");
        }
    }

    #[test]
    fn merged_error_records_keep_text_but_not_rich_member_or_ordering_admission() {
        let mut context = Context::current().unwrap();
        context.rendering.supported = true;
        context.rendering.width = 120;
        for source in [
            "$r=Write-Error 'boom' 2>&1; $?; \"$r\"; $r",
            "$r=Write-Error 'boom' 2>$null; $?; $null -eq $r",
        ] {
            validate(&parse(source).unwrap(), &context).unwrap();
        }
        for source in [
            "$env:NATIVE_FRONTEND_EFFECT='changed'; $r=Write-Error 'boom' 2>&1; $r.Exception",
            "& { 'before'; Write-Error 'boom'; 'after' } 2>&1",
            "'x' | ForEach-Object { Write-Error 'boom'; $_ } 2>&1",
        ] {
            assert!(
                validate(&parse(source).unwrap(), &context).is_err(),
                "{source}"
            );
        }
        assert!(parse("Write-Error 'boom' 2>&1 | ForEach-Object { $_ }").is_err());
        let error = Value::ErrorRecord(NativeErrorRecord::new("Write-Error", "x".repeat(256)));
        assert!(proof_value_cost(&error, 128, 0).is_none());
    }
}
