//! Settles the names of a statement: which table, column or function each is, and
//! whether the host allows it.
//!
//! A part that holds others, such as a query in an expression, asks for them with
//! [`Resolver::nested`] and waits. [`Resolver::run`] keeps the parts that wait in
//! a list, so nothing recurses, and one count limits expressions, subqueries,
//! common table expressions and views alike.

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::{Context as Wake, Poll, Waker};

use otf_sqldb_syntax::{self as syntax, Name, Parsed, Statement, Tree};

use crate::error::{Error, ErrorKind, Result};
use crate::policy::{Access, Action, Policy};
use crate::resolved::{Expr, ExprId, Join, Query, QueryId, Resolved, Source, SourceId};
use crate::schema::Schema;
use scope::{Scope, ScopeId, SourceNames, With, WithId};

mod expr;
mod from;
mod query;
mod scope;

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
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            nesting: 1000,
            columns: 2000,
            tables: 64,
            expanded: 1_000_000,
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
        }
    }
}

/// Settles the names of a query.
///
/// # Errors
///
/// When a name is unknown or ambiguous, something is not allowed where it stands,
/// `policy` refuses, a limit is passed, or the statement is no query.
pub fn resolve(
    parsed: &Parsed,
    sql: &str,
    schema: &Schema,
    policy: &dyn Policy,
    limits: &QueryLimits,
) -> Result<Resolved> {
    let Statement::Select(select) = &parsed.statement else {
        let what = "statements other than queries, for now";
        return Err(ErrorKind::Unsupported(what.into()).into());
    };
    let resolver = Resolver {
        schema,
        policy,
        limits: *limits,
        most: limits.expanded.saturating_add(sql.len()),
        state: RefCell::default(),
        request: Cell::new(None),
        depth: Cell::new(0),
    };
    let context = Context {
        tree: &parsed.tree,
        sql,
        scope: None,
        with: None,
        view: None,
    };
    let Answer::Query(root, names) = resolver.run(Request::Query(context, *select, None))? else {
        return Err(ErrorKind::Limit("nesting").into());
    };
    let mut out = resolver.state.into_inner().out;
    out.root = Some(root);
    out.names = names.shown;
    Ok(out)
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
    /// The view whose query it is in, by its place among those being expanded.
    view: Option<usize>,
}

/// A part to resolve.
enum Request<'a> {
    Expr(Context<'a>, syntax::ExprId),
    /// Perhaps the body of a common table expression.
    Query(Context<'a>, syntax::SelectId, Option<(WithId, usize)>),
    /// Joins in brackets.
    From(Context<'a>, syntax::FromId),
}

/// What a part became.
enum Answer {
    Expr(ExprId),
    Query(QueryId, ResultNames),
    From(ScopeId, Vec<Join>),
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
    /// The views being expanded, each with the one it is in.
    views: Vec<(&'a str, Option<usize>)>,
    /// The scopes that names were found in, one after another.
    found: Vec<ScopeId>,
    spent: usize,
}

struct Resolver<'a> {
    schema: &'a Schema,
    policy: &'a dyn Policy,
    limits: QueryLimits,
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
        let view = self.view_name(context);
        if self.policy.allows(&Access { action, view }) {
            return Ok(());
        }
        let what = match action {
            Action::ReadTable(table) => format!("reading {table}"),
            Action::ReadColumn { table, column } => format!("reading {table}.{column}"),
            Action::Call(function) => format!("calling {function}()"),
        };
        Err(self.fail(context, None, ErrorKind::Denied(what)))
    }

    fn view_name(&self, context: Context<'a>) -> Option<&'a str> {
        let state = self.state.borrow();
        state.views.get(context.view?).map(|(name, _)| *name)
    }

    /// An error about an expression, or about no one place.
    fn fail(&self, context: Context<'a>, at: Option<syntax::ExprId>, kind: ErrorKind) -> Error {
        let view = self.view_name(context);
        Error {
            kind,
            // Those in a view are of its text, not the statement's.
            at: at
                .filter(|_| view.is_none())
                .map(|at| context.tree.start(at)),
            view: view.map(Into::into),
        }
    }

    fn fail_name(&self, context: Context<'a>, name: &Name, kind: ErrorKind) -> Error {
        let view = self.view_name(context);
        Error {
            kind,
            at: view.is_none().then_some(name.at.start as usize),
            view: view.map(Into::into),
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
