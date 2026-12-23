//! Expressions.

use otf_sqldb_syntax::{
    self as syntax, Among, Binary, Call, ExprId as Written, FrameUnit, Literal, Matching, Name,
    Ordering, Over, Unary,
};

use super::scope::{Path, Within};
use super::{Answer, Context, Request, Resolver};
use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result};
use crate::functions::{Found, Function, FunctionKind, find};
use crate::policy::Action;
use crate::resolved::{
    Aggregate, Bound, Expr, ExprId, Frame, Key, Order, Window, collation, unknown_collation,
};
use crate::table::{is_truth, same_name};

/// A window as written, with what it takes from the one it is based on.
#[derive(Clone, Copy)]
pub(super) struct Defined<'a> {
    partition_by: &'a [Written],
    order_by: &'a [Ordering],
    frame: Option<&'a syntax::Frame>,
}

/// What `expr` is without the `COLLATE`s around it.
pub(super) fn uncollated(tree: &syntax::Tree, mut expr: Written) -> Written {
    while let syntax::Expr::Collate(inner, _) = tree.expr(expr) {
        expr = *inner;
    }
    expr
}

/// A `COLLATE` around a value.
pub(super) fn outer_collation(tree: &syntax::Tree, expr: Written) -> Option<&Name> {
    match tree.expr(expr) {
        syntax::Expr::Collate(_, name) => Some(name),
        _ => None,
    }
}

pub(super) fn order(key: Key, term: &Ordering) -> Order {
    let descending = term.descending == Some(true);
    Order {
        key,
        descending,
        nulls_first: term.nulls_first.unwrap_or(!descending),
    }
}

impl<'a> Resolver<'a> {
    /// Any expression, perhaps a row.
    pub(super) async fn expr(&self, context: Context<'a>, id: Written) -> Result<ExprId> {
        // Most have nothing below, and need no part of their own.
        match context.tree.expr(id) {
            syntax::Expr::Literal(literal) => self.push(Expr::Literal(literal.clone())),
            syntax::Expr::Now(now) => {
                self.must_be_fixed(context, id)?;
                self.push(Expr::Now(*now))
            }
            syntax::Expr::Parameter(number) => {
                if context.inside.is_some() {
                    let why = "parameters cannot stand in the schema";
                    return Err(self.invalid(context, id, why));
                }
                self.push(Expr::Parameter(*number))
            }
            syntax::Expr::Column {
                schema,
                table,
                column,
            } => {
                let path = Path {
                    schema: schema
                        .as_ref()
                        .map_or(Within::Any, |name| Within::Schema(&name.text)),
                    table: table.as_ref().map(|name| &*name.text),
                    column: &column.text,
                };
                self.name(context, id, path, column)
            }
            _ => match self.nested(Request::Expr(context, id)).await {
                Answer::Expr(expr) => Ok(expr),
                _ => Err(ErrorKind::Limit("nesting").into()),
            },
        }
    }

    /// Refuses what may differ each time, where the value must not.
    fn must_be_fixed(&self, context: Context<'a>, at: Written) -> Result<()> {
        if !context.rule.is_fixed() {
            return Ok(());
        }
        let place = context.rule.place();
        let why = format!("non-deterministic functions prohibited in {place}");
        Err(self.invalid(context, at, why))
    }

    pub(super) fn width(&self, expr: ExprId) -> usize {
        self.state.borrow().out.width(expr)
    }

    /// One value.
    pub(super) async fn scalar(&self, context: Context<'a>, id: Written) -> Result<ExprId> {
        let expr = self.expr(context, id).await?;
        let width = self.width(expr);
        if width == 1 {
            return Ok(expr);
        }
        let row = matches!(self.state.borrow().out.expr(expr), Expr::Row(_));
        Err(self.width_error(context, id, row, width, 1))
    }

    fn width_error(
        &self,
        context: Context<'a>,
        at: Written,
        row: bool,
        width: usize,
        expected: usize,
    ) -> crate::Error {
        if row {
            self.invalid(context, at, "row value misused")
        } else {
            let why = format!("sub-select returns {width} columns - expected {expected}");
            self.invalid(context, at, why)
        }
    }

    pub(super) async fn scalars(
        &self,
        context: Context<'a>,
        ids: &[Written],
    ) -> Result<Vec<ExprId>> {
        let mut values = Vec::with_capacity(ids.len().min(1000));
        for id in ids {
            values.push(self.scalar(context, *id).await?);
        }
        Ok(values)
    }

    /// Checks that two values can be compared.
    fn comparable(
        &self,
        context: Context<'a>,
        at: Written,
        left: ExprId,
        right: ExprId,
    ) -> Result<()> {
        if self.width(left) == self.width(right) {
            Ok(())
        } else {
            Err(self.invalid(context, at, "row value misused"))
        }
    }

    pub(super) async fn expr_part(&self, context: Context<'a>, id: Written) -> Result<ExprId> {
        use syntax::Expr as From;
        let tree = context.tree;
        let expr = match tree.expr(id) {
            From::Literal(_) | From::Now(_) | From::Parameter(_) | From::Column { .. } => {
                return self.expr(context, id).await;
            }
            From::Unary(operator, value) => {
                let value = self.scalar(context, *value).await?;
                match operator {
                    Unary::Not => Expr::Not(value),
                    Unary::BitNot => Expr::BitNot(value),
                    Unary::Minus => Expr::Minus(value),
                    Unary::Plus => Expr::Plus(value),
                }
            }
            From::Binary(operator, left, right) => {
                return self.binary(context, id, *operator, *left, *right).await;
            }
            From::Collate(value, name) => {
                let value = self.scalar(context, *value).await?;
                Expr::Collate(value, self.collate(context, name)?)
            }
            From::Matching {
                operator,
                negated,
                value,
                pattern,
                escape,
            } => {
                // The function has the pattern first.
                let mut written = vec![*pattern, *value];
                written.extend(escape);
                let name = match operator {
                    Matching::Like => "like",
                    Matching::Glob => "glob",
                    Matching::Regexp => "regexp",
                    Matching::Match => {
                        let kind = ErrorKind::Unsupported("MATCH".into());
                        return Err(self.fail(context, Some(id), kind));
                    }
                };
                let function = self.function(context, id, name, written.len())?;
                let values = self.scalars(context, &written).await?;
                let call = Expr::Call(function, values, context.rule.fixed());
                if !negated {
                    return self.push(call);
                }
                Expr::Not(self.push(call)?)
            }
            From::IsNull { value, negated } => Expr::IsNull {
                value: self.scalar(context, *value).await?,
                negated: *negated,
            },
            From::Between {
                negated,
                value,
                low,
                high,
            } => {
                let value = self.expr(context, *value).await?;
                let low = self.expr(context, *low).await?;
                let high = self.expr(context, *high).await?;
                self.comparable(context, id, value, low)?;
                self.comparable(context, id, value, high)?;
                Expr::Between {
                    negated: *negated,
                    value,
                    low,
                    high,
                }
            }
            From::In {
                negated,
                value,
                among,
            } => return self.within(context, id, *negated, *value, among).await,
            From::Exists(select) => Expr::Exists(self.query(context, *select, None).await?.0),
            From::Subquery(select) => Expr::Subquery(self.query(context, *select, None).await?.0),
            From::Row(values) => Expr::Row(self.scalars(context, values).await?),
            From::Case {
                value,
                branches,
                otherwise,
            } => {
                let value = match value {
                    Some(value) => Some(self.expr(context, *value).await?),
                    None => None,
                };
                let mut resolved = Vec::with_capacity(branches.len().min(1000));
                for (when, then) in branches {
                    let when_id = match value {
                        Some(value) => {
                            let when_id = self.expr(context, *when).await?;
                            self.comparable(context, *when, value, when_id)?;
                            when_id
                        }
                        None => self.scalar(context, *when).await?,
                    };
                    resolved.push((when_id, self.scalar(context, *then).await?));
                }
                Expr::Case {
                    value,
                    branches: resolved,
                    otherwise: match otherwise {
                        Some(otherwise) => Some(self.scalar(context, *otherwise).await?),
                        None => None,
                    },
                }
            }
            From::Cast(value, type_name) => {
                let value = self.scalar(context, *value).await?;
                Expr::Cast(value, Affinity::of(&type_name.0))
            }
            From::Call(call) => return self.call(context, id, call).await,
            From::Raise(what, message) => {
                if context.rows.is_none() {
                    let why = "RAISE() may only be used within a trigger-program";
                    return Err(self.invalid(context, id, why));
                }
                let message = match message {
                    Some(message) => Some(self.scalar(context, *message).await?),
                    None => None,
                };
                Expr::Raise(*what, message)
            }
        };
        self.push(expr)
    }

    pub(super) fn collate(
        &self,
        context: Context<'a>,
        name: &Name,
    ) -> Result<otf_sqldb_format::Collation> {
        collation(&name.text)
            .ok_or_else(|| self.fail_name(context, name, unknown_collation(&name.text)))
    }

    async fn binary(
        &self,
        context: Context<'a>,
        id: Written,
        operator: Binary,
        left: Written,
        right: Written,
    ) -> Result<ExprId> {
        let tree = context.tree;
        match operator {
            Binary::Is | Binary::IsNot => {
                // `IS TRUE` asks for more than being equal to 1, unless a column has
                // that name.
                if let syntax::Expr::Column {
                    schema: None,
                    table: None,
                    column,
                } = tree.expr(uncollated(tree, right))
                    && let Some(truth) = is_truth(column)
                {
                    let value = self.expr(context, left).await?;
                    let path = Path {
                        schema: Within::Any,
                        table: None,
                        column: &column.text,
                    };
                    if self.look_up(context, right, path)?.is_none() {
                        if self.width(value) != 1 {
                            return Err(self.invalid(context, id, "row value misused"));
                        }
                        return self.push(Expr::IsTruth {
                            value,
                            truth,
                            negated: operator == Binary::IsNot,
                        });
                    }
                }
            }
            Binary::Equal
            | Binary::NotEqual
            | Binary::Less
            | Binary::LessEqual
            | Binary::Greater
            | Binary::GreaterEqual => {}
            Binary::Arrow | Binary::LongArrow => {
                let name = if operator == Binary::Arrow {
                    "->"
                } else {
                    "->>"
                };
                let function = self.function(context, id, name, 2)?;
                let values = self.scalars(context, &[left, right]).await?;
                return self.push(Expr::Call(function, values, context.rule.fixed()));
            }
            _ => {
                let left = self.scalar(context, left).await?;
                let right = self.scalar(context, right).await?;
                return self.push(Expr::Binary(operator, left, right));
            }
        }
        let left = self.expr(context, left).await?;
        let right = self.expr(context, right).await?;
        self.comparable(context, id, left, right)?;
        self.push(Expr::Binary(operator, left, right))
    }

    /// `value IN …`
    async fn within(
        &self,
        context: Context<'a>,
        id: Written,
        negated: bool,
        written: Written,
        among: &'a Among,
    ) -> Result<ExprId> {
        let value = self.expr(context, written).await?;
        let width = self.width(value);
        let query = match among {
            Among::Select(select) => self.query(context, *select, None).await?.0,
            Among::Table(table, None) => self.whole_table(context, table).await?,
            Among::Table(table, Some(_)) => {
                let what = format!("the table function {}", table.name.text);
                return Err(self.fail_name(context, &table.name, ErrorKind::Unsupported(what)));
            }
            Among::List(list) => {
                // SQLite takes `IN ((SELECT …))` for `IN (SELECT …)`.
                if let [one] = list.as_slice()
                    && let syntax::Expr::Subquery(select) = context.tree.expr(*one)
                {
                    self.query(context, *select, None).await?.0
                } else {
                    let mut values = Vec::with_capacity(list.len().min(1000));
                    for one in list {
                        let other = self.expr(context, *one).await?;
                        self.comparable(context, *one, value, other)?;
                        values.push(other);
                    }
                    return self.push(Expr::InList {
                        negated,
                        value,
                        list: values,
                    });
                }
            }
        };
        let columns = self.state.borrow().out.query(query).columns.len();
        if columns != width {
            return Err(self.width_error(context, id, false, columns, width));
        }
        self.push(Expr::InQuery {
            negated,
            value,
            query,
        })
    }

    /// A function by its name, once the host allows it.
    fn function(
        &self,
        context: Context<'a>,
        at: Written,
        name: &str,
        arguments: usize,
    ) -> Result<&'static Function> {
        match find(name, arguments) {
            Found::Function(function) => {
                if !function.deterministic {
                    self.must_be_fixed(context, at)?;
                }
                self.check(context, Action::Call(function.name))?;
                Ok(function)
            }
            Found::OtherArguments => {
                let why = format!("wrong number of arguments to function {name}()");
                Err(self.invalid(context, at, why))
            }
            Found::Nothing => {
                let kind = ErrorKind::NoSuch {
                    what: "function",
                    name: name.to_owned(),
                };
                Err(self.fail(context, Some(at), kind))
            }
        }
    }

    async fn call(&self, context: Context<'a>, id: Written, call: &'a Call) -> Result<ExprId> {
        let name = &call.name.text;
        let written = call.arguments.as_deref().unwrap_or_default();
        let function = self.function(context, id, name, written.len())?;
        let wrong = |why: String| Err(self.invalid(context, id, why));
        if function.kind == FunctionKind::Scalar {
            if call.over.is_some() {
                return wrong(format!("{name}() may not be used as a window function"));
            }
            if call.filter.is_some() {
                return wrong(format!(
                    "FILTER may not be used with non-aggregate {name}()"
                ));
            }
            if !call.order_by.is_empty() {
                return wrong(format!(
                    "ORDER BY may not be used with non-aggregate {name}()"
                ));
            }
            let values = self.scalars(context, written).await?;
            if function.name == "likelihood" {
                let state = self.state.borrow();
                let chance = values.get(1).map(|chance| state.out.expr(*chance));
                if !matches!(chance, Some(Expr::Literal(Literal::Real(chance))) if *chance <= 1.0) {
                    drop(state);
                    return wrong(
                        "second argument to likelihood() must be a constant between 0.0 and 1.0"
                            .into(),
                    );
                }
            }
            return self.push(Expr::Call(function, values, context.rule.fixed()));
        }

        let window = call.over.is_some();
        let kind = if window || function.kind == FunctionKind::Window {
            "window"
        } else {
            "aggregate"
        };
        let allowed = context.scope.filter(|scope| {
            self.in_scope(*scope, |scope| {
                if window {
                    scope.window
                } else {
                    scope.aggregate
                }
            })
        });
        let Some(scope) = allowed.filter(|_| window || function.kind != FunctionKind::Window)
        else {
            return wrong(format!("misuse of {kind} function {name}()"));
        };
        if call.distinct && window {
            return wrong("DISTINCT is not supported for window functions".into());
        }
        if call.distinct && written.len() != 1 {
            return wrong("DISTINCT aggregates must have exactly one argument".into());
        }
        if window && !call.order_by.is_empty() {
            return wrong(format!(
                "ORDER BY may not be used with window function {name}()"
            ));
        }
        if call.filter.is_some() && function.kind == FunctionKind::Window {
            return wrong("FILTER clause may only be used with aggregate window functions".into());
        }

        // An aggregate cannot hold another of the same query, nor either a window
        // function.
        let before = self.in_scope(scope, |scope| {
            let before = (scope.aggregate, scope.window);
            scope.aggregate &= window;
            scope.window = false;
            before
        });
        let mark = self.state.borrow().found.len();
        let arguments = self.scalars(context, written).await?;
        let order_by = self.orders(context, &call.order_by).await?;
        let over = match &call.over {
            Some(over) => Some(self.window(context, id, over).await?),
            None => None,
        };
        let filter = match call.filter {
            Some(filter) => Some(self.scalar(context, filter).await?),
            None => None,
        };
        self.in_scope(scope, |scope| (scope.aggregate, scope.window) = before);
        let call = Box::new(Aggregate {
            function,
            distinct: call.distinct,
            arguments,
            order_by,
            filter,
        });
        if let Some(over) = over {
            let expr = self.push(Expr::Window(call, Box::new(over)))?;
            self.in_scope(scope, |scope| scope.windows.push(expr));
            return Ok(expr);
        }
        let owner = self.owner(scope, mark);
        if !self.in_scope(owner, |scope| scope.aggregate && !scope.ungrouped) {
            return wrong(format!("misuse of aggregate function {name}()"));
        }
        let expr = self.push(Expr::Aggregate(call))?;
        self.in_scope(owner, |scope| scope.aggregates.push(expr));
        Ok(expr)
    }

    /// The terms of an `ORDER BY` inside a function or window, where a number is
    /// just a number.
    async fn orders(&self, context: Context<'a>, terms: &[Ordering]) -> Result<Vec<Order>> {
        let mut orders = Vec::with_capacity(terms.len());
        for term in terms {
            let expr = self.scalar(context, term.expr).await?;
            orders.push(order(Key::Expr(expr), term));
        }
        Ok(orders)
    }

    /// The windows of a `WINDOW` clause. Each may be based on one before it.
    pub(super) fn define_windows(
        &self,
        context: Context<'a>,
        windows: &'a [(Name, syntax::Window)],
    ) -> Result<Vec<(&'a str, Defined<'a>)>> {
        let mut defined = Vec::with_capacity(windows.len());
        for (name, window) in windows {
            let window = self.based(context, window, &defined)?;
            defined.push((&*name.text, window));
        }
        Ok(defined)
    }

    /// A window with what it takes from its base.
    fn based(
        &self,
        context: Context<'a>,
        window: &'a syntax::Window,
        defined: &[(&'a str, Defined<'a>)],
    ) -> Result<Defined<'a>> {
        let mut own = Defined {
            partition_by: &window.partition_by,
            order_by: &window.order_by,
            frame: window.frame.as_ref(),
        };
        if let Some(name) = &window.base {
            let base = self.defined(context, name, defined)?;
            let what = if !own.partition_by.is_empty() {
                "PARTITION clause"
            } else if !base.order_by.is_empty() && !own.order_by.is_empty() {
                "ORDER BY clause"
            } else if base.frame.is_some() {
                "frame specification"
            } else {
                own.partition_by = base.partition_by;
                if own.order_by.is_empty() {
                    own.order_by = base.order_by;
                }
                return Ok(own);
            };
            let why = format!("cannot override {what} of window: {}", name.text);
            return Err(self.fail_name(context, name, ErrorKind::Invalid(why)));
        }
        Ok(own)
    }

    fn defined(
        &self,
        context: Context<'a>,
        name: &Name,
        defined: &[(&'a str, Defined<'a>)],
    ) -> Result<Defined<'a>> {
        let mut defined = defined.iter().rev();
        match defined.find(|(own, _)| same_name(own, &name.text)) {
            Some((_, window)) => Ok(*window),
            None => {
                let kind = ErrorKind::NoSuch {
                    what: "window",
                    name: name.text.as_ref().into(),
                };
                Err(self.fail_name(context, name, kind))
            }
        }
    }

    async fn window(&self, context: Context<'a>, at: Written, over: &'a Over) -> Result<Window> {
        let defined = context
            .scope
            .map(|scope| self.in_scope(scope, |scope| scope.defined.clone()))
            .unwrap_or_default();
        let window = match over {
            Over::Named(name) => self.defined(context, name, &defined)?,
            Over::Window(window) => self.based(context, window, &defined)?,
        };
        let mut frame = Frame {
            unit: FrameUnit::Range,
            start: Bound::Unbounded,
            end: Bound::CurrentRow,
            exclude: syntax::Exclude::NoOthers,
        };
        if let Some(written) = window.frame {
            frame = Frame {
                unit: written.unit,
                start: self.bound(context, written.start).await?,
                end: self.bound(context, written.end).await?,
                exclude: written.exclude.unwrap_or(syntax::Exclude::NoOthers),
            };
            let offset = |bound| matches!(bound, Bound::Preceding(_) | Bound::Following(_));
            if frame.unit == FrameUnit::Range
                && (offset(frame.start) || offset(frame.end))
                && window.order_by.len() != 1
            {
                let why = "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression";
                return Err(self.invalid(context, at, why));
            }
        }
        Ok(Window {
            partition_by: self.scalars(context, window.partition_by).await?,
            order_by: self.orders(context, window.order_by).await?,
            frame,
        })
    }

    /// A bound of a frame. It is a constant, so sees no names.
    async fn bound(&self, context: Context<'a>, bound: syntax::Bound) -> Result<Bound> {
        let context = Context {
            scope: None,
            ..context
        };
        Ok(match bound {
            syntax::Bound::Unbounded => Bound::Unbounded,
            syntax::Bound::CurrentRow => Bound::CurrentRow,
            syntax::Bound::Preceding(expr) => Bound::Preceding(self.scalar(context, expr).await?),
            syntax::Bound::Following(expr) => Bound::Following(self.scalar(context, expr).await?),
        })
    }
}
