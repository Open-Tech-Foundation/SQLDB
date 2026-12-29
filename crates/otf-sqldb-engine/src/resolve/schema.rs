//! What the schema adds to a statement: triggers, and the expressions in the
//! definitions of tables.
//!
//! They are jobs in a queue. Each is done once, however often it is asked for, so
//! a trigger that sets itself off is no loop here.

use std::collections::BTreeSet;
use std::sync::Arc;

use otf_sqldb_syntax::{Conflict, ExprId as Written};

use super::scope::ScopeId;
use super::{Context, Purpose, Resolver, Rows, Rule};
use crate::error::{ErrorKind, Result};
use crate::policy::Inside;
use crate::resolved::{
    Expr, ExprId, FiredId, IndexExprs, Resolved, SourceId, TableExprs, ValueExprs,
};
use crate::schema::Trigger;
use crate::table::{Definition, Index, IndexPart, Indexed, Table, folded};

/// Something of the schema that is still to be resolved.
#[derive(Clone, Copy)]
pub(super) enum Job<'a> {
    Trigger(FiredId, &'a Arc<Trigger>, Rows, Option<Conflict>),
    /// How a column of a table is calculated. `quiet` if the host is not asked
    /// about it, as the statement does not read it.
    Generated {
        table: &'a Arc<Table>,
        column: usize,
        quiet: bool,
    },
    /// The indexes of a table.
    Indexes(&'a Arc<Table>),
    /// The expressions of its indexes, to see which can find rows.
    Lookups(&'a Arc<Table>),
    /// Its defaults and checks.
    Values(&'a Arc<Table>),
}

/// A table whose definition the statement needs.
#[derive(Clone, Copy)]
pub(super) struct Known {
    /// Its place among those of the result.
    place: usize,
    row: SourceId,
    scope: ScopeId,
}

impl<'a> Resolver<'a> {
    /// Notes that a statement writes to a table, and whether it gives values.
    pub(super) fn writes_to(&self, table: &'a Arc<Table>, values: bool) -> Result<()> {
        self.add_job((folded(&table.name), 0, true), Job::Indexes(table));
        self.searches(table);
        if values {
            self.add_job((folded(&table.name), 1, true), Job::Values(table));
            for column in 0..table.columns.len() {
                self.needs(table, column, true);
            }
        }
        self.spend(1)
    }

    /// Notes that a column is used, which may have to be calculated.
    pub(super) fn needs(&self, table: &'a Arc<Table>, column: usize, quiet: bool) {
        let generated = table.columns.get(column).map(|own| &own.generated);
        if matches!(generated, Some(Some(_))) {
            let key = (folded(&table.name), column.saturating_add(2), quiet);
            let job = Job::Generated {
                table,
                column,
                quiet,
            };
            self.add_job(key, job);
        }
    }

    /// Notes that rows of a table are looked for.
    pub(super) fn searches(&self, table: &'a Arc<Table>) {
        let is_expr = |part: &IndexPart| matches!(part.value, Indexed::Expr(_));
        let mut indexes = table.indexes.iter();
        if indexes.any(|index| index.filter.is_some() || index.parts.iter().any(is_expr)) {
            let key = (folded(&table.name), usize::MAX, true);
            self.add_job(key, Job::Lookups(table));
        }
    }

    fn add_job(&self, key: (Box<str>, usize, bool), job: Job<'a>) {
        if self.purpose == Purpose::Names {
            return;
        }
        let mut state = self.state.borrow_mut();
        if state.asked.insert(key) {
            state.jobs.push_back(job);
        }
    }

    /// A context for the text of something in the schema.
    pub(super) fn inside(
        &self,
        inside: Inside<'a>,
        outer: Option<usize>,
        definition: &'a Definition,
    ) -> Context<'a> {
        let mut state = self.state.borrow_mut();
        state.insides.push((inside, outer));
        Context {
            tree: definition.tree(),
            sql: &definition.sql,
            scope: None,
            with: None,
            inside: Some(state.insides.len().saturating_sub(1)),
            rows: None,
            or: None,
            quiet: false,
            strict: false,
            still: false,
            rule: Rule::Free,
        }
    }

    /// A context for an expression in the definition of a table.
    pub(super) fn own(
        &self,
        table: &'a Arc<Table>,
        scope: Option<ScopeId>,
        rule: Rule,
    ) -> Context<'a> {
        Context {
            scope,
            quiet: true,
            strict: self.purpose == Purpose::Define(None),
            rule,
            ..self.inside(Inside::Table(&table.name), None, &table.definition)
        }
    }

    fn known(&self, table: &'a Arc<Table>) -> Result<Known> {
        let name = folded(&table.name);
        let known = self.state.borrow().tables.get(&name).copied();
        if let Some(known) = known {
            return Ok(known);
        }
        self.spend(table.columns.len())?;
        let (row, scope) = self.table_scope(table)?;
        let mut state = self.state.borrow_mut();
        let known = Known {
            place: state.out.tables.len(),
            row,
            scope,
        };
        state.out.tables.push(TableExprs {
            table: Arc::clone(table),
            row,
            generated: vec![None; table.columns.len()],
            indexes: None,
            lookups: Vec::new(),
            values: None,
        });
        state.tables.insert(name, known);
        Ok(known)
    }

    fn change(&self, known: Known, change: impl FnOnce(&mut TableExprs)) {
        if let Some(table) = self.state.borrow_mut().out.tables.get_mut(known.place) {
            change(table);
        }
    }

    pub(super) async fn job(&self, job: Job<'a>) -> Result<()> {
        match job {
            Job::Trigger(id, trigger, rows, or) => self.trigger(id, trigger, rows, or).await,
            Job::Generated {
                table,
                column,
                quiet,
            } => {
                let known = self.known(table)?;
                let own = table.columns.get(column);
                let Some(generated) = own.and_then(|own| own.generated.as_ref()) else {
                    return Ok(());
                };
                let context = Context {
                    quiet,
                    ..self.own(table, Some(known.scope), Rule::Generated)
                };
                let value = self.scalar(context, generated.value.expr).await?;
                self.change(known, |table| {
                    if let Some(own) = table.generated.get_mut(column) {
                        *own = Some(value);
                    }
                });
                Ok(())
            }
            Job::Indexes(table) => self.indexes(table).await,
            Job::Lookups(table) => {
                let known = self.known(table)?;
                let mut lookups = Vec::with_capacity(table.indexes.len());
                for index in &table.indexes {
                    // One that makes no sense is of no use, and no reason to fail.
                    lookups.push(self.lookup(known, table, index).await.ok());
                }
                self.change(known, |table| table.lookups = lookups);
                Ok(())
            }
            Job::Values(table) => {
                let known = self.known(table)?;
                let context = self.own(table, None, Rule::Default);
                let mut defaults = Vec::with_capacity(table.columns.len());
                for column in &table.columns {
                    defaults.push(match &column.default {
                        Some(value) => Some(self.scalar(context, value.expr).await?),
                        None => None,
                    });
                }
                let context = self.own(table, Some(known.scope), Rule::Check);
                let mut checks = Vec::with_capacity(table.checks.len());
                for (_, check) in &table.checks {
                    checks.push(self.scalar(context, check.expr).await?);
                }
                self.change(known, |table| {
                    table.values = Some(ValueExprs { defaults, checks });
                });
                Ok(())
            }
        }
    }

    async fn lookup(
        &self,
        known: Known,
        table: &'a Arc<Table>,
        index: &'a Index,
    ) -> Result<IndexExprs> {
        let own = Context {
            still: true,
            ..self.own(table, Some(known.scope), Rule::Index)
        };
        let of = |rule| match &index.definition {
            Some(definition) => Context {
                tree: definition.tree(),
                sql: &definition.sql,
                rule,
                ..own
            },
            None => own,
        };
        let mut parts = Vec::with_capacity(index.parts.len());
        for part in &index.parts {
            parts.push(match part.value {
                Indexed::Column(column) => self.push(Expr::Column(known.row, column))?,
                Indexed::Rowid => self.push(Expr::Rowid(known.row))?,
                Indexed::Expr(expr) => self.scalar(of(Rule::Index), expr).await?,
            });
        }
        let filter = self.maybe(of(Rule::Filter), index.filter).await?;
        Ok(IndexExprs { parts, filter })
    }

    async fn indexes(&self, table: &'a Arc<Table>) -> Result<()> {
        let known = self.known(table)?;
        let own = self.own(table, Some(known.scope), Rule::Index);
        let mut indexes = Vec::with_capacity(table.indexes.len());
        for (place, index) in table.indexes.iter().enumerate() {
            let own = Context {
                strict: own.strict || self.purpose == Purpose::Define(Some(place)),
                ..own
            };
            let of = |rule| match &index.definition {
                Some(definition) => Context {
                    tree: definition.tree(),
                    sql: &definition.sql,
                    rule,
                    ..own
                },
                None => own,
            };
            let mut parts = Vec::with_capacity(index.parts.len());
            for part in &index.parts {
                parts.push(match part.value {
                    Indexed::Column(column) => {
                        self.needs(table, column, true);
                        self.push(Expr::Column(known.row, column))?
                    }
                    Indexed::Rowid => self.push(Expr::Rowid(known.row))?,
                    Indexed::Expr(expr) => self.scalar(of(Rule::Index), expr).await?,
                });
            }
            let filter = self.maybe(of(Rule::Filter), index.filter).await?;
            indexes.push(IndexExprs { parts, filter });
        }
        self.change(known, |table| table.indexes = Some(indexes));
        Ok(())
    }

    async fn maybe(&self, context: Context<'a>, expr: Option<Written>) -> Result<Option<ExprId>> {
        match expr {
            Some(expr) => self.scalar(context, expr).await.map(Some),
            None => Ok(None),
        }
    }
}

/// Checks that no generated column needs its own value.
pub(super) fn check_loops(out: &Resolved) -> Result<()> {
    for table in &out.tables {
        let uses: Vec<Vec<usize>> = table
            .generated
            .iter()
            .map(|value| match value {
                Some(value) => columns(out, table, *value),
                None => Vec::new(),
            })
            .collect();
        // Takes away those that need none of the rest, until none is left.
        let mut users = vec![Vec::new(); uses.len()];
        let mut needs = vec![0_usize; uses.len()];
        for (column, uses) in uses.iter().enumerate() {
            if let Some(needs) = needs.get_mut(column) {
                *needs = uses.len();
            }
            for used in uses {
                if let Some(users) = users.get_mut(*used) {
                    users.push(column);
                }
            }
        }
        let mut ready: Vec<usize> = (0..needs.len())
            .filter(|column| needs.get(*column) == Some(&0))
            .collect();
        while let Some(column) = ready.pop() {
            for user in users.get(column).into_iter().flatten() {
                if let Some(needs) = needs.get_mut(*user) {
                    *needs = needs.saturating_sub(1);
                    if *needs == 0 {
                        ready.push(*user);
                    }
                }
            }
        }
        if let Some(column) = needs.iter().position(|needs| *needs > 0) {
            let name = table.table.columns.get(column);
            let name = name.map(|column| &*column.name).unwrap_or_default();
            let why = format!("generated column loop on \"{name}\"");
            return Err(ErrorKind::Schema {
                object: table.table.name.as_ref().into(),
                why,
            }
            .into());
        }
    }
    Ok(())
}

/// The generated columns of a table that an expression uses, each once.
fn columns(out: &Resolved, table: &TableExprs, expr: ExprId) -> Vec<usize> {
    let mut found = BTreeSet::new();
    let mut left = vec![expr];
    while let Some(expr) = left.pop() {
        match out.expr(expr) {
            Expr::Column(source, column) if *source == table.row => {
                if matches!(table.generated.get(*column), Some(Some(_))) {
                    found.insert(*column);
                }
            }
            expr => expr.values(&mut |value| left.push(value)),
        }
    }
    found.into_iter().collect()
}
