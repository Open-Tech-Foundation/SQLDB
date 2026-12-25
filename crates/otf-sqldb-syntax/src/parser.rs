//! Expressions and queries, and what runs them. Statements are in
//! `statements.rs`.
//!
//! The functions follow SQLite's grammar, each reading one part of it. They are
//! `async` for one reason: where a part can hold another of its kind, the
//! function does not call itself but awaits [`Parser::nested`]. That hands a
//! [`Request`] to the loop in [`run`], which keeps all unfinished parts in a
//! `Vec`. The compiler refuses an `async fn` that calls itself, so recursion
//! cannot slip in.
//!
//! SQLite's keywords that may be names are taken as keywords wherever one can
//! stand, and as names elsewhere. So the order of the checks below matters.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::ops::Range;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use crate::number::Scanned;
use crate::token::{self, Class, Keyword, Token};
use crate::tree::*;
use crate::{Error, ErrorKind, Result};

/// What a text may hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Bytes of one statement.
    pub text: usize,
    /// Expressions, queries and brackets inside each other, all together.
    pub nesting: usize,
    /// Parts of one query, put together by `UNION` and the like.
    pub compound: usize,
    /// Common table expressions in a statement.
    pub common_tables: usize,
    /// The highest number of a parameter.
    pub parameters: usize,
    /// Arguments of a function.
    pub arguments: usize,
    /// The text comes from the schema of a database. Old versions of SQLite let
    /// in what new ones refuse.
    pub schema: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            text: 8 << 20,
            nesting: 1000,
            compound: 500,
            common_tables: 500,
            parameters: 32_766,
            arguments: 1000,
            schema: false,
        }
    }
}

impl Options {
    /// Low limits, for SQL from someone who is not trusted.
    #[must_use]
    pub fn untrusted() -> Self {
        Self {
            text: 100_000,
            nesting: 100,
            compound: 10,
            common_tables: 10,
            parameters: 100,
            arguments: 8,
            schema: false,
        }
    }
}

/// One statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    /// What it does.
    pub statement: Statement,
    /// Its expressions and queries.
    pub tree: Tree,
    /// Whether it only asks how the statement would run.
    pub explain: Option<Explain>,
    /// The bytes it takes in the text, without the semicolon.
    pub at: Range<usize>,
    /// Where the next statement may start.
    pub next: usize,
}

/// The kinds of `EXPLAIN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Explain {
    /// `EXPLAIN`
    Program,
    /// `EXPLAIN QUERY PLAN`
    Plan,
}

/// Reads the first statement from byte `from` of `sql` on. Returns `None` if there
/// is nothing but spaces, comments and semicolons.
///
/// # Errors
///
/// When the text is not a statement that SQLDB knows, or is over a limit.
pub fn parse(sql: &str, from: usize, options: &Options) -> Result<Option<Parsed>> {
    let parser = Parser::new(sql, from, options);
    while parser.eat(Token::Semi) {}
    if parser.is(Token::End) && !parser.at_cut(parser.now.get()) {
        return Ok(None);
    }
    let start = parser.now.get().start as usize;
    run(&parser, Request::Statement)?;
    let end = parser.end() as usize;
    let next = parser.now.get().end as usize;
    if end.saturating_sub(start) > options.text || parser.at_cut(parser.now.get()) {
        return Err(parser.limit("bytes of a statement"));
    }
    let explain = parser.explain.get();
    let Some(statement) = parser.statement.take() else {
        return Err(parser.unexpected());
    };
    Ok(Some(Parsed {
        statement,
        tree: parser.tree.into_inner().tree,
        explain,
        at: start..end,
        next,
    }))
}

/// How tightly operators bind, from the loosest on.
mod level {
    pub(super) const OR: u8 = 1;
    pub(super) const AND: u8 = 2;
    pub(super) const NOT: u8 = 3;
    pub(super) const EQUAL: u8 = 4;
    pub(super) const LESS: u8 = 5;
    pub(super) const BITS: u8 = 7;
    pub(super) const ADD: u8 = 8;
    pub(super) const MULTIPLY: u8 = 9;
    pub(super) const CONCAT: u8 = 10;
    pub(super) const COLLATE: u8 = 11;
    pub(super) const UNARY: u8 = 12;
}

/// A part to be read before the one that asks for it can go on. The answer is
/// the number of its node.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Request {
    Statement,
    /// An expression of operators that bind at least as tightly as the level. If
    /// `low`, it is the lower end of a `BETWEEN`, whose `AND` it leaves alone.
    Expr {
        level: u8,
        low: bool,
    },
    Select,
    From,
}

type Task<'p> = Pin<Box<dyn Future<Output = Result<u32>> + 'p>>;

/// Reads a part and all that is nested in it.
fn run(parser: &Parser<'_>, first: Request) -> Result<()> {
    let mut context = Context::from_waker(Waker::noop());
    let mut tasks: Vec<Task<'_>> = vec![Box::pin(parser.part(first))];
    while let Some(task) = tasks.last_mut() {
        match task.as_mut().poll(&mut context) {
            Poll::Ready(answer) => {
                parser.answer.set(answer?);
                tasks.pop();
            }
            Poll::Pending => {
                // A part waits for nothing but a request it made.
                let Some(request) = parser.request.take() else {
                    return Err(parser.unexpected());
                };
                if tasks.len() > parser.options.nesting {
                    return Err(parser.limit("nesting"));
                }
                tasks.push(Box::pin(parser.part(request)));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct Lexeme {
    token: Token,
    start: u32,
    end: u32,
}

/// The tree so far, and how high each node stands over the lowest below it.
#[derive(Debug, Default)]
struct Growing {
    tree: Tree,
    exprs: Vec<u32>,
    selects: Vec<u32>,
    froms: Vec<u32>,
    names: BTreeMap<Box<str>, u32>,
}

impl Growing {
    fn height(&self, children: impl FnOnce(&mut dyn FnMut(Child))) -> u32 {
        let mut most = 0;
        children(&mut |child| {
            let (heights, id) = match child {
                Child::Expr(id) => (&self.exprs, id.0),
                Child::Select(id) => (&self.selects, id.0),
                Child::From(id) => (&self.froms, id.0),
            };
            most = most.max(heights.get(id as usize).copied().unwrap_or(0));
        });
        most.saturating_add(1)
    }
}

pub(crate) struct Parser<'a> {
    sql: &'a str,
    pub(crate) options: &'a Options,
    now: Cell<Lexeme>,
    /// The token before.
    before: Cell<Lexeme>,
    /// Whether there was more of the text than one statement may have.
    cut: bool,
    // Never borrowed over an `await`.
    tree: RefCell<Growing>,
    common_tables: Cell<usize>,
    /// The last number that is whole and still written in a way that only a minus
    /// sign makes fit, or that a minus sign makes too big.
    edge: Cell<Option<(ExprId, bool)>>,
    pub(crate) in_trigger: Cell<bool>,
    pub(crate) explain: Cell<Option<Explain>>,
    pub(crate) statement: Cell<Option<Statement>>,
    request: Cell<Option<Request>>,
    answer: Cell<u32>,
}

fn small(at: usize) -> u32 {
    // The text is cut before positions get that large.
    u32::try_from(at).unwrap_or(u32::MAX)
}

pub(crate) fn word(keyword: Keyword) -> Token {
    Token::Word(keyword)
}

/// Whether a token can be a name where no keyword is expected.
pub(crate) fn is_id(token: Token) -> bool {
    match token {
        Token::Id | Token::Quoted => true,
        Token::Word(word) => word.class() == Class::Name,
        _ => false,
    }
}

/// Whether a token can be a name where the grammar has SQLite's `nm`.
pub(crate) fn is_name(token: Token) -> bool {
    match token {
        Token::String | Token::Word(Keyword::Indexed) => true,
        Token::Word(word) => word.class() != Class::Reserved,
        _ => is_id(token),
    }
}

/// An operator between two expressions that has no special form.
fn operator(token: Token) -> Option<(Binary, u8)> {
    Some(match token {
        Token::Word(Keyword::Or) => (Binary::Or, level::OR),
        Token::Word(Keyword::And) => (Binary::And, level::AND),
        Token::Equal => (Binary::Equal, level::EQUAL),
        Token::NotEqual => (Binary::NotEqual, level::EQUAL),
        Token::Word(Keyword::Is) => (Binary::Is, level::EQUAL),
        Token::Less => (Binary::Less, level::LESS),
        Token::LessEqual => (Binary::LessEqual, level::LESS),
        Token::Greater => (Binary::Greater, level::LESS),
        Token::GreaterEqual => (Binary::GreaterEqual, level::LESS),
        Token::BitAnd => (Binary::BitAnd, level::BITS),
        Token::BitOr => (Binary::BitOr, level::BITS),
        Token::ShiftLeft => (Binary::ShiftLeft, level::BITS),
        Token::ShiftRight => (Binary::ShiftRight, level::BITS),
        Token::Plus => (Binary::Add, level::ADD),
        Token::Minus => (Binary::Subtract, level::ADD),
        Token::Star => (Binary::Multiply, level::MULTIPLY),
        Token::Slash => (Binary::Divide, level::MULTIPLY),
        Token::Percent => (Binary::Remainder, level::MULTIPLY),
        Token::Concat => (Binary::Concat, level::CONCAT),
        Token::Arrow => (Binary::Arrow, level::CONCAT),
        Token::LongArrow => (Binary::LongArrow, level::CONCAT),
        _ => return None,
    })
}

/// The operators of the same level as `=` that have a form of their own.
fn is_special(token: Token) -> bool {
    use Keyword::{Between, Glob, In, Isnull, Like, Match, Not, Notnull, Regexp};
    matches!(
        token,
        Token::Word(Between | Glob | In | Isnull | Like | Match | Not | Notnull | Regexp)
    )
}

// Tokens, names and errors.
impl<'a> Parser<'a> {
    fn new(sql: &'a str, from: usize, options: &'a Options) -> Self {
        // One byte over the limit is enough to see that it is over.
        let most = options.text.min(u32::MAX as usize >> 1);
        let mut end = from.saturating_add(most).saturating_add(1);
        while !sql.is_char_boundary(end.min(sql.len())) {
            end = end.saturating_add(1);
        }
        let cut = end < sql.len();
        let sql = sql.get(..end).unwrap_or(sql);
        let nothing = Lexeme {
            token: Token::Semi,
            start: small(from),
            end: small(from),
        };
        let parser = Self {
            sql,
            options,
            now: Cell::new(nothing),
            before: Cell::new(nothing),
            cut,
            tree: RefCell::default(),
            common_tables: Cell::new(0),
            edge: Cell::new(None),
            in_trigger: Cell::new(false),
            explain: Cell::new(None),
            statement: Cell::new(None),
            request: Cell::new(None),
            answer: Cell::new(0),
        };
        parser.advance();
        parser
    }

    fn after(&self, at: u32) -> Lexeme {
        let (token, start, end) = token::next(self.sql, at as usize);
        Lexeme {
            token,
            start: small(start),
            end: small(end),
        }
    }

    pub(crate) fn token(&self) -> Token {
        self.now.get().token
    }

    pub(crate) fn start(&self) -> u32 {
        self.now.get().start
    }

    /// Where the last token that was read ended.
    pub(crate) fn end(&self) -> u32 {
        self.before.get().end
    }

    /// The token after this one.
    fn second(&self) -> Lexeme {
        self.after(self.now.get().end)
    }

    pub(crate) fn advance(&self) {
        let before = self.now.get();
        self.before.set(before);
        let closed = before.token == Token::Close;
        let mut now = self.after(before.end);
        // Three keywords are so only before and after certain others.
        let name = |lexeme: Lexeme| is_name(lexeme.token) && lexeme.token != word(Keyword::Indexed);
        let keyword = match now.token {
            Token::Word(Keyword::Window) => {
                let second = self.after(now.end);
                let named = name(second) || self.is_over_or_window(second.token);
                named && self.after(second.end).token == word(Keyword::As)
            }
            Token::Word(Keyword::Over) => {
                let second = self.after(now.end);
                let named = name(second) || self.is_over_or_window(second.token);
                closed && (second.token == Token::Open || named)
            }
            Token::Word(Keyword::Filter) => closed && self.after(now.end).token == Token::Open,
            _ => true,
        };
        if !keyword {
            now.token = Token::Id;
        }
        self.now.set(now);
    }

    fn is_over_or_window(&self, token: Token) -> bool {
        matches!(token, Token::Word(Keyword::Over | Keyword::Window))
    }

    pub(crate) fn is(&self, token: Token) -> bool {
        self.token() == token
    }

    pub(crate) fn eat(&self, token: Token) -> bool {
        let found = self.is(token);
        if found {
            self.advance();
        }
        found
    }

    pub(crate) fn eat_word(&self, keyword: Keyword) -> bool {
        self.eat(word(keyword))
    }

    pub(crate) fn expect(&self, token: Token) -> Result<()> {
        if self.eat(token) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    pub(crate) fn expect_word(&self, keyword: Keyword) -> Result<()> {
        self.expect(word(keyword))
    }

    pub(crate) fn text(&self, at: Range<u32>) -> &'a str {
        self.sql
            .get(at.start as usize..at.end as usize)
            .unwrap_or_default()
    }

    pub(crate) fn now_text(&self) -> &'a str {
        let now = self.now.get();
        self.text(now.start..now.end)
    }

    pub(crate) fn error(&self, kind: ErrorKind) -> Error {
        let now = self.now.get();
        Error {
            kind,
            at: now.start as usize..now.end as usize,
        }
    }

    /// The token at hand may not stand here. Errors do not repeat values.
    pub(crate) fn unexpected(&self) -> Error {
        self.unexpected_at(self.now.get())
    }

    /// Nor may the one before it.
    pub(crate) fn unexpected_before(&self) -> Error {
        self.unexpected_at(self.before.get())
    }

    /// Whether a token may have been longer, or not the last.
    fn at_cut(&self, lexeme: Lexeme) -> bool {
        self.cut && lexeme.token != Token::Semi && lexeme.end as usize >= self.sql.len()
    }

    fn unexpected_at(&self, now: Lexeme) -> Error {
        if self.at_cut(now) {
            return self.limit("bytes of a statement");
        }
        let kind = match now.token {
            Token::End => ErrorKind::Incomplete,
            Token::Illegal => ErrorKind::Unrecognized,
            Token::String | Token::Blob => ErrorKind::Syntax("a string".into()),
            Token::Integer | Token::Float | Token::Separated => {
                ErrorKind::Syntax("a number".into())
            }
            _ => {
                let mut near: String = self.text(now.start..now.end).chars().take(40).collect();
                near.insert(0, '"');
                near.push('"');
                ErrorKind::Syntax(near)
            }
        };
        Error {
            kind,
            at: now.start as usize..now.end as usize,
        }
    }

    pub(crate) fn limit(&self, what: &'static str) -> Error {
        self.error(ErrorKind::Limit(what))
    }

    pub(crate) fn invalid(&self, why: &'static str) -> Error {
        self.error(ErrorKind::Invalid(why))
    }

    pub(crate) fn unsupported(&self, what: &'static str) -> Error {
        self.error(ErrorKind::Unsupported(what))
    }

    fn take_name(&self) -> Name {
        let now = self.now.get();
        let text = self.text(now.start..now.end);
        let (text, quote) = match (now.token, text.as_bytes().first()) {
            (Token::String, _) => (unquote(text, "'"), Quote::Single),
            (Token::Quoted, Some(b'"')) => (unquote(text, "\""), Quote::Double),
            (Token::Quoted, Some(b'`')) => (unquote(text, "`"), Quote::Other),
            // Inside these a bracket cannot be written at all.
            (Token::Quoted, _) => (inside(text).into(), Quote::Other),
            _ => (text.into(), Quote::None),
        };
        self.advance();
        Name {
            text,
            quote,
            at: now.start..now.end,
        }
    }

    /// A name, as SQLite's `nm`.
    pub(crate) fn name(&self) -> Result<Name> {
        if is_name(self.token()) {
            Ok(self.take_name())
        } else {
            Err(self.unexpected())
        }
    }

    /// A name or string, but no keyword of a join.
    pub(crate) fn id_or_string(&self) -> Result<Name> {
        if self.is_id_or_string() {
            Ok(self.take_name())
        } else {
            Err(self.unexpected())
        }
    }

    pub(crate) fn is_id_or_string(&self) -> bool {
        is_id(self.token()) || self.is(Token::String)
    }

    pub(crate) fn object_name(&self) -> Result<ObjectName> {
        let first = self.name()?;
        Ok(if self.eat(Token::Dot) {
            ObjectName {
                schema: Some(first),
                name: self.name()?,
            }
        } else {
            ObjectName {
                schema: None,
                name: first,
            }
        })
    }

    /// `AS name`, or a name alone.
    fn alias(&self) -> Result<Option<Name>> {
        Ok(if self.eat_word(Keyword::As) {
            Some(self.name()?)
        } else if self.is_id_or_string() {
            Some(self.take_name())
        } else {
            None
        })
    }

    /// `(a, b)`
    pub(crate) fn names(&self) -> Result<Vec<Name>> {
        self.expect(Token::Open)?;
        let mut names = vec![self.name()?];
        while self.eat(Token::Comma) {
            names.push(self.name()?);
        }
        self.expect(Token::Close)?;
        Ok(names)
    }

    /// `(a, b)` or nothing, where old schemas may say how each is ordered.
    pub(crate) fn names_opt(&self) -> Result<Vec<Name>> {
        let mut names = Vec::new();
        if !self.eat(Token::Open) {
            return Ok(names);
        }
        loop {
            names.push(self.name()?);
            let collate = self.is(word(Keyword::Collate));
            if (collate || self.is(word(Keyword::Asc)) || self.is(word(Keyword::Desc)))
                && !self.options.schema
            {
                return Err(self.unexpected());
            }
            if self.eat_word(Keyword::Collate) {
                self.id_or_string()?;
            }
            self.descending();
            if !self.eat(Token::Comma) {
                self.expect(Token::Close)?;
                return Ok(names);
            }
        }
    }

    /// The type of a column or a cast.
    pub(crate) fn type_name(&self) -> Result<TypeName> {
        let start = self.start();
        if !self.is_id_or_string() {
            return Ok(TypeName::default());
        }
        while self.is_id_or_string() {
            self.advance();
        }
        if self.eat(Token::Open) {
            self.signed()?;
            if self.eat(Token::Comma) {
                self.signed()?;
            }
            self.expect(Token::Close)?;
        }
        Ok(TypeName(self.text(start..self.end()).into()))
    }

    /// A number with or without a sign.
    pub(crate) fn signed(&self) -> Result<()> {
        if !self.eat(Token::Plus) {
            self.eat(Token::Minus);
        }
        if self.eat(Token::Integer) || self.eat(Token::Float) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    pub(crate) fn descending(&self) -> Option<bool> {
        if self.eat_word(Keyword::Asc) {
            Some(false)
        } else if self.eat_word(Keyword::Desc) {
            Some(true)
        } else {
            None
        }
    }
}

/// Without the first and last byte.
fn inside(text: &str) -> &str {
    text.get(1..text.len().saturating_sub(1))
        .unwrap_or_default()
}

fn unquote(text: &str, quote: &str) -> Box<str> {
    let text = inside(text);
    if text.contains(quote) {
        text.replace(&quote.repeat(2), quote).into()
    } else {
        text.into()
    }
}

// Nodes.
impl Parser<'_> {
    pub(crate) fn add(&self, start: u32, expr: Expr) -> Result<ExprId> {
        let mut growing = self.tree.borrow_mut();
        let height = growing.height(|visit| expr.children(&mut |child| visit(child)));
        if height as usize > self.options.nesting {
            return Err(self.limit("nesting"));
        }
        let id = ExprId(small(growing.tree.exprs.len()));
        growing.exprs.push(height);
        growing.tree.exprs.push(expr);
        growing.tree.starts.push(start);
        Ok(id)
    }

    fn add_select(&self, select: Select) -> Result<SelectId> {
        let mut growing = self.tree.borrow_mut();
        let height = growing.height(|visit| select.children(&mut |child| visit(child)));
        if height as usize > self.options.nesting {
            return Err(self.limit("nesting"));
        }
        let id = SelectId(small(growing.tree.selects.len()));
        growing.selects.push(height);
        growing.tree.selects.push(select);
        Ok(id)
    }

    fn add_from(&self, from: Vec<Source>) -> Result<FromId> {
        let mut growing = self.tree.borrow_mut();
        let height = growing.height(|visit| {
            for source in &from {
                source.children(&mut |child| visit(child));
            }
        });
        if height as usize > self.options.nesting {
            return Err(self.limit("nesting"));
        }
        let id = FromId(small(growing.tree.froms.len()));
        growing.froms.push(height);
        growing.tree.froms.push(from);
        Ok(id)
    }

    /// The query, if the expression is nothing but one in brackets.
    fn subquery(&self, id: ExprId) -> Option<SelectId> {
        match self.tree.borrow().tree.exprs.get(id.0 as usize) {
            Some(Expr::Subquery(select)) => Some(*select),
            _ => None,
        }
    }

    /// Gives a parameter its number.
    fn parameter(&self) -> Result<Expr> {
        let text = self.now_text();
        let many = || self.limit("parameters");
        let mut growing = self.tree.borrow_mut();
        let last = growing.tree.parameters.len();
        let (number, name) = match text.as_bytes() {
            [b'?'] => (last.saturating_add(1), None),
            [b'?', ..] => {
                let number = text.get(1..).and_then(|digits| digits.parse().ok());
                let number = number.ok_or_else(many)?;
                if number == 0 {
                    return Err(self.invalid("parameters are numbered from ?1 on"));
                }
                (number, Some(text))
            }
            // SQLite keeps these for itself.
            [b'#', b'0'..=b'9', ..] => return Err(self.unexpected()),
            _ => match growing.names.get(text) {
                Some(number) => (*number as usize, Some(text)),
                None => (last.saturating_add(1), Some(text)),
            },
        };
        if number > self.options.parameters {
            return Err(many());
        }
        if number > last {
            growing.tree.parameters.resize(number, None);
        }
        let id = small(number);
        if let Some(name) = name {
            growing.names.entry(name.into()).or_insert(id);
            let slot = growing.tree.parameters.get_mut(number.saturating_sub(1));
            if let Some(slot @ None) = slot {
                *slot = Some(name.into());
            }
        }
        Ok(Expr::Parameter(id))
    }

    /// A number, and if a minus sign matters to how it is read, whether it is
    /// hexadecimal.
    fn number(&self) -> Result<(Literal, Option<bool>)> {
        const MIN: u64 = i64::MIN.unsigned_abs();
        let written = self.now_text();
        let hexadecimal = matches!(written.as_bytes(), [b'0', b'x' | b'X', ..]);
        let mut digits = String::new();
        let mut before = 0;
        let mut rest = written.bytes().peekable();
        while let Some(byte) = rest.next() {
            if byte != b'_' {
                digits.push(char::from(byte));
            } else {
                // A separator stands between two digits, and alone.
                let digit =
                    |byte: u8| byte.is_ascii_digit() || (hexadecimal && byte.is_ascii_hexdigit());
                if !digit(before) || !rest.peek().is_some_and(|next| digit(*next)) {
                    return Err(self.error(ErrorKind::Unrecognized));
                }
            }
            before = byte;
        }
        if hexadecimal {
            let digits = digits.get(2..).unwrap_or_default();
            let digits = digits.trim_start_matches('0');
            if digits.len() > 16 {
                return Err(self.invalid("a hexadecimal number has at most 16 digits"));
            }
            let value = u64::from_str_radix(digits, 16).unwrap_or(0);
            let edge = (value == MIN).then_some(true);
            return Ok((Literal::Integer(value.cast_signed()), edge));
        }
        if let Ok(value) = digits.parse() {
            return Ok((Literal::Integer(value), None));
        }
        let edge = (digits.parse() == Ok(MIN)).then_some(false);
        Ok((Literal::Real(Scanned::of(digits.as_bytes()).value), edge))
    }

    fn blob(&self) -> Literal {
        let digit = |byte: u8| char::from(byte).to_digit(16).unwrap_or(0);
        let text = inside(self.now_text().get(1..).unwrap_or_default());
        let (pairs, _) = text.as_bytes().as_chunks::<2>();
        let byte = |[high, low]: &[u8; 2]| {
            u8::try_from(digit(*high) << 4 | digit(*low)).unwrap_or_default()
        };
        Literal::Blob(pairs.iter().map(byte).collect())
    }

    /// A value written out, as SQLite's `term`.
    pub(crate) fn term(&self) -> Result<Option<ExprId>> {
        let start = self.start();
        let mut edge = None;
        let expr = Expr::Literal(match self.token() {
            Token::Word(Keyword::Null) => Literal::Null,
            Token::Integer | Token::Float | Token::Separated => {
                let (value, found) = self.number()?;
                edge = found;
                value
            }
            Token::String => Literal::Text(unquote(self.now_text(), "'")),
            Token::Blob => self.blob(),
            token => {
                let now = match token {
                    Token::Word(Keyword::CurrentDate) => Now::Date,
                    Token::Word(Keyword::CurrentTime) => Now::Time,
                    Token::Word(Keyword::CurrentTimestamp) => Now::Timestamp,
                    _ => return Ok(None),
                };
                self.advance();
                return self.add(start, Expr::Now(now)).map(Some);
            }
        });
        let id = self.add(start, expr)?;
        if let Some(hexadecimal) = edge {
            self.edge.set(Some((id, hexadecimal)));
        }
        self.advance();
        Ok(Some(id))
    }

    /// Puts a minus sign before a value. The smallest whole number can only be
    /// written with one.
    pub(crate) fn negate(&self, start: u32, value: ExprId) -> Result<ExprId> {
        self.add(
            start,
            match self.edge.get() {
                Some((id, false)) if id == value => Expr::Literal(Literal::Integer(i64::MIN)),
                Some((id, true)) if id == value => {
                    return Err(self.invalid("a hexadecimal number is too big for its minus sign"));
                }
                _ => Expr::Unary(Unary::Minus, value),
            },
        )
    }
}

// Expressions and queries.
impl Parser<'_> {
    async fn part(&self, request: Request) -> Result<u32> {
        match request {
            Request::Statement => {
                let statement = self.statement().await?;
                if !self.is(Token::Semi) && !self.is(Token::End) {
                    return Err(self.unexpected());
                }
                self.statement.set(Some(statement));
                Ok(0)
            }
            Request::Expr { level, low } => Ok(self.operators(level, low).await?.0),
            Request::Select => Ok(self.read_select().await?.0),
            Request::From => Ok(self.read_from().await?.0),
        }
    }

    /// Asks [`run`] for a part, and waits for it.
    async fn nested(&self, request: Request) -> u32 {
        self.request.set(Some(request));
        let mut asked = false;
        poll_fn(|_| {
            if asked {
                Poll::Ready(self.answer.get())
            } else {
                asked = true;
                Poll::Pending
            }
        })
        .await
    }

    async fn at_level(&self, level: u8) -> ExprId {
        ExprId(self.nested(Request::Expr { level, low: false }).await)
    }

    pub(crate) async fn expr(&self) -> Result<ExprId> {
        // Long lists are mostly plain values, which need no task of their own.
        let plain = matches!(
            self.token(),
            Token::Integer | Token::Float | Token::String | Token::Variable
        );
        if plain && matches!(self.second().token, Token::Comma | Token::Close) {
            return self.value();
        }
        Ok(self.at_level(level::OR).await)
    }

    /// A value written out, or a parameter.
    fn value(&self) -> Result<ExprId> {
        if let Some(term) = self.term()? {
            return Ok(term);
        }
        let start = self.start();
        let parameter = self.parameter()?;
        self.advance();
        self.add(start, parameter)
    }

    pub(crate) async fn select(&self) -> SelectId {
        SelectId(self.nested(Request::Select).await)
    }

    async fn from(&self) -> FromId {
        FromId(self.nested(Request::From).await)
    }

    /// `(a)`
    pub(crate) async fn bracketed(&self) -> Result<Written> {
        self.expect(Token::Open)?;
        let start = self.start();
        let expr = self.expr().await?;
        let at = start..self.end();
        self.expect(Token::Close)?;
        Ok(Written { expr, at })
    }

    /// `a, b`, at least one.
    pub(crate) async fn exprs(&self) -> Result<Vec<ExprId>> {
        let mut exprs = vec![self.expr().await?];
        while self.eat(Token::Comma) {
            exprs.push(self.expr().await?);
        }
        Ok(exprs)
    }

    /// `a, b)`, or only the bracket.
    async fn exprs_to_close(&self) -> Result<Vec<ExprId>> {
        if self.eat(Token::Close) {
            return Ok(Vec::new());
        }
        let exprs = self.exprs().await?;
        self.expect(Token::Close)?;
        Ok(exprs)
    }

    /// `(SELECT …)`
    pub(crate) async fn select_in_brackets(&self) -> Result<SelectId> {
        self.expect(Token::Open)?;
        let select = self.select().await;
        self.expect(Token::Close)?;
        Ok(select)
    }

    pub(crate) fn starts_select(&self) -> bool {
        use Keyword::{Select, Values, With};
        matches!(self.token(), Token::Word(Select | Values | With))
    }

    /// Operands and the operators between them.
    async fn operators(&self, level: u8, low: bool) -> Result<ExprId> {
        // Left sides that wait for their right side, each binding more tightly
        // than the one before.
        let mut waiting: Vec<(ExprId, Binary, u8, u32)> = Vec::new();
        let join = |waiting: &mut Vec<_>, mut right: ExprId, level: u8| {
            while let Some((left, operator, _, start)) =
                waiting.pop_if(|(_, _, tight, _): &mut (_, _, u8, _)| *tight >= level)
            {
                right = self.add(start, Expr::Binary(operator, left, right))?;
            }
            Ok(right)
        };
        let mut start = self.start();
        let mut value = self.operand().await?;
        loop {
            let token = self.token();
            if token == word(Keyword::Collate) && level <= level::COLLATE {
                self.advance();
                let name = self.id_or_string()?;
                value = self.add(start, Expr::Collate(value, name))?;
            } else if is_special(token) && level <= level::EQUAL {
                value = join(&mut waiting, value, level::EQUAL)?;
                start = self.tree.borrow().tree.start(value).try_into().unwrap_or(0);
                value = self.special(start, value).await?;
            } else if let Some((mut operator, tight)) = operator(token) {
                if tight < level {
                    break;
                }
                value = join(&mut waiting, value, tight)?;
                if low && operator == Binary::And && waiting.is_empty() {
                    break;
                }
                self.advance();
                if operator == Binary::Is {
                    let not = self.eat_word(Keyword::Not);
                    let distinct = self.eat_word(Keyword::Distinct);
                    if distinct {
                        self.expect_word(Keyword::From)?;
                    }
                    if not != distinct {
                        operator = Binary::IsNot;
                    }
                }
                let left = self.tree.borrow().tree.start(value);
                waiting.push((value, operator, tight, small(left)));
                start = self.start();
                value = self.operand().await?;
            } else {
                break;
            }
        }
        join(&mut waiting, value, 0)
    }

    /// `LIKE`, `BETWEEN`, `IN` and `ISNULL`, with what follows them.
    async fn special(&self, start: u32, value: ExprId) -> Result<ExprId> {
        const RIGHT: u8 = level::EQUAL + 1;
        let negated = self.eat_word(Keyword::Not);
        let matching = match self.token() {
            Token::Word(Keyword::Like) => Some(Matching::Like),
            Token::Word(Keyword::Glob) => Some(Matching::Glob),
            Token::Word(Keyword::Regexp) => Some(Matching::Regexp),
            Token::Word(Keyword::Match) => Some(Matching::Match),
            _ => None,
        };
        let expr = if let Some(operator) = matching {
            self.advance();
            let pattern = self.at_level(RIGHT).await;
            let mut escape = None;
            if self.eat_word(Keyword::Escape) {
                escape = Some(self.at_level(RIGHT).await);
            }
            Expr::Matching {
                operator,
                negated,
                value,
                pattern,
                escape,
            }
        } else if self.eat_word(Keyword::Between) {
            let level = level::OR;
            let low = ExprId(self.nested(Request::Expr { level, low: true }).await);
            self.expect_word(Keyword::And)?;
            let high = self.at_level(RIGHT).await;
            Expr::Between {
                negated,
                value,
                low,
                high,
            }
        } else if self.eat_word(Keyword::In) {
            let among = self.among().await?;
            Expr::In {
                negated,
                value,
                among,
            }
        } else if negated {
            self.expect_word(Keyword::Null)?;
            Expr::IsNull {
                value,
                negated: true,
            }
        } else {
            let negated = self.eat_word(Keyword::Notnull);
            if !negated {
                self.expect_word(Keyword::Isnull)?;
            }
            Expr::IsNull { value, negated }
        };
        self.add(start, expr)
    }

    async fn among(&self) -> Result<Among> {
        if !self.is(Token::Open) {
            let table = self.object_name()?;
            let mut arguments = None;
            if self.eat(Token::Open) {
                arguments = Some(self.arguments().await?);
            }
            return Ok(Among::Table(table, arguments));
        }
        self.advance();
        if self.starts_select() {
            let select = self.select().await;
            self.expect(Token::Close)?;
            return Ok(Among::Select(select));
        }
        let list = self.exprs_to_close().await?;
        // SQLite looks in all rows of a query in two brackets too.
        if let [only] = list.as_slice()
            && let Some(select) = self.subquery(*only)
        {
            return Ok(Among::Select(select));
        }
        Ok(Among::List(list))
    }

    /// The arguments of a function, after the opening bracket.
    async fn arguments(&self) -> Result<Vec<ExprId>> {
        let arguments = self.exprs_to_close().await?;
        self.check_arguments(&arguments)?;
        Ok(arguments)
    }

    fn check_arguments(&self, arguments: &[ExprId]) -> Result<()> {
        if arguments.len() > self.options.arguments {
            return Err(self.limit("arguments of a function"));
        }
        Ok(())
    }

    /// An expression without operators after its first operand.
    async fn operand(&self) -> Result<ExprId> {
        // A string before a point is a name.
        let string_is_name = self.is(Token::String) && self.second().token == Token::Dot;
        if !string_is_name && let Some(term) = self.term()? {
            return Ok(term);
        }
        let start = self.start();
        let token = self.token();
        let unary = match token {
            Token::Word(Keyword::Not) => Some((Unary::Not, level::NOT)),
            Token::BitNot => Some((Unary::BitNot, level::UNARY)),
            Token::Minus => Some((Unary::Minus, level::UNARY)),
            Token::Plus => Some((Unary::Plus, level::UNARY)),
            _ => None,
        };
        if let Some((operator, level)) = unary {
            self.advance();
            let mut value = self.at_level(level).await;
            if matches!(operator, Unary::Minus | Unary::Plus) {
                // One sign replaces a plus after it, as in SQLite: `-(+0.0)` is -0.0.
                let growing = self.tree.borrow();
                if let Some(Expr::Unary(Unary::Plus, inner)) =
                    growing.tree.exprs.get(value.0 as usize)
                {
                    value = *inner;
                }
            }
            return if operator == Unary::Minus {
                self.negate(start, value)
            } else {
                self.add(start, Expr::Unary(operator, value))
            };
        }
        let expr = match token {
            Token::Variable => {
                let parameter = self.parameter()?;
                self.advance();
                parameter
            }
            Token::Open => {
                self.advance();
                if self.starts_select() {
                    let select = self.select().await;
                    self.expect(Token::Close)?;
                    Expr::Subquery(select)
                } else {
                    let mut values = self.exprs().await?;
                    self.expect(Token::Close)?;
                    if values.len() == 1
                        && let Some(only) = values.pop()
                    {
                        return Ok(only);
                    }
                    Expr::Row(values)
                }
            }
            Token::Word(Keyword::Cast) => {
                self.advance();
                self.expect(Token::Open)?;
                let value = self.expr().await?;
                self.expect_word(Keyword::As)?;
                let type_name = self.type_name()?;
                self.expect(Token::Close)?;
                Expr::Cast(value, type_name)
            }
            Token::Word(Keyword::Exists) => {
                self.advance();
                Expr::Exists(self.select_in_brackets().await?)
            }
            Token::Word(Keyword::Case) => {
                self.advance();
                self.case().await?
            }
            Token::Word(Keyword::Raise) => {
                self.advance();
                self.raise().await?
            }
            _ => self.column_or_call().await?,
        };
        self.add(start, expr)
    }

    async fn case(&self) -> Result<Expr> {
        let mut value = None;
        if !self.is(word(Keyword::When)) {
            value = Some(self.expr().await?);
        }
        let mut branches = Vec::new();
        self.expect_word(Keyword::When)?;
        loop {
            let when = self.expr().await?;
            self.expect_word(Keyword::Then)?;
            branches.push((when, self.expr().await?));
            if !self.eat_word(Keyword::When) {
                break;
            }
        }
        let mut otherwise = None;
        if self.eat_word(Keyword::Else) {
            otherwise = Some(self.expr().await?);
        }
        self.expect_word(Keyword::End)?;
        Ok(Expr::Case {
            value,
            branches,
            otherwise,
        })
    }

    async fn raise(&self) -> Result<Expr> {
        self.expect(Token::Open)?;
        let what = match self.token() {
            Token::Word(Keyword::Ignore) => Conflict::Ignore,
            Token::Word(Keyword::Rollback) => Conflict::Rollback,
            Token::Word(Keyword::Abort) => Conflict::Abort,
            Token::Word(Keyword::Fail) => Conflict::Fail,
            _ => return Err(self.unexpected()),
        };
        self.advance();
        let mut message = None;
        if what != Conflict::Ignore {
            self.expect(Token::Comma)?;
            message = Some(self.expr().await?);
        }
        self.expect(Token::Close)?;
        Ok(Expr::Raise(what, message))
    }

    async fn column_or_call(&self) -> Result<Expr> {
        let is_string = self.is(Token::String);
        let first = self.name()?;
        if !is_string && self.eat(Token::Open) {
            return self.call(first).await;
        }
        let mut names = [None, None, Some(first)];
        for _ in 0..2 {
            if self.eat(Token::Dot) {
                names.rotate_left(1);
                names[2] = Some(self.name()?);
            }
        }
        match names {
            [schema, table, Some(column)] => Ok(Expr::Column {
                schema,
                table,
                column,
            }),
            _ => Err(self.unexpected()),
        }
    }

    /// A call, after its opening bracket.
    async fn call(&self, name: Name) -> Result<Expr> {
        let mut call = Call {
            name,
            distinct: false,
            arguments: None,
            order_by: Vec::new(),
            filter: None,
            over: None,
        };
        if self.eat(Token::Star) {
            self.expect(Token::Close)?;
        } else {
            call.distinct = self.distinct();
            let mut arguments = Vec::new();
            if !self.is(Token::Close) && !self.is(word(Keyword::Order)) {
                arguments = self.exprs().await?;
                self.check_arguments(&arguments)?;
            }
            call.arguments = Some(arguments);
            call.order_by = self.order_by().await?;
            self.expect(Token::Close)?;
        }
        if self.eat_word(Keyword::Filter) {
            self.expect(Token::Open)?;
            self.expect_word(Keyword::Where)?;
            call.filter = Some(self.expr().await?);
            self.expect(Token::Close)?;
        }
        if self.eat_word(Keyword::Over) {
            call.over = Some(if self.is(Token::Open) {
                Over::Window(self.window().await?)
            } else {
                Over::Named(self.name()?)
            });
        }
        Ok(Expr::Call(Box::new(call)))
    }

    fn distinct(&self) -> bool {
        let distinct = self.eat_word(Keyword::Distinct);
        if !distinct {
            self.eat_word(Keyword::All);
        }
        distinct
    }

    /// `ORDER BY …` or nothing.
    async fn order_by(&self) -> Result<Vec<Ordering>> {
        if !self.eat_word(Keyword::Order) {
            return Ok(Vec::new());
        }
        self.expect_word(Keyword::By)?;
        self.orderings().await
    }

    pub(crate) async fn orderings(&self) -> Result<Vec<Ordering>> {
        let mut terms = Vec::new();
        loop {
            let expr = self.expr().await?;
            let descending = self.descending();
            let mut nulls_first = None;
            if self.eat_word(Keyword::Nulls) {
                let first = self.eat_word(Keyword::First);
                if !first {
                    self.expect_word(Keyword::Last)?;
                }
                nulls_first = Some(first);
            }
            terms.push(Ordering {
                expr,
                descending,
                nulls_first,
            });
            if !self.eat(Token::Comma) {
                return Ok(terms);
            }
        }
    }

    /// `(…)` of a window.
    async fn window(&self) -> Result<Window> {
        use Keyword::{Groups, Partition, Range, Rows};
        self.expect(Token::Open)?;
        let mut window = Window::default();
        if is_name(self.token())
            && !matches!(self.token(), Token::Word(Partition | Range | Rows | Groups))
        {
            window.base = Some(self.name()?);
        }
        if self.eat_word(Partition) {
            self.expect_word(Keyword::By)?;
            window.partition_by = self.exprs().await?;
        }
        window.order_by = self.order_by().await?;
        let unit = match self.token() {
            Token::Word(Range) => Some(FrameUnit::Range),
            Token::Word(Rows) => Some(FrameUnit::Rows),
            Token::Word(Groups) => Some(FrameUnit::Groups),
            _ => None,
        };
        if let Some(unit) = unit {
            self.advance();
            window.frame = Some(self.frame(unit).await?);
        }
        self.expect(Token::Close)?;
        Ok(window)
    }

    async fn frame(&self, unit: FrameUnit) -> Result<Frame> {
        let mut end = Bound::CurrentRow;
        let start;
        if self.eat_word(Keyword::Between) {
            start = self.bound(Keyword::Preceding).await?;
            self.expect_word(Keyword::And)?;
            end = self.bound(Keyword::Following).await?;
        } else {
            start = self.bound(Keyword::Preceding).await?;
        }
        if matches!(
            (start, end),
            (Bound::CurrentRow, Bound::Preceding(_))
                | (Bound::Following(_), Bound::Preceding(_) | Bound::CurrentRow)
        ) {
            return Err(self.invalid("a frame that ends before it starts"));
        }
        let mut exclude = None;
        if self.eat_word(Keyword::Exclude) {
            exclude = Some(if self.eat_word(Keyword::No) {
                self.expect_word(Keyword::Others)?;
                Exclude::NoOthers
            } else if self.eat_word(Keyword::Current) {
                self.expect_word(Keyword::Row)?;
                Exclude::CurrentRow
            } else if self.eat_word(Keyword::Group) {
                Exclude::Group
            } else {
                self.expect_word(Keyword::Ties)?;
                Exclude::Ties
            });
        }
        Ok(Frame {
            unit,
            start,
            end,
            exclude,
        })
    }

    /// One end of a frame, where `UNBOUNDED` goes one way only.
    async fn bound(&self, unbounded: Keyword) -> Result<Bound> {
        if self.eat_word(Keyword::Unbounded) {
            self.expect_word(unbounded)?;
            return Ok(Bound::Unbounded);
        }
        if self.eat_word(Keyword::Current) {
            self.expect_word(Keyword::Row)?;
            return Ok(Bound::CurrentRow);
        }
        let offset = self.expr().await?;
        if self.eat_word(Keyword::Preceding) {
            return Ok(Bound::Preceding(offset));
        }
        self.expect_word(Keyword::Following)?;
        Ok(Bound::Following(offset))
    }

    /// `WITH …` or nothing.
    pub(crate) async fn with(&self) -> Result<Option<With>> {
        if !self.eat_word(Keyword::With) {
            return Ok(None);
        }
        let recursive = self.eat_word(Keyword::Recursive);
        let mut tables = Vec::new();
        loop {
            let before = self.common_tables.get();
            if before >= self.options.common_tables {
                return Err(self.limit("common table expressions"));
            }
            self.common_tables.set(before.saturating_add(1));
            let name = self.name()?;
            let columns = self.names_opt()?;
            self.expect_word(Keyword::As)?;
            let materialized = if self.eat_word(Keyword::Not) {
                self.expect_word(Keyword::Materialized)?;
                Some(false)
            } else {
                self.eat_word(Keyword::Materialized).then_some(true)
            };
            tables.push(CommonTable {
                name,
                columns,
                materialized,
                select: self.select_in_brackets().await?,
            });
            if !self.eat(Token::Comma) {
                return Ok(Some(With { recursive, tables }));
            }
        }
    }

    async fn read_select(&self) -> Result<SelectId> {
        let with = self.with().await?;
        self.select_after(with).await
    }

    /// A query after its `WITH`.
    pub(crate) async fn select_after(&self, with: Option<With>) -> Result<SelectId> {
        let first = self.core().await?;
        let mut select = Select {
            with,
            first,
            rest: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
        };
        // SQLite does not count a list of values that comes last.
        let mut many = false;
        loop {
            let last = select.rest.last().map_or(&select.first, |(_, core)| core);
            let is_query = matches!(last, Core::Query(_));
            if is_query {
                select.order_by = self.order_by().await?;
                self.limit_clause(&mut select).await?;
            }
            let compound = match self.token() {
                Token::Word(Keyword::Union) => Compound::Union,
                Token::Word(Keyword::Intersect) => Compound::Intersect,
                Token::Word(Keyword::Except) => Compound::Except,
                _ => break,
            };
            if !select.order_by.is_empty() || select.limit.is_some() {
                return Err(self.invalid("ORDER BY and LIMIT come after the last part of a query"));
            }
            self.advance();
            let compound = if compound == Compound::Union && self.eat_word(Keyword::All) {
                Compound::UnionAll
            } else {
                compound
            };
            many |= select.rest.len().saturating_add(2) > self.options.compound;
            select.rest.push((compound, self.core().await?));
            if many {
                return Err(self.limit("parts of a query"));
            }
        }
        self.add_select(select)
    }

    async fn limit_clause(&self, select: &mut Select) -> Result<()> {
        if self.eat_word(Keyword::Limit) {
            let first = self.expr().await?;
            select.limit = Some(first);
            if self.eat_word(Keyword::Offset) {
                select.offset = Some(self.expr().await?);
            } else if self.eat(Token::Comma) {
                select.offset = Some(first);
                select.limit = Some(self.expr().await?);
            }
        }
        Ok(())
    }

    async fn core(&self) -> Result<Core> {
        if self.eat_word(Keyword::Values) {
            let mut rows = Vec::new();
            loop {
                self.expect(Token::Open)?;
                rows.push(self.exprs().await?);
                self.expect(Token::Close)?;
                if !self.eat(Token::Comma) {
                    return Ok(Core::Values(rows));
                }
            }
        }
        self.expect_word(Keyword::Select)?;
        let mut query = Box::new(Query {
            distinct: self.distinct(),
            columns: self.result_columns().await?,
            from: self.after_from().await,
            filter: self.filter().await?,
            group_by: Vec::new(),
            having: None,
            windows: Vec::new(),
        });
        if self.eat_word(Keyword::Group) {
            self.expect_word(Keyword::By)?;
            query.group_by = self.exprs().await?;
        }
        if self.eat_word(Keyword::Having) {
            query.having = Some(self.expr().await?);
        }
        if self.eat_word(Keyword::Window) {
            loop {
                let name = self.name()?;
                self.expect_word(Keyword::As)?;
                query.windows.push((name, self.window().await?));
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        Ok(Core::Query(query))
    }

    /// `WHERE …` or nothing.
    pub(crate) async fn filter(&self) -> Result<Option<ExprId>> {
        if self.eat_word(Keyword::Where) {
            Ok(Some(self.expr().await?))
        } else {
            Ok(None)
        }
    }

    /// `FROM …` or nothing.
    pub(crate) async fn after_from(&self) -> Option<FromId> {
        if self.eat_word(Keyword::From) {
            Some(self.from().await)
        } else {
            None
        }
    }

    /// The columns after `SELECT` or `RETURNING`.
    pub(crate) async fn result_columns(&self) -> Result<Vec<ResultColumn>> {
        use Keyword::{Cast, CurrentDate, CurrentTime, CurrentTimestamp, Raise};
        let mut columns = Vec::new();
        loop {
            let special = matches!(
                self.token(),
                Token::Word(Cast | CurrentDate | CurrentTime | CurrentTimestamp | Raise)
            );
            let second = self.second();
            if self.eat(Token::Star) {
                columns.push(ResultColumn::All);
            } else if is_name(self.token())
                && !special
                && second.token == Token::Dot
                && self.after(second.end).token == Token::Star
            {
                let table = self.take_name();
                self.advance();
                self.advance();
                columns.push(ResultColumn::AllOf(table));
            } else {
                let start = self.start();
                let expr = self.expr().await?;
                let at = start..self.end();
                let alias = self.alias()?;
                columns.push(ResultColumn::Expr { expr, alias, at });
            }
            if !self.eat(Token::Comma) {
                return Ok(columns);
            }
        }
    }

    async fn read_from(&self) -> Result<FromId> {
        let mut sources = Vec::new();
        let mut join = Join::default();
        loop {
            let kind = if self.eat(Token::Open) {
                let kind = if self.starts_select() {
                    SourceKind::Select(self.select().await)
                } else {
                    SourceKind::Nested(self.from().await)
                };
                self.expect(Token::Close)?;
                kind
            } else {
                let name = self.object_name()?;
                if self.eat(Token::Open) {
                    SourceKind::Function(name, self.arguments().await?)
                } else {
                    SourceKind::Table(name, None)
                }
            };
            let mut source = Source {
                join,
                kind,
                alias: self.alias()?,
                on: None,
                using: Vec::new(),
            };
            if let SourceKind::Table(_, indexed) = &mut source.kind {
                *indexed = self.indexed()?;
            }
            let first = sources.is_empty();
            if first && matches!(self.token(), Token::Word(Keyword::On | Keyword::Using)) {
                return Err(self.invalid("ON and USING need a JOIN before them"));
            }
            if self.eat_word(Keyword::On) {
                source.on = Some(self.expr().await?);
            } else if self.eat_word(Keyword::Using) {
                source.using = self.names()?;
            }
            sources.push(source);
            match self.join()? {
                Some(next) => join = next,
                None => return self.add_from(sources),
            }
        }
    }

    /// What stands between two tables, if there is another one.
    fn join(&self) -> Result<Option<Join>> {
        let mut join = Join::default();
        if self.eat(Token::Comma) || self.eat_word(Keyword::Join) {
            return Ok(Some(join));
        }
        if !matches!(self.token(), Token::Word(first) if first.class() == Class::Join) {
            return Ok(None);
        }
        let (mut inner, mut outer) = (false, false);
        // The first of up to three words must be one of these. After it any name
        // may stand, as far as the grammar goes.
        for _ in 0..3 {
            if self.is(word(Keyword::Join)) {
                break;
            }
            match self.token() {
                Token::Word(Keyword::Natural) => join.natural = true,
                Token::Word(Keyword::Left) => join.left = true,
                Token::Word(Keyword::Right) => join.right = true,
                Token::Word(Keyword::Full) => (join.left, join.right) = (true, true),
                Token::Word(Keyword::Outer) => outer = true,
                Token::Word(Keyword::Inner) => inner = true,
                Token::Word(Keyword::Cross) => join.cross = true,
                token if is_name(token) => return Err(self.invalid("an unknown kind of join")),
                _ => return Err(self.unexpected()),
            }
            self.advance();
        }
        self.expect_word(Keyword::Join)?;
        let sided = join.left || join.right;
        if (outer && !sided) || ((inner || join.cross) && sided) {
            return Err(self.invalid("an unknown kind of join"));
        }
        Ok(Some(join))
    }

    pub(crate) fn indexed(&self) -> Result<Option<IndexedBy>> {
        if self.eat_word(Keyword::Indexed) {
            self.expect_word(Keyword::By)?;
            return Ok(Some(IndexedBy::Index(self.name()?)));
        }
        if self.eat_word(Keyword::Not) {
            self.expect_word(Keyword::Indexed)?;
            return Ok(Some(IndexedBy::None));
        }
        Ok(None)
    }
}
