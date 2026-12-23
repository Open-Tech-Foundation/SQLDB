//! From a statement with settled names to a program.
//!
//! What is still to be done is a list, so an expression can nest without the
//! compiler doing so. The parts of an expression write their results to registers
//! above those in use, and give them back.

use std::collections::BTreeMap;

use otf_sqldb_syntax::{
    Binary, Compound, Expr as Written, ExprId as WrittenId, Literal, Quote, Tree, Unary,
};

use crate::access::{self, Access, Edge, Equal, Planner, describe, is_table, membership};
use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result};
use crate::program::{
    Builtin, CursorId, Instruction, KeyOrder, Program, Register, calculates, compares,
};
use crate::resolve::QueryLimits;
use crate::resolved::{
    Comparison, Expr, ExprId, Item, Part, Query, Resolved, Select, SourceId, SourceKind,
    TableExprs, collation, unknown_collation,
};
use crate::table::{Generated, Index, IndexPart, Indexed, Origin, Table, TableKind, same_name};
use crate::value::{OwnedValue, PLAIN};

/// A place in the program that is not known yet, by its number.
type Label = u32;

/// Something still to be done.
enum Work {
    /// Calculates an expression. In the definition of a table, `row` is the source
    /// that it is about.
    Value {
        expr: ExprId,
        row: Option<SourceId>,
        to: Register,
    },
    /// Adds an instruction. If it jumps, `at` is a label.
    Emit(Instruction),
    Here(Label),
    /// Gives back this register and those above it.
    Release(Register),
}

/// Where the values of a source are.
struct Stored<'a> {
    cursor: CursorId,
    table: &'a Table,
    /// The expressions in the table's definition.
    own: Option<&'a TableExprs>,
    /// For each column, its place in the record.
    places: Vec<Option<u32>>,
    /// For each column that is calculated, a register for its value and one that
    /// says whether it is there.
    values: Vec<Option<Register>>,
    /// The list of registers to clear when the cursor moves.
    list: u32,
}

/// A generated column that is calculated once for each row: where that starts, and
/// where the value goes.
struct Routine {
    source: SourceId,
    column: usize,
    label: Label,
    value: Register,
}

struct Compiler<'a> {
    resolved: &'a Resolved,
    planner: Planner,
    most: usize,
    program: Program,
    /// Where each label is, once known.
    labels: Vec<Option<u32>>,
    work: Vec<Work>,
    /// The first register that is free.
    next: Register,
    stored: BTreeMap<SourceId, Stored<'a>>,
    routines: Vec<Routine>,
    known: BTreeMap<(SourceId, usize), usize>,
}

/// A loop over rows: the cursor that moves, where it goes on with the next row, and
/// where it goes after the last.
struct Loop {
    cursor: CursorId,
    top: Label,
    over: Label,
}

/// Compiles a statement.
///
/// # Errors
///
/// When it needs something that SQLDB does not have yet, or too many instructions.
pub fn compile(resolved: &Resolved, limits: &QueryLimits) -> Result<Program> {
    compile_with(resolved, limits, Planner::default())
}

/// The same, with a choice of what the planner may do.
///
/// # Errors
///
/// As [`compile`].
pub fn compile_with(
    resolved: &Resolved,
    limits: &QueryLimits,
    planner: Planner,
) -> Result<Program> {
    let Some(query) = resolved.root() else {
        return Err(unsupported("statements that write, for now"));
    };
    let mut compiler = Compiler {
        resolved,
        planner,
        most: limits.instructions,
        program: Program {
            columns: resolved.names().to_vec(),
            ..Program::default()
        },
        labels: Vec::new(),
        work: Vec::new(),
        next: 0,
        stored: BTreeMap::new(),
        routines: Vec::new(),
        known: BTreeMap::new(),
    };
    compiler.query(query)?;
    compiler.finish()
}

fn unsupported(what: impl Into<String>) -> crate::Error {
    ErrorKind::Unsupported(what.into()).into()
}

fn internal(what: &str) -> crate::Error {
    ErrorKind::Internal(what.to_owned()).into()
}

fn count(number: usize) -> Result<u32> {
    u32::try_from(number).map_err(|_| ErrorKind::Limit("the size of the program").into())
}

impl<'a> Compiler<'a> {
    fn emit(&mut self, instruction: Instruction) -> Result<()> {
        if self.program.code.len() >= self.most {
            return Err(ErrorKind::Limit("instructions in the program").into());
        }
        self.program.code.push(instruction);
        Ok(())
    }

    fn label(&mut self) -> Result<Label> {
        let label = count(self.labels.len())?;
        self.labels.push(None);
        Ok(label)
    }

    fn here(&mut self, label: Label) -> Result<()> {
        let here = count(self.program.code.len())?;
        if let Some(label) = self.labels.get_mut(label as usize) {
            *label = Some(here);
        }
        Ok(())
    }

    /// Takes so many registers side by side.
    fn take(&mut self, number: usize) -> Result<Register> {
        let first = self.next;
        self.next = first
            .checked_add(count(number)?)
            .ok_or(ErrorKind::Limit("the size of the program"))?;
        self.program.registers = self.program.registers.max(self.next);
        Ok(first)
    }

    fn constant(&mut self, value: OwnedValue) -> Result<u32> {
        // The one that most columns want.
        if value == OwnedValue::Null && self.program.constants.first() == Some(&value) {
            return Ok(0);
        }
        let place = count(self.program.constants.len())?;
        self.program.constants.push(value);
        Ok(place)
    }

    /// Puts work in front of the rest, in this order.
    fn plan(&mut self, steps: impl IntoIterator<Item = Work, IntoIter: DoubleEndedIterator>) {
        self.work.extend(steps.into_iter().rev());
    }

    /// Calculates an expression now.
    fn value(&mut self, expr: ExprId, to: Register) -> Result<()> {
        self.plan([Work::Value {
            expr,
            row: None,
            to,
        }]);
        self.run()
    }

    fn run(&mut self) -> Result<()> {
        while let Some(work) = self.work.pop() {
            match work {
                Work::Value { expr, row, to } => self.expand(expr, row, to)?,
                Work::Emit(instruction) => self.emit(instruction)?,
                Work::Here(label) => self.here(label)?,
                Work::Release(register) => self.next = register,
            }
        }
        Ok(())
    }

    /// Writes the generated columns, and fills in where labels are.
    fn finish(mut self) -> Result<Program> {
        self.emit(Instruction::Halt)?;
        // One can ask for others.
        let mut done = 0;
        while let Some(routine) = self.routines.get(done) {
            let Routine {
                source,
                column,
                label,
                value,
            } = *routine;
            done = done.saturating_add(1);
            // It is called where any register may be in use.
            self.next = self.program.registers;
            let own = self.stored.get(&source);
            let expr = own.and_then(|stored| stored.own?.generated.get(column).copied()?);
            let affinity = own.and_then(|stored| stored.table.columns.get(column));
            let (Some(expr), Some(column)) = (expr, affinity) else {
                return Err(internal("a generated column"));
            };
            let affinity = column.affinity;
            let ready = value.saturating_add(1);
            let end = self.label()?;
            self.here(label)?;
            self.plan([
                Work::Emit(Instruction::JumpIf {
                    value: ready,
                    at: end,
                }),
                Work::Value {
                    expr,
                    row: Some(source),
                    to: value,
                },
                Work::Emit(Instruction::Convert { value, affinity }),
                Work::Emit(Instruction::Integer {
                    value: 1,
                    to: ready,
                }),
                Work::Here(end),
                Work::Emit(Instruction::Return),
            ]);
            self.run()?;
        }
        for instruction in &mut self.program.code {
            if let Some(at) = instruction.target() {
                let place = self.labels.get(*at as usize).copied().flatten();
                *at = place.ok_or_else(|| internal("a label"))?;
            }
        }
        self.program.verify()?;
        Ok(self.program)
    }

    fn query(&mut self, query: &'a Query) -> Result<()> {
        if !query.order_by.is_empty() {
            return Err(unsupported("ORDER BY, for now"));
        }
        if query.recursive.is_some() {
            return Err(unsupported("recursive common table expressions, for now"));
        }
        let end = self.label()?;
        let limit = match query.limit {
            Some(limit) => {
                let to = self.take(1)?;
                self.value(limit, to)?;
                self.emit(Instruction::WholeNumber { value: to })?;
                self.emit(Instruction::JumpUnless { value: to, at: end })?;
                Some(to)
            }
            None => None,
        };
        let offset = match query.offset {
            Some(offset) => {
                let to = self.take(1)?;
                self.value(offset, to)?;
                self.emit(Instruction::WholeNumber { value: to })?;
                Some(to)
            }
            None => None,
        };
        let first = self.take(query.columns.len())?;
        self.program.first = first;
        for (compound, part) in &query.parts {
            match compound {
                None | Some(Compound::UnionAll) => {}
                Some(Compound::Union) => return Err(unsupported("UNION, for now")),
                Some(Compound::Intersect) => return Err(unsupported("INTERSECT, for now")),
                Some(Compound::Except) => return Err(unsupported("EXCEPT, for now")),
            }
            match part {
                Part::Values(rows) => {
                    for row in rows {
                        let next = self.label()?;
                        self.row(row, first, (limit, offset), (next, end))?;
                        self.here(next)?;
                    }
                }
                Part::Select(select) => self.select(select, first, (limit, offset), end)?,
            }
        }
        self.here(end)
    }

    /// Gives one row, unless `OFFSET` skips it. Then, and after it, goes on at
    /// `next`, or if `LIMIT` is reached at `end`.
    fn row(
        &mut self,
        values: &[ExprId],
        first: Register,
        (limit, offset): (Option<Register>, Option<Register>),
        (next, end): (Label, Label),
    ) -> Result<()> {
        if let Some(value) = offset {
            self.emit(Instruction::Skip { value, at: next })?;
        }
        for (value, to) in values.iter().zip(first..) {
            self.value(*value, to)?;
        }
        self.emit(Instruction::Row)?;
        if let Some(value) = limit {
            self.emit(Instruction::Count { value, at: end })?;
        }
        Ok(())
    }

    fn select(
        &mut self,
        select: &'a Select,
        first: Register,
        limits: (Option<Register>, Option<Register>),
        end: Label,
    ) -> Result<()> {
        if select.grouped || !select.aggregates.is_empty() {
            return Err(unsupported("aggregates and GROUP BY, for now"));
        }
        if !select.windows.is_empty() {
            return Err(unsupported("window functions, for now"));
        }
        if select.distinct {
            return Err(unsupported("DISTINCT, for now"));
        }
        // Brackets around one table mean nothing.
        let mut from = &select.from;
        let source = loop {
            match &from[..] {
                [] => break None,
                [join] => match &join.item {
                    Item::Source(source) => break Some(*source),
                    Item::Nested(joins) => from = joins,
                },
                _ => return Err(unsupported("joins, for now")),
            }
        };
        let (next, done) = (self.label()?, self.label()?);
        let scan = match source {
            Some(source) => Some(self.enter(source, select.filter, done)?),
            None => None,
        };
        if let Some(filter) = select.filter {
            let before = self.next;
            let value = self.take(1)?;
            self.value(filter, value)?;
            self.emit(Instruction::JumpUnless { value, at: next })?;
            self.next = before;
        }
        self.row(&select.columns, first, limits, (next, end))?;
        self.here(next)?;
        if let Some(Loop { cursor, top, over }) = scan {
            self.emit(Instruction::Next { cursor, at: top })?;
            if over != done {
                self.emit(Instruction::Jump { at: over })?;
            }
        }
        self.here(done)
    }

    /// Starts to go through the rows of a source for which `filter` can be true, and
    /// after the last goes on at `done`.
    fn enter(&mut self, id: SourceId, filter: Option<ExprId>, done: Label) -> Result<Loop> {
        let (cursor, list) = self.open(id)?;
        let source = self.resolved.source(id);
        let SourceKind::Table(table) = &source.kind else {
            return Err(internal("a table"));
        };
        let access = access::choose(self.resolved, id, source, table, filter, self.planner)?;
        self.program.plan.push(describe(table, &access));
        let index = access.index.and_then(|place| table.indexes.get(place));
        let inside = match index {
            Some(index) => self.by_key(cursor, table, index, &access, done)?,
            // The key of a table is an index of it too, but it need not be chosen.
            None => self.by_row(cursor, &access, done)?,
        };
        self.emit(Instruction::Clear { list })?;
        Ok(inside)
    }

    /// Goes through rows by number.
    fn by_row(&mut self, cursor: CursorId, access: &Access<'a>, done: Label) -> Result<Loop> {
        let order = KeyOrder {
            collation: PLAIN.collation,
            descending: false,
        };
        let edge = |value, high, exclusive, at| Instruction::RowEdge {
            value,
            high,
            exclusive,
            at,
        };
        let (mut low, mut high, mut over) = (None, None, done);
        if access.equal.is_empty() {
            for (end, register, is_high) in [
                (access.low, &mut low, false),
                (access.high, &mut high, true),
            ] {
                if let Some(end) = end {
                    let value = self.edge(end)?;
                    self.emit(edge(value, is_high, end.exclusive, done))?;
                    *register = Some(value);
                }
            }
        } else {
            let (keys, outside) = self.equal(&access.equal, &[order], done)?;
            over = outside;
            let given = keys.first().ok_or_else(|| internal("a row number"))?.0;
            for (register, is_high) in [(&mut low, false), (&mut high, true)] {
                let value = self.take(1)?;
                self.emit(Instruction::Copy {
                    from: given,
                    to: value,
                })?;
                self.emit(edge(value, is_high, false, over))?;
                *register = Some(value);
            }
        }
        self.emit(match low {
            Some(value) => Instruction::SeekRow {
                cursor,
                value,
                at: over,
            },
            None => Instruction::First { cursor, at: over },
        })?;
        let top = self.label()?;
        self.here(top)?;
        if let Some(value) = high {
            self.emit(Instruction::PastRow {
                cursor,
                value,
                at: over,
            })?;
        }
        Ok(Loop { cursor, top, over })
    }

    /// Goes through the entries of an index, and from each to its row in the table.
    fn by_key(
        &mut self,
        table_cursor: CursorId,
        table: &Table,
        index: &Index,
        access: &Access<'a>,
        done: Label,
    ) -> Result<Loop> {
        let own = is_table(table, index);
        let cursor = if own {
            table_cursor
        } else {
            let cursor = self.program.cursors;
            self.program.cursors = cursor.saturating_add(1);
            self.emit(Instruction::Open {
                cursor,
                root: index.root.ok_or_else(|| internal("an index not stored"))?,
                keyed: true,
            })?;
            cursor
        };
        let orders = index.parts.iter().map(key_order).collect::<Vec<_>>();
        let next = orders.get(access.equal.len()).copied();
        // What is less than anything but `NULL`, which no range holds.
        let ranged = access.low.is_some() || access.high.is_some();
        let low = match access.low {
            Some(edge) => Some((self.not_null(edge, done)?, edge.exclusive)),
            None if ranged => {
                let to = self.take(1)?;
                let constant = self.constant(OwnedValue::Null)?;
                self.emit(Instruction::Constant { constant, to })?;
                Some((to, true))
            }
            None => None,
        };
        let high = match access.high {
            Some(edge) => Some((self.not_null(edge, done)?, edge.exclusive)),
            None => None,
        };
        let (keys, over) = self.equal(&access.equal, &orders, done)?;
        let (start, end) = match next {
            Some(order) if order.descending => (high, low),
            _ => (low, high),
        };
        let with = |value: Register| -> Result<Vec<(Register, KeyOrder)>> {
            let order = next.ok_or_else(|| internal("a part of an index"))?;
            Ok(keys.iter().copied().chain([(value, order)]).collect())
        };
        let start = match start {
            Some((value, exclusive)) => Some((with(value)?, exclusive)),
            None => (!keys.is_empty()).then(|| (keys.clone(), false)),
        };
        let end = match end {
            Some((value, exclusive)) => Some((with(value)?, exclusive)),
            None => (!keys.is_empty()).then(|| (keys.clone(), false)),
        };
        let first = match start {
            Some((key, after)) => Instruction::Seek {
                cursor,
                key: self.key(key)?,
                after,
                at: over,
            },
            None => Instruction::First { cursor, at: over },
        };
        self.emit(first)?;
        let top = self.label()?;
        self.here(top)?;
        if let Some((key, equal)) = end {
            let key = self.key(key)?;
            self.emit(Instruction::Past {
                cursor,
                key,
                equal,
                at: over,
            })?;
        }
        if !own {
            self.find(cursor, index, table_cursor, table)?;
        }
        Ok(Loop { cursor, top, over })
    }

    /// Moves from an entry of an index to its row.
    fn find(
        &mut self,
        from: CursorId,
        index: &Index,
        cursor: CursorId,
        table: &Table,
    ) -> Result<()> {
        let missing = self.constant(OwnedValue::Null)?;
        let read = |compiler: &mut Self, place: Option<usize>| -> Result<Register> {
            let to = compiler.take(1)?;
            compiler.emit(Instruction::Column {
                cursor: from,
                place: count(place.ok_or_else(|| internal("the row of an entry"))?)?,
                missing,
                to,
            })?;
            Ok(to)
        };
        if !table.without_rowid() {
            let mut parts = index.parts.iter();
            let value = read(self, parts.position(|part| part.value == Indexed::Rowid))?;
            return self.emit(Instruction::FindRow { cursor, value });
        }
        let mut keys = table.indexes.iter();
        let own = keys.find(|index| is_table(table, index));
        let own = own.ok_or_else(|| internal("a table without a key"))?;
        let mut key = Vec::new();
        for part in own.parts.iter().take(own.key) {
            // Under any collation it is the same value.
            let mut parts = index.parts.iter();
            let value = read(self, parts.position(|other| other.value == part.value))?;
            key.push((value, key_order(part)));
        }
        let key = self.key(key)?;
        self.emit(Instruction::Find { cursor, key })
    }

    fn key(&mut self, key: Vec<(Register, KeyOrder)>) -> Result<u32> {
        let place = count(self.program.keys.len())?;
        self.program.keys.push(key);
        Ok(place)
    }

    /// Calculates an end of a range.
    fn edge(&mut self, edge: Edge) -> Result<Register> {
        let to = self.take(1)?;
        self.value(edge.value, to)?;
        self.adapt(to, edge.affinity)?;
        Ok(to)
    }

    fn not_null(&mut self, edge: Edge, done: Label) -> Result<Register> {
        let value = self.edge(edge)?;
        self.emit(Instruction::JumpIfNull { value, at: done })?;
        Ok(value)
    }

    fn adapt(&mut self, value: Register, affinity: Option<Affinity>) -> Result<()> {
        match affinity {
            Some(affinity) => self.emit(Instruction::Adapt { value, affinity }),
            None => Ok(()),
        }
    }

    /// Calculates what the first parts of a key must equal. For several values it
    /// starts a loop, and returns where that goes on.
    fn equal(
        &mut self,
        equal: &[Equal<'a>],
        orders: &[KeyOrder],
        done: Label,
    ) -> Result<(Vec<(Register, KeyOrder)>, Label)> {
        let mut keys = Vec::new();
        let mut loops = Vec::new();
        for (equal, order) in equal.iter().zip(orders) {
            let to = self.take(1)?;
            keys.push((to, *order));
            match equal {
                Equal::Null => {
                    let constant = self.constant(OwnedValue::Null)?;
                    self.emit(Instruction::Constant { constant, to })?;
                }
                Equal::One {
                    value,
                    affinity,
                    nulls,
                } => {
                    self.value(*value, to)?;
                    self.adapt(to, *affinity)?;
                    if !nulls {
                        self.emit(Instruction::JumpIfNull {
                            value: to,
                            at: done,
                        })?;
                    }
                }
                Equal::Any { values, affinity } => {
                    let first = self.take(values.len())?;
                    for (value, to) in values.iter().zip(first..) {
                        self.value(*value, to)?;
                        self.adapt(to, *affinity)?;
                    }
                    let count = count(values.len())?;
                    self.emit(Instruction::Gather {
                        first,
                        count,
                        order: *order,
                    })?;
                    loops.push((first, count, to));
                }
            }
        }
        let mut over = done;
        for (first, count, to) in loops {
            let given = self.take(1)?;
            self.emit(Instruction::Integer {
                value: 0,
                to: given,
            })?;
            let next = self.label()?;
            self.here(next)?;
            self.emit(Instruction::Item {
                first,
                count,
                given,
                to,
                at: over,
            })?;
            over = next;
        }
        Ok((keys, over))
    }

    /// Opens a cursor on a table.
    fn open(&mut self, id: SourceId) -> Result<(CursorId, u32)> {
        let resolved = self.resolved;
        let source = resolved.source(id);
        let table = match &source.kind {
            SourceKind::Table(table) => table,
            SourceKind::Query(_) => return Err(unsupported("subqueries and views, for now")),
            SourceKind::Recursive(_) | SourceKind::Row(_) => {
                return Err(internal("a source of rows"));
            }
        };
        if matches!(table.kind, TableKind::Virtual { .. }) {
            return Err(unsupported("virtual tables, for now"));
        }
        let (root, places) = layout(table)?;
        let cursor = self.program.cursors;
        self.program.cursors = cursor.saturating_add(1);
        let list = count(self.program.lists.len())?;
        self.program.lists.push(Vec::new());
        let mut values = Vec::with_capacity(places.len());
        for (column, place) in places.iter().enumerate() {
            let calculated = place.is_none() && table.rowid_column != Some(column);
            values.push(if calculated {
                Some(self.take(2)?)
            } else {
                None
            });
        }
        let mut tables = resolved.tables().iter();
        let stored = Stored {
            cursor,
            table,
            own: tables.find(|own| own.table.name == table.name),
            places,
            values,
            list,
        };
        self.stored.insert(id, stored);
        self.emit(Instruction::Open {
            cursor,
            root: root.ok_or_else(|| internal("a table that is not stored"))?,
            keyed: table.without_rowid(),
        })?;
        Ok((cursor, list))
    }

    fn stored(&self, source: SourceId, row: Option<SourceId>) -> Result<(SourceId, &Stored<'a>)> {
        let found = |id| self.stored.get(&id).map(|stored| (id, stored));
        let found = found(source).or_else(|| found(row?));
        found.ok_or_else(|| internal("a source that is not open"))
    }

    fn column(
        &mut self,
        (source, column): (SourceId, usize),
        row: Option<SourceId>,
        to: Register,
    ) -> Result<()> {
        let (source, stored) = self.stored(source, row)?;
        let cursor = stored.cursor;
        let table = stored.table;
        if table.rowid_column == Some(column) {
            return self.emit(Instruction::Rowid { cursor, to });
        }
        let own = table
            .columns
            .get(column)
            .ok_or_else(|| internal("a column"))?;
        if let Some(place) = stored.places.get(column).copied().flatten() {
            let missing = default(table, column)?;
            let missing = self.constant(missing)?;
            self.emit(Instruction::Column {
                cursor,
                place,
                missing,
                to,
            })?;
            if own.affinity == Affinity::Real {
                // It is stored as an integer where that is shorter.
                self.emit(Instruction::Convert {
                    value: to,
                    affinity: Affinity::Real,
                })?;
            }
            return Ok(());
        }
        let list = stored.list;
        let value = stored.values.get(column).copied().flatten();
        let known = self.known.get(&(source, column)).copied();
        let routine = known.and_then(|place| self.routines.get(place));
        let (label, value) = if let Some(routine) = routine {
            (routine.label, routine.value)
        } else {
            let label = self.label()?;
            let value = value.ok_or_else(|| internal("a generated column"))?;
            if let Some(list) = self.program.lists.get_mut(list as usize) {
                list.push(value.saturating_add(1));
            }
            self.known.insert((source, column), self.routines.len());
            self.routines.push(Routine {
                source,
                column,
                label,
                value,
            });
            (label, value)
        };
        self.emit(Instruction::Enter { at: label })?;
        self.emit(Instruction::Copy { from: value, to })
    }

    /// Writes an expression, or plans its parts.
    fn expand(&mut self, expr: ExprId, row: Option<SourceId>, to: Register) -> Result<()> {
        use Instruction as I;
        let resolved = self.resolved;
        let before = self.next;
        let value = |expr: ExprId, to| Work::Value { expr, row, to };
        match resolved.expr(expr) {
            Expr::Literal(Literal::Integer(value)) => self.emit(I::Integer { value: *value, to }),
            Expr::Literal(literal) => {
                let constant = self.constant(literal_value(literal))?;
                self.emit(I::Constant { constant, to })
            }
            Expr::Parameter(number) => self.emit(I::Parameter {
                number: *number,
                to,
            }),
            Expr::Column(source, column) => self.column((*source, *column), row, to),
            Expr::Rowid(source) => {
                let cursor = self.stored(*source, row)?.1.cursor;
                self.emit(I::Rowid { cursor, to })
            }
            Expr::Not(inner) => {
                self.plan([value(*inner, to), Work::Emit(I::Not { value: to, to })]);
                Ok(())
            }
            Expr::BitNot(inner) => {
                self.plan([value(*inner, to), Work::Emit(I::BitNot { value: to, to })]);
                Ok(())
            }
            Expr::Minus(inner) => {
                // Taken from 0 it would lose the sign of 0.0.
                if let Expr::Literal(Literal::Real(value)) = resolved.expr(*inner) {
                    let constant = self.constant(OwnedValue::Real(-value))?;
                    return self.emit(I::Constant { constant, to });
                }
                self.plan([value(*inner, to), Work::Emit(I::Minus { value: to, to })]);
                Ok(())
            }
            Expr::Plus(inner) | Expr::Collate(inner, _) => {
                self.plan([value(*inner, to)]);
                Ok(())
            }
            Expr::IsNull {
                value: inner,
                negated,
            } => {
                let negated = *negated;
                self.plan([
                    value(*inner, to),
                    Work::Emit(I::IsNull {
                        value: to,
                        negated,
                        to,
                    }),
                ]);
                Ok(())
            }
            Expr::IsTruth {
                value: inner,
                truth,
                negated,
            } => {
                let (truth, negated) = (*truth, *negated);
                self.plan([
                    value(*inner, to),
                    Work::Emit(I::IsTruth {
                        value: to,
                        truth,
                        negated,
                        to,
                    }),
                ]);
                Ok(())
            }
            Expr::Cast(inner, affinity) => {
                let affinity = *affinity;
                self.plan([
                    value(*inner, to),
                    Work::Emit(I::Cast {
                        value: to,
                        affinity,
                    }),
                ]);
                Ok(())
            }
            Expr::Binary(operator @ (Binary::And | Binary::Or), left, right) => {
                let and = *operator == Binary::And;
                let other = self.take(1)?;
                let end = self.label()?;
                self.plan([
                    value(*left, to),
                    Work::Emit(I::Decide {
                        and,
                        value: to,
                        at: end,
                    }),
                    value(*right, other),
                    Work::Emit(I::Logic {
                        and,
                        left: to,
                        right: other,
                        to,
                    }),
                    Work::Here(end),
                    Work::Release(before),
                ]);
                Ok(())
            }
            Expr::Binary(operator, left, right) => {
                let other = self.take(1)?;
                let operator = *operator;
                let instruction = if calculates(operator) {
                    I::Calculate {
                        operator,
                        left: to,
                        right: other,
                        to,
                    }
                } else if compares(operator) {
                    I::Compare {
                        operator,
                        how: self.comparison(*left, *right)?,
                        left: to,
                        right: other,
                        to,
                    }
                } else {
                    return Err(internal("an operator"));
                };
                self.plan([
                    value(*left, to),
                    value(*right, other),
                    Work::Emit(instruction),
                    Work::Release(before),
                ]);
                Ok(())
            }
            Expr::Between {
                negated,
                value: inner,
                low,
                high,
            } => {
                // The value is needed twice, and `to` for the first half.
                let first = self.take(2)?;
                let other = first.saturating_add(1);
                let end = self.label()?;
                let half = |operator, how, to| {
                    Work::Emit(I::Compare {
                        operator,
                        how,
                        left: first,
                        right: other,
                        to,
                    })
                };
                let low_how = self.comparison(*inner, *low)?;
                let high_how = self.comparison(*inner, *high)?;
                let mut steps = vec![
                    value(*inner, first),
                    value(*low, other),
                    half(Binary::GreaterEqual, low_how, to),
                    Work::Emit(I::Decide {
                        and: true,
                        value: to,
                        at: end,
                    }),
                    value(*high, other),
                    half(Binary::LessEqual, high_how, other),
                    Work::Emit(I::Logic {
                        and: true,
                        left: to,
                        right: other,
                        to,
                    }),
                    Work::Here(end),
                ];
                if *negated {
                    steps.push(Work::Emit(I::Not { value: to, to }));
                }
                steps.push(Work::Release(before));
                self.plan(steps);
                Ok(())
            }
            Expr::InList {
                negated,
                value: inner,
                list,
            } => {
                self.narrow(*inner)?;
                let how = membership(self.resolved, *inner)?;
                let first = self.take(2)?;
                let other = first.saturating_add(1);
                let end = self.label()?;
                let mut steps = vec![
                    value(*inner, first),
                    Work::Emit(I::Integer { value: 0, to }),
                ];
                for item in list {
                    self.narrow(*item)?;
                    steps.extend([
                        value(*item, other),
                        Work::Emit(I::Compare {
                            operator: Binary::Equal,
                            how,
                            left: first,
                            right: other,
                            to: other,
                        }),
                        Work::Emit(I::Logic {
                            and: false,
                            left: to,
                            right: other,
                            to,
                        }),
                        Work::Emit(I::Decide {
                            and: false,
                            value: to,
                            at: end,
                        }),
                    ]);
                }
                steps.push(Work::Here(end));
                if *negated {
                    steps.push(Work::Emit(I::Not { value: to, to }));
                }
                steps.push(Work::Release(before));
                self.plan(steps);
                Ok(())
            }
            Expr::Case {
                value: base,
                branches,
                otherwise,
            } => {
                let first = self.take(2)?;
                let other = first.saturating_add(1);
                let end = self.label()?;
                let mut steps = Vec::new();
                steps.extend(base.map(|base| value(base, first)));
                for (when, then) in branches {
                    let next = self.label()?;
                    steps.push(value(*when, other));
                    if let Some(base) = base {
                        steps.push(Work::Emit(I::Compare {
                            operator: Binary::Equal,
                            how: self.comparison(*base, *when)?,
                            left: first,
                            right: other,
                            to: other,
                        }));
                    }
                    steps.extend([
                        Work::Emit(I::JumpUnless {
                            value: other,
                            at: next,
                        }),
                        value(*then, to),
                        Work::Emit(I::Jump { at: end }),
                        Work::Here(next),
                    ]);
                }
                steps.push(self.or_null(*otherwise, row, to)?);
                steps.extend([Work::Here(end), Work::Release(before)]);
                self.plan(steps);
                Ok(())
            }
            Expr::Coalesce(values) => self.first_value(values, row, to),
            Expr::Call(function, arguments) => self.call(function.name, arguments, row, to),
            Expr::Now(_) => Err(unsupported("the current time, for now")),
            Expr::InQuery { .. } | Expr::Exists(_) | Expr::Subquery(_) => {
                Err(unsupported("subqueries, for now"))
            }
            Expr::Row(_) => Err(unsupported("row values, for now")),
            Expr::Aggregate(_) | Expr::Window(..) | Expr::Raise(..) => {
                Err(internal("an expression out of its place"))
            }
        }
    }

    /// The work for an expression, or for `NULL`.
    fn or_null(
        &mut self,
        expr: Option<ExprId>,
        row: Option<SourceId>,
        to: Register,
    ) -> Result<Work> {
        Ok(match expr {
            Some(expr) => Work::Value { expr, row, to },
            None => Work::Emit(Instruction::Constant {
                constant: self.constant(OwnedValue::Null)?,
                to,
            }),
        })
    }

    /// The first that is not `NULL`.
    fn first_value(
        &mut self,
        values: &[ExprId],
        row: Option<SourceId>,
        to: Register,
    ) -> Result<()> {
        let end = self.label()?;
        let mut steps = Vec::new();
        for (place, expr) in values.iter().enumerate() {
            if place > 0 {
                let next = self.label()?;
                steps.extend([
                    Work::Emit(Instruction::JumpIfNull {
                        value: to,
                        at: next,
                    }),
                    Work::Emit(Instruction::Jump { at: end }),
                    Work::Here(next),
                ]);
            }
            steps.push(Work::Value {
                expr: *expr,
                row,
                to,
            });
        }
        steps.push(Work::Here(end));
        self.plan(steps);
        Ok(())
    }

    fn call(
        &mut self,
        name: &str,
        arguments: &[ExprId],
        row: Option<SourceId>,
        to: Register,
    ) -> Result<()> {
        use Instruction as I;
        let before = self.next;
        let value = |expr: &ExprId, to| Work::Value {
            expr: *expr,
            row,
            to,
        };
        let function = match (name, arguments) {
            ("coalesce" | "ifnull", _) => return self.first_value(arguments, row, to),
            // They only tell the planner something.
            ("likely" | "unlikely" | "likelihood", [first, ..]) => {
                self.plan([value(first, to)]);
                return Ok(());
            }
            ("if" | "iif", _) => {
                let end = self.label()?;
                let test = self.take(1)?;
                let (pairs, last) = arguments.as_chunks::<2>();
                let mut steps = Vec::new();
                for [when, then] in pairs {
                    let next = self.label()?;
                    steps.extend([
                        value(when, test),
                        Work::Emit(I::JumpUnless {
                            value: test,
                            at: next,
                        }),
                        value(then, to),
                        Work::Emit(I::Jump { at: end }),
                        Work::Here(next),
                    ]);
                }
                steps.push(self.or_null(last.first().copied(), row, to)?);
                steps.extend([Work::Here(end), Work::Release(before)]);
                self.plan(steps);
                return Ok(());
            }
            ("nullif", [left, right]) => {
                let other = self.take(1)?;
                let end = self.label()?;
                let how = Comparison {
                    collation: self.first_collation(arguments)?,
                    ..PLAIN
                };
                let null = self.or_null(None, row, to)?;
                self.plan([
                    value(left, to),
                    value(right, other),
                    Work::Emit(I::Compare {
                        operator: Binary::Is,
                        how,
                        left: to,
                        right: other,
                        to: other,
                    }),
                    Work::Emit(I::JumpUnless {
                        value: other,
                        at: end,
                    }),
                    null,
                    Work::Here(end),
                    Work::Release(before),
                ]);
                return Ok(());
            }
            ("like", _) => Builtin::Like,
            ("glob", _) => Builtin::Glob,
            ("typeof", _) => Builtin::TypeOf,
            _ => return Err(unsupported(format!("the function {name}(), for now"))),
        };
        let first = self.take(arguments.len())?;
        let mut steps: Vec<_> = arguments
            .iter()
            .zip(first..)
            .map(|(argument, to)| value(argument, to))
            .collect();
        steps.extend([
            Work::Emit(I::Call {
                function,
                first,
                count: count(arguments.len())?,
                to,
            }),
            Work::Release(before),
        ]);
        self.plan(steps);
        Ok(())
    }

    /// The collation of the first argument that has one.
    fn first_collation(&self, arguments: &[ExprId]) -> Result<otf_sqldb_format::Collation> {
        for argument in arguments {
            if let Some(collation) = self.resolved.collation(*argument)? {
                return Ok(collation);
            }
        }
        Ok(PLAIN.collation)
    }

    fn narrow(&self, expr: ExprId) -> Result<()> {
        if self.resolved.width(expr) == 1 {
            Ok(())
        } else {
            Err(unsupported("row values, for now"))
        }
    }

    fn comparison(&self, left: ExprId, right: ExprId) -> Result<Comparison> {
        self.narrow(left)?;
        self.narrow(right)?;
        let how = self.resolved.comparisons(left, right)?;
        how.first().copied().ok_or_else(|| internal("a comparison"))
    }
}

/// How a part of an index is ordered. A name that is no collation is not used.
fn key_order(part: &IndexPart) -> KeyOrder {
    let name = part.collation.as_deref();
    KeyOrder {
        collation: name.and_then(collation).unwrap_or_default(),
        descending: part.descending,
    }
}

/// Where the rows of a table start, and the place of each column in them. A column
/// that is not stored has none.
fn layout(table: &Table) -> Result<(Option<otf_sqldb_format::PageNumber>, Vec<Option<u32>>)> {
    if !table.without_rowid() {
        let mut next = 0_u32;
        let places = table.columns.iter().map(|column| {
            let stored = !matches!(&column.generated, Some(Generated { stored: false, .. }));
            let place = stored.then_some(next);
            next = next.saturating_add(u32::from(stored));
            place
        });
        return Ok((table.root, places.collect()));
    }
    let mut keys = table.indexes.iter();
    let key = keys
        .find(|index| index.origin == Origin::PrimaryKey)
        .ok_or_else(|| internal("a table without a key"))?;
    let mut places = vec![None; table.columns.len()];
    for (place, part) in key.parts.iter().enumerate() {
        if let Some(collation) = &part.collation
            && self::collation(collation).is_none()
        {
            return Err(unknown_collation(collation).into());
        }
        let Indexed::Column(column) = part.value else {
            return Err(internal("a key"));
        };
        if let Some(own @ None) = places.get_mut(column) {
            *own = Some(count(place)?);
        }
    }
    Ok((table.root, places))
}

fn literal_value(literal: &Literal) -> OwnedValue {
    match literal {
        Literal::Null => OwnedValue::Null,
        Literal::Integer(value) => OwnedValue::Integer(*value),
        Literal::Real(value) => OwnedValue::Real(*value),
        Literal::Text(text) => OwnedValue::text(text),
        Literal::Blob(bytes) => OwnedValue::Blob((**bytes).into()),
    }
}

/// What a row holds that was written before the column was added. SQLite adds only
/// columns whose default needs no calculation.
fn default(table: &Table, column: usize) -> Result<OwnedValue> {
    let Some(column) = table.columns.get(column) else {
        return Err(internal("a column"));
    };
    let value = column
        .default
        .as_ref()
        .and_then(|default| written(table.definition.tree(), default.expr));
    let value = value.unwrap_or_default();
    if let (OwnedValue::Real(_), Affinity::Text, Some(default)) =
        (&value, column.affinity, &column.default)
    {
        // An integer that is too large stays as it is written.
        let text = table.definition.text(default).replace('_', "");
        let sign = if text.contains('-') { "-" } else { "" };
        let part = |character| matches!(character, '(' | ')' | '+' | '-' | ' ');
        let digits = text.trim_matches(part);
        if digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Ok(OwnedValue::text(&format!("{sign}{digits}")));
        }
    }
    Ok(value.converted(column.affinity))
}

/// The value of an expression that is one, perhaps with a sign or a cast.
fn written(tree: &Tree, mut expr: WrittenId) -> Option<OwnedValue> {
    let mut around = Vec::new();
    let mut value = loop {
        expr = match tree.expr(expr) {
            Written::Column {
                table: None,
                column,
                ..
            } if column.quote == Quote::None => {
                let truth = [("true", 1), ("false", 0)];
                let mut truth = truth
                    .iter()
                    .filter(|(name, _)| same_name(name, &column.text));
                break OwnedValue::Integer(truth.next()?.1);
            }
            Written::Literal(literal) => break literal_value(literal),
            outer @ (Written::Unary(Unary::Minus | Unary::Plus, inner)
            | Written::Cast(inner, _)) => {
                around.push(outer);
                *inner
            }
            _ => return None,
        };
    };
    while let Some(outer) = around.pop() {
        value = match outer {
            Written::Unary(Unary::Minus, _) => match value {
                OwnedValue::Real(value) => OwnedValue::Real(-value),
                value => value.negated(),
            },
            Written::Cast(_, name) => value.cast(Affinity::of(&name.0)),
            _ => value,
        };
    }
    Some(value)
}
