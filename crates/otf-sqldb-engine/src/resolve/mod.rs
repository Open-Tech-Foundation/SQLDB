//! Settles the names of a statement: which table, column or function each is, and
//! whether the host allows it.
//!
//! A part that holds others, such as a query in an expression, asks for them with
//! [`Resolver::nested`] and waits. [`Resolver::run`] keeps the parts that wait in
//! a list, so nothing recurses, and one count limits expressions, subqueries,
//! common table expressions and views alike.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as Wake, Poll, Waker};

use otf_sqldb_syntax::{self as syntax, Conflict, Name, Parsed, Statement, Tree};

use crate::error::{Error, ErrorKind, Result};
use crate::listing::{CHECKS, Lister};
use crate::policy::{Access, Action, AllowAll, Inside, Policy};
use crate::resolved::{
    Expr, ExprId, FiredId, Fixed, Join, Query, QueryId, Resolved, Source, SourceId, Write, WriteId,
    WriteKind,
};
use crate::schema::Schema;
use crate::table::Table;
pub use keys::ForeignKeys;
pub(crate) use keys::replaces;
pub(crate) use notes::{Meaning, Note, Object, notes};
use schema::{Job, Known};
use scope::{Scope, ScopeId, SourceNames, With, WithId};

mod expr;
mod from;
mod keys;
mod notes;
pub(crate) mod query;
mod schema;
mod scope;
mod write;

/// The most that a query may have.
#[derive(Debug, Clone, Copy)]
pub struct QueryLimits {
    /// Expressions, subqueries, common table expressions and views inside each
    /// other, all together.
    pub nesting: usize,
    /// Columns of a result.
    pub columns: usize,
    /// Tables in a join.
    pub tables: usize,
    /// Nodes of the resolved query, beyond one for each byte of its text. Views
    /// and common table expressions are copied where they are used, so a short
    /// text can ask for a very large query.
    pub expanded: usize,
    /// Instructions of its program.
    pub instructions: usize,
    /// Not a limit, but as much a part of what a statement may do.
    pub foreign_keys: ForeignKeys,
    /// Whether a trigger can set off itself, and rows that others replace set off
    /// triggers for `DELETE`. Neither is so in SQLite, unless it is told.
    pub recursive_triggers: bool,
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            nesting: 1000,
            columns: 2000,
            tables: 64,
            expanded: 1_000_000,
            instructions: 10_000_000,
            foreign_keys: ForeignKeys::On,
            recursive_triggers: false,
        }
    }
}

impl QueryLimits {
    /// Low limits, for SQL from someone who is not trusted.
    #[must_use]
    pub fn untrusted() -> Self {
        Self {
            nesting: 100,
            columns: 100,
            tables: 8,
            expanded: 25_000,
            instructions: 25_000,
            foreign_keys: ForeignKeys::On,
            recursive_triggers: false,
        }
    }
}

/// Settles the names of a query, or of a statement that writes, with the triggers
/// it can set off and what the definitions of its tables calculate.
///
/// For any other statement it only asks `policy`.
///
/// # Errors
///
/// When a name is unknown or ambiguous, something is not allowed where it stands,
/// `policy` refuses, a limit is passed, or the statement is of another kind.
pub fn resolve(
    parsed: &Parsed,
    sql: &str,
    schema: &Schema,
    policy: &dyn Policy,
    limits: &QueryLimits,
) -> Result<Resolved> {
    let most = limits.expanded.saturating_add(sql.len());
    let resolver = Resolver::new(schema, policy, limits, most, Purpose::Run);
    let context = Context::first(&parsed.tree, sql);
    let first = match &parsed.statement {
        Statement::Select(select) => Request::Query(context, *select, None),
        Statement::Insert(insert) => Request::Write(context, Writing::Insert(insert)),
        Statement::Update(update) => Request::Write(context, Writing::Update(update)),
        Statement::Delete(delete) => Request::Write(context, Writing::Delete(delete)),
        other => {
            resolver.ask(context, other)?;
            let what = "statements that neither query nor write, for now";
            return Err(ErrorKind::Unsupported(what.into()).into());
        }
    };
    let (query, write, names) = match resolver.run(first)? {
        Answer::Query(query, names) => (Some(query), None, names.shown),
        Answer::Write(write, names) => (None, Some(write), names),
        _ => return Err(ErrorKind::Limit("nesting").into()),
    };
    let mut out = resolver.finish()?;
    out.root = query;
    out.root_write = write;
    out.names = names;
    Ok(out)
}

/// A query of a view, only to know its columns, and their names. Takes the work it needs
/// from what is `left`.
pub(crate) fn resolve_view(
    parsed: &Parsed,
    sql: &str,
    schema: &Schema,
    limits: &QueryLimits,
    left: &mut usize,
) -> Result<(Resolved, Vec<Box<str>>)> {
    let Statement::Select(select) = parsed.statement else {
        return Err(ErrorKind::Internal("no query".into()).into());
    };
    let resolver = Resolver::new(schema, &AllowAll, limits, *left, Purpose::Describe);
    let first = Request::Query(Context::first(&parsed.tree, sql), select, None);
    let answer = resolver.run(first);
    let spent = resolver.state.borrow().spent;
    *left = left.saturating_sub(spent);
    let Answer::Query(query, names) = answer? else {
        return Err(ErrorKind::Limit("nesting").into());
    };
    let mut out = resolver.state.into_inner().out;
    out.root = Some(query);
    Ok((out, names.settled))
}

/// What it takes to check a foreign key again. `None` if there is no such key.
pub(crate) fn later(
    later: &crate::machine::Later,
    schema: &Schema,
    limits: &QueryLimits,
) -> Result<Option<Resolved>> {
    let resolver = Resolver::new(schema, &AllowAll, limits, limits.expanded, Purpose::Run);
    let Some(table) = schema.table(&later.child) else {
        return Ok(None);
    };
    if table.foreign_keys.len() <= later.key {
        return Ok(None);
    }
    match resolver.link(table, later.key, |link| link.checked = true) {
        Ok(()) => {}
        // The parent was dropped, or made anew without the key.
        Err(Error {
            kind: ErrorKind::NoSuch { .. } | ErrorKind::Invalid(_),
            ..
        }) => resolver.link_lost(table, later.key, &later.parent)?,
        Err(error) => return Err(error),
    }
    resolver.finish().map(Some)
}

/// Whether the value of a pragma only says what it is about.
fn is_about(pragma: &str) -> bool {
    Lister::named(pragma).is_some() || CHECKS.contains(&pragma)
}

/// Asks whether a statement may run that has no names to settle, such as `BEGIN`.
///
/// # Errors
///
/// When `policy` refuses.
pub fn permit(parsed: &Parsed, sql: &str, policy: &dyn Policy) -> Result<()> {
    let limits = QueryLimits::default();
    let schema = Schema::empty()?;
    let resolver = Resolver::new(&schema, policy, &limits, 0, Purpose::Run);
    resolver.ask(Context::first(&parsed.tree, sql), &parsed.statement)
}

/// Settles the names in the definition of a new table, or in that of a new index and
/// those that the table had. An error says what is wrong with it.
pub(crate) fn definition(
    schema: &Schema,
    table: &Arc<Table>,
    index: Option<usize>,
    limits: &QueryLimits,
) -> Result<Resolved> {
    let most = limits.expanded.saturating_add(table.definition.sql.len());
    let purpose = Purpose::Define(index);
    let resolver = Resolver::new(schema, &AllowAll, limits, most, purpose);
    resolver.writes_to(table, index.is_none())?;
    let done = resolver.finish();
    if index.is_none() {
        done.map_err(unwritten)
    } else {
        done
    }
}

/// The error for a definition that is not in the file yet: nothing is damaged.
pub(crate) fn unwritten(mut error: Error) -> Error {
    if let ErrorKind::Schema { why, .. } = &mut error.kind {
        error.kind = ErrorKind::Invalid(std::mem::take(why));
    }
    error
}

/// Settles the names in all that a table's definition says about its rows.
pub(crate) fn own_expressions(
    schema: &Schema,
    table: &Arc<Table>,
    limits: &QueryLimits,
) -> Result<Resolved> {
    let most = limits.expanded.saturating_add(table.definition.sql.len());
    let resolver = Resolver::new(schema, &AllowAll, limits, most, Purpose::Run);
    resolver.writes_to(table, true)?;
    resolver.finish()
}

/// What it takes to check foreign keys: those of one table, or all.
pub(crate) fn links(
    schema: &Schema,
    only: Option<&Arc<Table>>,
    limits: &QueryLimits,
) -> Result<Resolved> {
    let resolver = Resolver::new(schema, &AllowAll, limits, limits.expanded, Purpose::Run);
    for table in schema.tables() {
        if only.is_some_and(|only| only.name != table.name) {
            continue;
        }
        for (place, key) in table.foreign_keys.iter().enumerate() {
            resolver.spend(1)?;
            if schema.table(&key.table).is_some() {
                resolver.link(table, place, |link| link.checked = true)?;
            } else {
                resolver.link_orphan(table, place)?;
            }
        }
    }
    resolver.finish()
}

/// What it takes to remove all rows of a table that is to be dropped: no triggers
/// run, and foreign keys that make no sense are left alone.
pub(crate) fn emptying(
    schema: &Schema,
    table: &Arc<Table>,
    limits: &QueryLimits,
) -> Result<Resolved> {
    let resolver = Resolver::new(schema, &AllowAll, limits, limits.expanded, Purpose::Drop);
    let (target, _) = resolver.table_scope(table)?;
    resolver.writes_to(table, false)?;
    resolver.keys(table, keys::Change::Delete)?;
    let mut out = resolver.finish()?;
    out.root_write = Some(WriteId(number(out.writes.len())?));
    out.writes.push(Write {
        target,
        conflict: None,
        kind: WriteKind::Delete { filter: None },
        returning: None,
        triggers: Vec::new(),
        replaced: Vec::new(),
    });
    Ok(out)
}

/// What names are settled for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// To run a statement.
    Run,
    /// To see whether a new table makes sense, or a new index at this place.
    Define(Option<usize>),
    /// To empty a table that goes.
    Drop,
    /// To know the columns of a view.
    Describe,
    /// To know what the names in the schema stand for. What a statement would set off is
    /// left alone, and whether it would fail for another reason.
    Names,
}

/// Where a part of a statement stands.
#[derive(Clone, Copy)]
struct Context<'a> {
    tree: &'a Tree,
    sql: &'a str,
    /// The innermost names it sees.
    scope: Option<ScopeId>,
    /// The innermost common table expressions.
    with: Option<WithId>,
    /// The part of the schema it is in, by its place among those met so far.
    inside: Option<usize>,
    /// In a trigger, the rows that set it off.
    rows: Option<Rows>,
    /// In a trigger, what the `OR` of the statement that set it off says.
    or: Option<Conflict>,
    /// Whether the host is not asked, as the statement does not read this.
    quiet: bool,
    /// Whether it is new to the schema, where old definitions may have strings in
    /// double quotes.
    strict: bool,
    /// Whether it is only looked at, so that what it uses need not be there.
    still: bool,
    rule: Rule,
}

impl<'a> Context<'a> {
    /// That of a whole statement.
    fn first(tree: &'a Tree, sql: &'a str) -> Self {
        Self {
            tree,
            sql,
            scope: None,
            with: None,
            inside: None,
            rows: None,
            or: None,
            quiet: false,
            strict: false,
            still: false,
            rule: Rule::Free,
        }
    }
}

/// The rows a trigger can use.
#[derive(Clone, Copy)]
struct Rows {
    old: Option<SourceId>,
    new: Option<SourceId>,
}

/// What may stand in an expression, by where it is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// Anything.
    Free,
    Check,
    Default,
    Generated,
    /// A value in an index.
    Index,
    /// The condition of a partial index.
    Filter,
}

impl Rule {
    fn place(self) -> &'static str {
        match self {
            Self::Free => "statements",
            Self::Check => "CHECK constraints",
            Self::Default => "default values",
            Self::Generated => "generated columns",
            Self::Index => "index expressions",
            Self::Filter => "partial index WHERE clauses",
        }
    }

    /// Whether the value must be the same each time.
    fn is_fixed(self) -> bool {
        matches!(self, Self::Generated | Self::Index | Self::Filter)
    }

    /// What a function that can ask for the time is told.
    fn fixed(self) -> Fixed {
        match self {
            Self::Free | Self::Default => Fixed::No,
            Self::Check => Fixed::Check,
            Self::Generated => Fixed::Generated,
            Self::Index | Self::Filter => Fixed::Index,
        }
    }
}

/// A statement that writes.
#[derive(Clone, Copy)]
enum Writing<'a> {
    Insert(&'a syntax::Insert),
    Update(&'a syntax::Update),
    Delete(&'a syntax::Delete),
}

/// A part to resolve.
enum Request<'a> {
    Expr(Context<'a>, syntax::ExprId),
    /// Perhaps the body of a common table expression.
    Query(Context<'a>, syntax::SelectId, Option<(WithId, usize)>),
    /// Joins in brackets.
    From(Context<'a>, syntax::FromId),
    Write(Context<'a>, Writing<'a>),
    Job(Job<'a>),
}

/// What a part became.
enum Answer {
    Expr(ExprId),
    Query(QueryId, ResultNames),
    From(ScopeId, Vec<Join>),
    Write(WriteId, Vec<Box<str>>),
    Done,
}

/// The names of the columns of a query, which differ by who asks.
#[derive(Default)]
struct ResultNames {
    /// For the host.
    shown: Vec<Box<str>>,
    /// For a query around it.
    written: Vec<Box<str>>,
    /// For the users of a view.
    settled: Vec<Box<str>>,
}

/// All that grows while a statement is resolved.
#[derive(Default)]
struct State<'a> {
    out: Resolved,
    /// The names of each source of `out`.
    names: Vec<SourceNames>,
    scopes: Vec<Scope<'a>>,
    withs: Vec<With<'a>>,
    /// The parts of the schema met so far, each with the one it is in.
    insides: Vec<(Inside<'a>, Option<usize>)>,
    /// What is still to be done, and what was asked for: a table, a part of it, and
    /// whether quietly.
    jobs: VecDeque<Job<'a>>,
    asked: BTreeSet<(Box<str>, usize, bool)>,
    /// Triggers and tables met so far, by their names in lower case. A trigger is
    /// another one for each `OR` outside.
    fired: BTreeMap<(Box<str>, Option<u8>), FiredId>,
    tables: BTreeMap<Box<str>, Known>,
    /// The scopes that names were found in, one after another.
    found: Vec<ScopeId>,
    /// While `RETURNING` is resolved, the table that the statement changes, and how
    /// often it was met there. A query that reads it depends on the row.
    changing: Option<Box<str>>,
    met: usize,
    /// The text whose names are noted, by where it is in memory, and those so far.
    noting: Option<*const u8>,
    notes: BTreeSet<Note>,
    spent: usize,
}

struct Resolver<'a> {
    schema: &'a Schema,
    policy: &'a dyn Policy,
    limits: QueryLimits,
    purpose: Purpose,
    /// The most nodes.
    most: usize,
    state: RefCell<State<'a>>,
    request: Cell<Option<Slot<'a>>>,
    /// How many parts wait for others.
    depth: Cell<usize>,
}

/// What a part asks for, or gets.
enum Slot<'a> {
    Request(Request<'a>),
    Answer(Answer),
}

type Task<'t> = Pin<Box<dyn Future<Output = Result<Answer>> + 't>>;

impl<'a> Resolver<'a> {
    fn new(
        schema: &'a Schema,
        policy: &'a dyn Policy,
        limits: &QueryLimits,
        most: usize,
        purpose: Purpose,
    ) -> Self {
        Resolver {
            schema,
            policy,
            limits: *limits,
            purpose,
            most,
            state: RefCell::default(),
            request: Cell::new(None),
            depth: Cell::new(0),
        }
    }

    /// Resolves what the schema adds.
    fn finish(self) -> Result<Resolved> {
        loop {
            let job = self.state.borrow_mut().jobs.pop_front();
            let Some(job) = job else { break };
            self.run(Request::Job(job))?;
        }
        let mut out = self.state.into_inner().out;
        if out.links.len() > 1 {
            // The newest acts first, as in SQLite.
            let places = (0_usize..).zip(self.schema.tables());
            let places: BTreeMap<_, _> = places.map(|(at, table)| (&*table.name, at)).collect();
            out.links.sort_by_key(|link| {
                let place = places.get(&*link.child.name).copied();
                std::cmp::Reverse((place, link.key))
            });
        }
        schema::check_loops(&out)?;
        Ok(out)
    }

    /// Resolves a part and all that is nested in it.
    fn run(&self, first: Request<'a>) -> Result<Answer> {
        let mut wake = Wake::from_waker(Waker::noop());
        let before = self.depth.get();
        let mut tasks: Vec<Task<'_>> = vec![Box::pin(self.part(first))];
        while let Some(task) = tasks.last_mut() {
            match task.as_mut().poll(&mut wake) {
                Poll::Ready(answer) => {
                    let answer = answer?;
                    tasks.pop();
                    if tasks.is_empty() {
                        self.depth.set(before);
                        return Ok(answer);
                    }
                    self.request.set(Some(Slot::Answer(answer)));
                }
                Poll::Pending => {
                    let depth = before.saturating_add(tasks.len());
                    // A part waits for nothing but a request it made.
                    let Some(Slot::Request(request)) = self.request.take() else {
                        break;
                    };
                    if depth > self.limits.nesting {
                        break;
                    }
                    self.depth.set(depth);
                    tasks.push(Box::pin(self.part(request)));
                }
            }
        }
        Err(ErrorKind::Limit("nesting").into())
    }

    async fn part(&self, request: Request<'a>) -> Result<Answer> {
        match request {
            Request::Expr(context, id) => Ok(Answer::Expr(self.expr_part(context, id).await?)),
            Request::Query(context, id, common) => {
                let (query, names) = self.query_part(context, id, common).await?;
                Ok(Answer::Query(query, names))
            }
            Request::From(context, id) => {
                let (scope, joins) = self.nested_from(context, id).await?;
                Ok(Answer::From(scope, joins))
            }
            Request::Write(context, what) => {
                let (write, names) = self.write(context, what).await?;
                Ok(Answer::Write(write, names))
            }
            Request::Job(job) => {
                self.job(job).await?;
                Ok(Answer::Done)
            }
        }
    }

    /// Has a part resolved, and waits for it.
    async fn nested(&self, request: Request<'a>) -> Answer {
        self.request.set(Some(Slot::Request(request)));
        poll_fn(|_| match self.request.take() {
            Some(Slot::Answer(answer)) => Poll::Ready(answer),
            other => {
                self.request.set(other);
                Poll::Pending
            }
        })
        .await
    }

    async fn query(
        &self,
        context: Context<'a>,
        id: syntax::SelectId,
        common: Option<(WithId, usize)>,
    ) -> Result<(QueryId, ResultNames)> {
        if context.rule != Rule::Free {
            let why = format!("subqueries prohibited in {}", context.rule.place());
            return Err(self.invalid(context, None, why));
        }
        match self.nested(Request::Query(context, id, common)).await {
            Answer::Query(query, names) => Ok((query, names)),
            _ => Err(ErrorKind::Limit("nesting").into()),
        }
    }

    /// Counts nodes of the result.
    fn spend(&self, count: usize) -> Result<()> {
        let mut state = self.state.borrow_mut();
        state.spent = state.spent.saturating_add(count);
        if state.spent > self.most {
            return Err(ErrorKind::Limit("the size of the query with its views").into());
        }
        Ok(())
    }

    fn push(&self, expr: Expr) -> Result<ExprId> {
        self.spend(1)?;
        let mut state = self.state.borrow_mut();
        let out = &mut state.out;
        let id = ExprId(number(out.exprs.len())?);
        let collated = matches!(expr, Expr::Collate(..)) || out.collated_child(&expr).is_some();
        out.collated.push(collated);
        out.exprs.push(expr);
        Ok(id)
    }

    fn push_query(&self) -> Result<QueryId> {
        self.spend(1)?;
        let mut state = self.state.borrow_mut();
        let id = QueryId(number(state.out.queries.len())?);
        state.out.queries.push(Query::default());
        Ok(id)
    }

    /// Notes that a table or a view is read.
    fn meet(&self, name: &str) {
        let mut state = self.state.borrow_mut();
        if state.changing.as_deref() == Some(name) {
            state.met = state.met.saturating_add(1);
        }
    }

    /// How often `RETURNING` has read the table or view that changes.
    fn met(&self) -> usize {
        self.state.borrow().met
    }

    /// Changes a query that was pushed before.
    fn with_query(&self, id: QueryId, change: impl FnOnce(&mut Query)) {
        if let Some(query) = self.state.borrow_mut().out.queries.get_mut(id.0 as usize) {
            change(query);
        }
    }

    fn push_source(&self, source: Source, names: SourceNames) -> Result<SourceId> {
        self.spend(1)?;
        let mut state = self.state.borrow_mut();
        let id = SourceId(number(state.out.sources.len())?);
        state.out.sources.push(source);
        state.names.push(names);
        Ok(id)
    }

    /// Asks the host.
    fn check(&self, context: Context<'a>, action: Action<'_>) -> Result<()> {
        let inside = self.inside_of(context);
        if context.quiet || self.policy.allows(&Access { action, inside }) {
            return Ok(());
        }
        let what = match action {
            Action::ReadTable(table) => format!("reading {table}"),
            Action::ReadColumn { table, column } => format!("reading {table}.{column}"),
            Action::Call(function) => format!("calling {function}()"),
            Action::Insert(table) => format!("inserting into {table}"),
            Action::Update { table, column } => format!("updating {table}.{column}"),
            Action::Delete(table) => format!("deleting from {table}"),
            Action::ChangeSchema(name) => format!("changing the schema of {name}"),
            Action::Maintain(what) => what.into(),
            Action::Transaction => "controlling transactions".into(),
            Action::Pragma { name, .. } => format!("PRAGMA {name}"),
        };
        Err(self.fail(context, None, ErrorKind::Denied(what)))
    }

    /// Asks the host about a statement that has no names to settle.
    fn ask(&self, context: Context<'a>, statement: &Statement) -> Result<()> {
        let folded;
        let action = match statement {
            Statement::CreateTable(create) => Action::ChangeSchema(&create.name.name.text),
            Statement::CreateVirtualTable(create) => Action::ChangeSchema(&create.name.name.text),
            Statement::CreateIndex(create) => Action::ChangeSchema(&create.name.name.text),
            Statement::CreateView(create) => Action::ChangeSchema(&create.name.name.text),
            Statement::CreateTrigger(create) => Action::ChangeSchema(&create.name.name.text),
            Statement::Drop { name, .. } | Statement::AlterTable(name, _) => {
                Action::ChangeSchema(&name.name.text)
            }
            Statement::Begin(_)
            | Statement::Commit
            | Statement::Rollback(_)
            | Statement::Savepoint(_)
            | Statement::Release(_) => Action::Transaction,
            Statement::Pragma(name, value) => {
                folded = crate::table::folded(&name.name.text);
                Action::Pragma {
                    name: &folded,
                    value: value.is_some() && !is_about(&folded),
                }
            }
            Statement::Reindex(_) => Action::Maintain("REINDEX"),
            Statement::Analyze(_) => Action::Maintain("ANALYZE"),
            Statement::Vacuum(_) => Action::Maintain("VACUUM"),
            _ => return Ok(()),
        };
        self.check(context, action)
    }

    fn inside_of(&self, context: Context<'a>) -> Option<Inside<'a>> {
        let state = self.state.borrow();
        state
            .insides
            .get(context.inside?)
            .map(|(inside, _)| *inside)
    }

    /// An error about an expression, or about no one place.
    fn fail(&self, context: Context<'a>, at: Option<syntax::ExprId>, kind: ErrorKind) -> Error {
        let inside = self.inside_of(context);
        Error {
            kind,
            // Those in the schema are of its text, not the statement's.
            at: at
                .filter(|_| inside.is_none())
                .map(|at| context.tree.start(at)),
            inside: inside.map(|inside| inside.to_string().into()),
        }
    }

    fn fail_name(&self, context: Context<'a>, name: &Name, kind: ErrorKind) -> Error {
        let inside = self.inside_of(context);
        Error {
            kind,
            at: inside.is_none().then_some(name.at.start as usize),
            inside: inside.map(|inside| inside.to_string().into()),
        }
    }

    fn invalid(
        &self,
        context: Context<'a>,
        at: impl Into<Option<syntax::ExprId>>,
        why: impl Into<String>,
    ) -> Error {
        self.fail(context, at.into(), ErrorKind::Invalid(why.into()))
    }
}

fn number(count: usize) -> Result<u32> {
    u32::try_from(count).map_err(|_| ErrorKind::Limit("the size of the query").into())
}
