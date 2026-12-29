//! From a statement with settled names to a program.
//!
//! What is still to be done is a list, so an expression can nest without the
//! compiler doing so. The parts of an expression write their results to registers
//! above those in use, and give them back.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use otf_sqldb_format::PageNumber;
use otf_sqldb_syntax::{
    Binary, Expr as Written, ExprId as WrittenId, Literal, Now, Quote, Tree, Unary,
};

use crate::access::{self, Access, Edge, Equal, Planner, Used, is_table, membership};
use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result};
use crate::program::{
    Builtin, CursorId, Instruction, KeyOrder, Program, Register, calculates, compares,
};
use crate::resolve::QueryLimits;
use crate::resolved::{
    Comparison, Expr, ExprId, Fixed, QueryId, Resolved, SourceId, SourceKind, TableExprs,
    collation, unknown_collation,
};
use crate::sort::{SortOrder, Sorting};
use crate::table::{Generated, Index, IndexPart, Indexed, Origin, Table, same_name};
use crate::value::{OwnedValue, PLAIN};

mod from;
mod query;
mod window;
mod write;

use query::{Adapted, Called};
use write::{Children, Remover, Scans};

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
    /// The same where it only matters whether it is true. `NULL` is as good as false
    /// then, and ends an `AND` early.
    Truth {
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
    /// The index that leads to its rows, where some columns can be read as well.
    index: Option<Through>,
}

/// An index on the way to a table.
struct Through {
    cursor: CursorId,
    root: PageNumber,
    /// Where each column is in its entries, and the row number.
    places: BTreeMap<Option<usize>, u32>,
}

/// Something that is written behind the statement, and called from where it is used.
#[derive(Clone)]
enum Routine {
    /// A generated column that is calculated once for each row: where that starts, and
    /// where the value goes.
    Column {
        env: usize,
        source: SourceId,
        column: usize,
        label: Label,
        value: Register,
    },
    Query {
        query: QueryId,
        env: usize,
        label: Label,
        sink: Sink,
        /// Says whether it ran, for one that need not run again.
        ran: Option<Register>,
        /// For one that gives its rows one by one, the register for its place and the
        /// one that says that it ended.
        routine: Option<(Register, Register)>,
    },
    /// Removes a row of the table with this name.
    Remove(Box<str>),
    /// Looks for rows that refer to a key, by the number of the foreign key.
    Children(usize),
    /// Checks the foreign keys that had no parent.
    Checks,
}

/// Where the rows of a source are.
enum RowsOf<'a> {
    Table(Stored<'a>),
    /// A row in registers, and the list of these.
    Registers {
        first: Register,
        list: u32,
    },
}

/// What names mean at a place in the program. What is not here is further out.
#[derive(Default)]
struct Env<'a> {
    outside: Option<usize>,
    stored: BTreeMap<SourceId, RowsOf<'a>>,
    /// Aggregates of a group that are in a register.
    ready: BTreeMap<ExprId, Register>,
    /// Columns that are in a register, whatever their source is at. Without a place,
    /// the row number.
    columns: BTreeMap<(SourceId, Option<usize>), Register>,
    /// The sources of which all columns that are used are there.
    kept: BTreeSet<SourceId>,
    /// The row that the parts of a recursive query see.
    recursive: BTreeMap<QueryId, Register>,
}

/// What a query is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Use {
    /// All rows, to go through them.
    Store,
    /// The first.
    Value,
    /// Whether there is one.
    Exists,
    /// All rows, to look for this value with `IN`.
    Set(ExprId),
}

/// Where the rows of a query go.
#[derive(Clone)]
enum Sink {
    Host,
    /// Nowhere: what counts is that it ran.
    Nowhere,
    /// To whoever called the routine.
    Yield {
        first: Register,
        routine: Register,
    },
    Store(u32),
    Set {
        set: u32,
        adapt: Adapted,
    },
    First(Register),
    Exists(Register),
    /// Into a set, or out of it.
    Add(u32),
    /// Adds only what is not there.
    Fresh(u32),
    Remove(u32),
    /// From one set into another, if they are in the first.
    Keep {
        from: u32,
        to: u32,
    },
    /// Into the queue of a recursive query, unless `seen` before: the columns it is
    /// ordered by, a number, and the row.
    Queue {
        set: u32,
        seen: Option<u32>,
        number: Register,
        keys: Rc<[u32]>,
    },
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
    /// The first is outside of all.
    envs: Vec<Env<'a>>,
    env: usize,
    routines: Vec<Routine>,
    /// The generated columns that have a routine: where it starts, and where the value
    /// goes.
    known: BTreeMap<(usize, SourceId, usize), (Label, Register)>,
    /// The queries that have a routine for this use.
    called: BTreeMap<(QueryId, usize, Use), Called>,
    /// For each query a register that says whether it ran, and then those of a row.
    results: BTreeMap<QueryId, Register>,
    /// Whether what is being compiled can run several times.
    again: bool,
    expr_uses: RefCell<BTreeMap<ExprId, Rc<BTreeSet<SourceId>>>>,
    query_uses: RefCell<BTreeMap<QueryId, Rc<BTreeSet<SourceId>>>>,
    used: Rc<Used>,
    scans: &'a Scans,
    /// Where loops over stores end, by where they start.
    ends: BTreeMap<Label, Label>,
    /// By the names of their tables in lower case.
    removers: BTreeMap<Box<str>, Remover>,
    /// By the number of a foreign key, as all that follows.
    children: BTreeMap<usize, Children>,
    /// What `RETURNING` shows of each row, the source that stands for the row, and
    /// where the results wait for the end.
    returning: Option<(SourceId, &'a [ExprId], u32)>,
    checks: Option<Label>,
}

/// A loop over rows: the cursor that moves, where it goes on with the next row, and
/// where it goes after the last.
struct Loop {
    cursor: CursorId,
    top: Label,
    over: Label,
    /// Whether it goes from the last to the first.
    back: bool,
}

/// What a query is sorted by.
#[derive(Debug, Clone, Copy)]
enum SortKey {
    Expr(ExprId),
    /// A column of the result.
    Column(usize),
}

/// What happens to the rows of a query.
#[derive(Clone)]
struct Output {
    /// The registers of a row, and how many they are.
    first: Register,
    width: usize,
    limit: Option<Register>,
    offset: Option<Register>,
    /// Where to go when `LIMIT` is reached.
    end: Label,
    order_by: Vec<(SortKey, SortOrder)>,
    /// What sorts them, unless they come sorted.
    sorter: Option<u32>,
    /// What can do so, while that is open.
    spare: Option<u32>,
    /// The rows there were, for `DISTINCT`.
    set: Option<u32>,
    /// Whether rows that repeat follow each other.
    adjacent: bool,
    /// Whether the rows only have to keep equal ones together, in any order.
    together: bool,
    /// What the rows are collected as, if window functions need them all.
    windows: Option<Rc<window::Collected>>,
    sink: Sink,
}

impl Output {
    /// For rows that are not given to anyone in this way.
    fn none(end: Label) -> Self {
        Self {
            first: 0,
            width: 0,
            limit: None,
            offset: None,
            end,
            order_by: Vec::new(),
            sorter: None,
            spare: None,
            set: None,
            adjacent: false,
            together: false,
            windows: None,
            sink: Sink::Host,
        }
    }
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
    let scans = Scans::new(resolved);
    let mut compiler = Compiler::new(resolved, &scans, limits, planner)?;
    match (resolved.root, resolved.root_write) {
        (Some(query), _) => compiler.query(query, Sink::Host)?,
        (None, Some(write)) => compiler.statement(write)?,
        (None, None) => return Err(internal("a statement")),
    }
    let mut program = compiler.finish()?;
    // What it calls, and what that calls.
    let mut left = limits.instructions.saturating_sub(program.code.len());
    let mut done = 0;
    while let Some(own) = scans.program(done) {
        done = done.saturating_add(1);
        let mut compiler = Compiler::called(resolved, &scans, left, planner);
        compiler.program_of(own)?;
        let mut called = compiler.finish()?;
        left = left.saturating_sub(called.code.len());
        program.plan.append(&mut called.plan);
        program.called.push(called);
    }
    program.triggers = scans.triggers();
    program.recursive = limits.recursive_triggers;
    program.verify()?;
    Ok(program)
}

/// A program that checks a foreign key which a row broke for a while, with its values
/// as parameters. Fails if one still does. `None` if there is no such key any more.
///
/// # Errors
///
/// When the key makes no sense, or as [`compile`].
pub fn check_later(
    later: &crate::machine::Later,
    schema: &crate::Schema,
    limits: &QueryLimits,
) -> Result<Option<Program>> {
    let Some(resolved) = crate::resolve::later(later, schema, limits)? else {
        return Ok(None);
    };
    let scans = Scans::new(&resolved);
    let mut compiler = Compiler::new(&resolved, &scans, limits, Planner::default())?;
    compiler.program.writes = true;
    compiler.check_key()?;
    compiler.links()?;
    whole(compiler).map(Some)
}

/// A program that makes the entries of an index, which is empty and one of the table
/// that this defines.
pub(crate) fn fill(resolved: &Resolved, index: usize, limits: &QueryLimits) -> Result<Program> {
    let scans = Scans::of_table(resolved);
    // An index cannot be read while it is made.
    let planner = Planner::PLAIN;
    let mut compiler = Compiler::new(resolved, &scans, limits, planner)?;
    compiler.fill(index)?;
    whole(compiler)
}

/// The program of a compiler that calls no others.
fn whole(compiler: Compiler<'_>) -> Result<Program> {
    let program = compiler.finish()?;
    program.verify()?;
    Ok(program)
}

/// Where the values of a row are that is to be checked. The first is its number, or
/// `NULL`.
pub(crate) struct Inspection {
    /// The first column, as it is stored.
    pub columns: usize,
    /// Whether a `CHECK` failed.
    pub failed: usize,
    /// For each index but the tree of the table itself, whether it should have the row,
    /// followed by the parts of the entry.
    pub indexes: Vec<(usize, usize)>,
}

/// A program that gives all there is to check about each row of the table that this
/// defines.
pub(crate) fn inspect(resolved: &Resolved, limits: &QueryLimits) -> Result<(Program, Inspection)> {
    let scans = Scans::of_table(resolved);
    // The indexes are what is checked.
    let planner = Planner::PLAIN;
    let mut compiler = Compiler::new(resolved, &scans, limits, planner)?;
    let inspection = compiler.inspect()?;
    Ok((whole(compiler)?, inspection))
}

/// A program that gives the rows that break one of these foreign keys.
pub(crate) fn broken_keys(resolved: &Resolved, limits: &QueryLimits) -> Result<Program> {
    let scans = Scans::of_children(resolved);
    // An index may not match the rows, which are what is checked.
    let planner = Planner::PLAIN;
    let mut compiler = Compiler::new(resolved, &scans, limits, planner)?;
    compiler.broken_keys()?;
    whole(compiler)
}

/// A program that gives these rows.
#[must_use]
pub fn constant_rows(names: &[&str], rows: Vec<Vec<OwnedValue>>) -> Program {
    let mut program = Program {
        columns: names.iter().map(|name| (*name).into()).collect(),
        registers: u32::try_from(names.len()).unwrap_or(u32::MAX),
        ..Program::default()
    };
    for row in rows {
        for (value, to) in row.into_iter().zip(0..program.registers) {
            let constant = u32::try_from(program.constants.len()).unwrap_or(u32::MAX);
            program.constants.push(value);
            program.code.push(Instruction::Constant { constant, to });
        }
        program.code.push(Instruction::Row);
    }
    program.code.push(Instruction::Halt);
    program
}

impl Stored<'_> {
    /// Where a column is in an entry of the index that leads to the row.
    fn in_index(&self, column: Option<usize>) -> Option<(CursorId, u32)> {
        let index = self.index.as_ref()?;
        let place = index.places.get(&column)?;
        Some((index.cursor, *place))
    }
}

impl<'a> Compiler<'a> {
    /// For a program that others call, of at most so many instructions.
    fn called(resolved: &'a Resolved, scans: &'a Scans, most: usize, planner: Planner) -> Self {
        Compiler {
            resolved,
            scans,
            ends: BTreeMap::new(),
            removers: BTreeMap::new(),
            children: BTreeMap::new(),
            returning: None,
            checks: None,
            planner,
            most,
            program: Program::default(),
            labels: Vec::new(),
            work: Vec::new(),
            next: 0,
            envs: vec![Env::default()],
            env: 0,
            routines: Vec::new(),
            known: BTreeMap::new(),
            called: BTreeMap::new(),
            results: BTreeMap::new(),
            again: false,
            expr_uses: RefCell::default(),
            query_uses: RefCell::default(),
            used: Rc::new(access::used(resolved)),
        }
    }

    fn new(
        resolved: &'a Resolved,
        scans: &'a Scans,
        limits: &QueryLimits,
        planner: Planner,
    ) -> Result<Self> {
        let mut compiler = Self::called(resolved, scans, limits.instructions, planner);
        compiler.program.columns = resolved.names().to_vec();
        // A trigger's own come with its program.
        let own = resolved
            .root_write
            .map(|write| resolved.within_write(write, true));
        match own {
            Some(own) => compiler.keep_results(own.queries)?,
            None => compiler.keep_results((0..).map(QueryId).take(resolved.queries().len()))?,
        }
        Ok(compiler)
    }

    /// Takes the registers for the results of queries.
    fn keep_results(&mut self, queries: impl IntoIterator<Item = QueryId>) -> Result<()> {
        for query in queries {
            let width = self.resolved.query(query).columns.len();
            let first = self.take(width.saturating_add(1))?;
            self.results.insert(query, first);
        }
        Ok(())
    }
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

    /// Finds out now whether an expression is true.
    fn truth(&mut self, expr: ExprId, to: Register) -> Result<()> {
        self.plan([Work::Truth {
            expr,
            row: None,
            to,
        }]);
        self.run()
    }

    fn run(&mut self) -> Result<()> {
        while let Some(work) = self.work.pop() {
            match work {
                Work::Value { expr, row, to } => self.expand(expr, row, to, false)?,
                Work::Truth { expr, row, to } => self.expand(expr, row, to, true)?,
                Work::Emit(instruction) => self.emit(instruction)?,
                Work::Here(label) => self.here(label)?,
                Work::Release(register) => self.next = register,
            }
        }
        Ok(())
    }

    /// What names mean from here on, beside what they meant.
    fn nest(&mut self) {
        let outside = Some(self.env);
        self.env = self.envs.len();
        self.envs.push(Env {
            outside,
            ..Env::default()
        });
    }

    fn env_mut(&mut self) -> Result<&mut Env<'a>> {
        let env = self.envs.get_mut(self.env);
        env.ok_or_else(|| internal("what names mean"))
    }

    /// From the innermost outwards, with their numbers.
    fn envs(&self) -> impl Iterator<Item = (usize, &Env<'a>)> {
        let env = |place: usize| self.envs.get(place).map(|env| (place, env));
        std::iter::successors(env(self.env), move |(_, own)| env(own.outside?))
    }

    /// The registers of the columns of a source that was put in a store or a group.
    fn columns_kept(&self, source: SourceId) -> Option<Vec<Register>> {
        let (_, env) = self.envs().find(|(_, env)| env.kept.contains(&source))?;
        let all = (source, None)..=(source, Some(usize::MAX));
        Some(env.columns.range(all).map(|(_, to)| *to).collect())
    }

    /// The row that the parts of a recursive query see.
    fn recursive_row(&self, query: QueryId) -> Result<Register> {
        let found = self
            .envs()
            .find_map(|(_, env)| env.recursive.get(&query).copied());
        found.ok_or_else(|| internal("a recursive query"))
    }

    /// Writes the routines, and fills in where labels are.
    fn finish(mut self) -> Result<Program> {
        self.emit(Instruction::Halt)?;
        // One can ask for others.
        let mut done = 0;
        while let Some(routine) = self.routines.get(done).cloned() {
            done = done.saturating_add(1);
            // It is called where any register may be in use.
            self.next = self.program.registers;
            match routine {
                Routine::Column {
                    env,
                    source,
                    column,
                    label,
                    value,
                } => {
                    self.env = env;
                    self.generated(source, column, label, value)?;
                }
                Routine::Query {
                    query,
                    env,
                    label,
                    sink,
                    ran,
                    routine,
                } => {
                    self.env = env;
                    self.program.plan.push(format!("SUBQUERY {}", query.0));
                    self.query_routine(query, label, sink, ran, routine)?;
                }
                Routine::Remove(table) => {
                    self.env = 0;
                    self.remover(&table)?;
                }
                Routine::Children(link) => {
                    self.env = 0;
                    self.children_routine(link)?;
                }
                Routine::Checks => {
                    self.env = 0;
                    self.checks_routine()?;
                }
            }
        }
        for instruction in &mut self.program.code {
            if let Some(at) = instruction.target() {
                let place = self.labels.get(*at as usize).copied().flatten();
                *at = place.ok_or_else(|| internal("a label"))?;
            }
        }
        Ok(self.program)
    }

    /// The end of a loop over rows.
    fn leave(&mut self, scan: &Loop, done: Label) -> Result<()> {
        self.emit(Instruction::Next {
            cursor: scan.cursor,
            back: scan.back,
            at: scan.top,
        })?;
        if scan.over != done {
            self.emit(Instruction::Jump { at: scan.over })?;
        }
        Ok(())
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
        let back = access.back;
        if back {
            std::mem::swap(&mut low, &mut high);
        }
        self.emit(match low {
            Some(value) => Instruction::SeekRow {
                cursor,
                back,
                value,
                at: over,
            },
            None => Instruction::First {
                cursor,
                back,
                at: over,
            },
        })?;
        let top = self.label()?;
        self.here(top)?;
        if let Some(value) = high {
            self.emit(Instruction::PastRow {
                cursor,
                back,
                value,
                at: over,
            })?;
        }
        Ok(Loop {
            cursor,
            top,
            over,
            back,
        })
    }

    /// Goes through the entries of an index, and if it is to `find` them, from each to
    /// its row in the table.
    fn by_key(
        &mut self,
        (id, table_cursor): (SourceId, CursorId),
        table: &Table,
        index: &Index,
        access: &Access<'a>,
        done: Label,
        find: bool,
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
        let back = access.back;
        // Backwards it starts before what is behind the end.
        let (start, end) = if back {
            (end.map(|(key, exclusive)| (key, !exclusive)), start)
        } else {
            (start, end)
        };
        let first = match start {
            Some((key, after)) => Instruction::Seek {
                cursor,
                back,
                key: self.key(key)?,
                after,
                at: over,
            },
            None => Instruction::First {
                cursor,
                back,
                at: over,
            },
        };
        self.emit(first)?;
        let top = self.label()?;
        self.here(top)?;
        if let Some((key, equal)) = end {
            let key = self.key(key)?;
            self.emit(Instruction::Past {
                cursor,
                back,
                key,
                equal,
                at: over,
            })?;
        }
        if !own && find {
            self.find(cursor, index, table_cursor, table)?;
            let mut places = BTreeMap::new();
            for (place, part) in index.parts.iter().enumerate() {
                let column = match part.value {
                    Indexed::Column(column) => Some(column),
                    Indexed::Rowid => None,
                    Indexed::Expr(_) => continue,
                };
                places.entry(column).or_insert(count(place)?);
            }
            let root = index.root.ok_or_else(|| internal("an index not stored"))?;
            let through = Through {
                cursor,
                root,
                places,
            };
            if let Some(RowsOf::Table(stored)) = self.env_mut()?.stored.get_mut(&id) {
                stored.index = Some(through);
            }
        }
        Ok(Loop {
            cursor,
            top,
            over,
            back,
        })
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
            let later = true;
            return self.emit(Instruction::FindRow {
                cursor,
                value,
                later,
            });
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
        let later = true;
        self.emit(Instruction::Find { cursor, key, later })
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
                    loops.push((first, Some(count), to));
                }
                Equal::Query(query, value) => {
                    let called = self.routine(*query, Use::Set(*value))?;
                    self.emit(Instruction::Enter { at: called.label })?;
                    loops.push((called.place, None, to));
                }
            }
        }
        let mut over = done;
        for (first, count, to) in loops {
            let given = self.take(1)?;
            let Some(count) = count else {
                let constant = self.constant(OwnedValue::Null)?;
                self.emit(Instruction::Constant {
                    constant,
                    to: given,
                })?;
                let next = self.label()?;
                self.here(next)?;
                self.emit(Instruction::SetItem {
                    set: first,
                    last: given,
                    to,
                    at: over,
                })?;
                over = next;
                continue;
            };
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
    fn open_table(&mut self, id: SourceId) -> Result<(CursorId, u32)> {
        let resolved = self.resolved;
        let source = resolved.source(id);
        let table = match &source.kind {
            SourceKind::Table(table) => table,
            _ => return Err(internal("a source of rows")),
        };
        let places = layout(table)?;
        let cursor = self.program.cursors;
        self.program.cursors = cursor.saturating_add(1);
        let list = count(self.program.lists.len())?;
        self.program.lists.push(Vec::new());
        let values = self.calculated(table, &places)?;
        let mut tables = resolved.tables().iter();
        let stored = Stored {
            cursor,
            table,
            own: tables.find(|own| own.table.name == table.name),
            places,
            values,
            list,
            index: None,
        };
        self.env_mut()?.stored.insert(id, RowsOf::Table(stored));
        self.open_cursor(cursor, table)?;
        Ok((cursor, list))
    }

    /// Registers for the columns that are not stored.
    fn calculated(
        &mut self,
        table: &Table,
        places: &[Option<u32>],
    ) -> Result<Vec<Option<Register>>> {
        let places = places.iter().enumerate();
        places
            .map(|(column, place)| {
                let calculated = place.is_none() && table.rowid_column != Some(column);
                calculated.then(|| self.take(2)).transpose()
            })
            .collect()
    }

    /// Does nothing if it is open.
    fn open_cursor(&mut self, cursor: CursorId, table: &Table) -> Result<()> {
        self.emit(Instruction::Open {
            cursor,
            root: table
                .root
                .ok_or_else(|| internal("a table that is not stored"))?,
            keyed: table.without_rowid(),
        })
    }

    /// The routine of a generated column.
    fn generated(
        &mut self,
        source: SourceId,
        column: usize,
        label: Label,
        value: Register,
    ) -> Result<()> {
        let RowsOf::Table(stored) = self.rows_of(source, None)?.2 else {
            return Err(internal("a generated column"));
        };
        let cursor = stored.cursor;
        let expr = stored
            .own
            .and_then(|own| own.generated.get(column).copied()?);
        let (Some(expr), Some(own)) = (expr, stored.table.columns.get(column)) else {
            return Err(internal("a generated column"));
        };
        let affinity = own.affinity;
        let ready = value.saturating_add(1);
        let end = self.label()?;
        let constant = self.constant(OwnedValue::Null)?;
        self.here(label)?;
        self.plan([
            Work::Emit(Instruction::JumpIf {
                value: ready,
                at: end,
            }),
            Work::Emit(Instruction::Constant {
                constant,
                to: value,
            }),
            Work::Emit(Instruction::IfNullRow { cursor, at: end }),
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
        self.run()
    }

    /// Where the rows of a source are, or those of the `row` that it stands for, and
    /// what says so.
    fn rows_of(
        &self,
        source: SourceId,
        row: Option<SourceId>,
    ) -> Result<(usize, SourceId, &RowsOf<'a>)> {
        let mut found = self.envs().filter_map(|(place, env)| {
            let own = |id| env.stored.get(&id).map(|rows| (place, id, rows));
            own(source).or_else(|| own(row?))
        });
        let found = found.next();
        found.ok_or_else(|| internal("a source that is not open"))
    }

    /// The register that already has a column.
    fn kept(
        &self,
        source: SourceId,
        column: Option<usize>,
        row: Option<SourceId>,
    ) -> Option<Register> {
        if row.is_some() {
            // Of the table itself, for a column that is not calculated yet.
            return None;
        }
        let mut found = self
            .envs()
            .filter_map(|(_, env)| env.columns.get(&(source, column)));
        found.next().copied()
    }

    fn rowid(&mut self, source: SourceId, row: Option<SourceId>, to: Register) -> Result<()> {
        if let Some(from) = self.kept(source, None, row) {
            return self.emit(Instruction::Copy { from, to });
        }
        let cursor = match self.rows_of(source, row)?.2 {
            RowsOf::Table(stored) => {
                if let Some((cursor, place)) = stored.in_index(None) {
                    return self.entry(cursor, place, to);
                }
                Some(stored.cursor)
            }
            RowsOf::Registers { .. } => None,
        };
        match cursor {
            Some(cursor) => self.emit(Instruction::Rowid { cursor, to }),
            // Rows of a query have none.
            None => {
                let constant = self.constant(OwnedValue::Null)?;
                self.emit(Instruction::Constant { constant, to })
            }
        }
    }

    fn column(
        &mut self,
        (source, column): (SourceId, usize),
        row: Option<SourceId>,
        to: Register,
    ) -> Result<()> {
        if let Some(from) = self.kept(source, Some(column), row) {
            return self.emit(Instruction::Copy { from, to });
        }
        let (env, source, rows) = self.rows_of(source, row)?;
        let stored = match rows {
            RowsOf::Table(stored) => stored,
            RowsOf::Registers { first, .. } => {
                let from = first.saturating_add(count(column)?);
                return self.emit(Instruction::Copy { from, to });
            }
        };
        let cursor = stored.cursor;
        let table = stored.table;
        if table.rowid_column == Some(column) {
            return match stored.in_index(None) {
                Some((cursor, place)) => self.entry(cursor, place, to),
                None => self.emit(Instruction::Rowid { cursor, to }),
            };
        }
        let own = table
            .columns
            .get(column)
            .ok_or_else(|| internal("a column"))?;
        if let Some((cursor, place)) = stored.in_index(Some(column)) {
            self.entry(cursor, place, to)?;
            if own.affinity == Affinity::Real {
                self.emit(Instruction::Widen { value: to })?;
            }
            return Ok(());
        }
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
                self.emit(Instruction::Widen { value: to })?;
            }
            return Ok(());
        }
        let list = stored.list;
        let value = stored.values.get(column).copied().flatten();
        let known = self.known.get(&(env, source, column)).copied();
        let (label, value) = if let Some(known) = known {
            known
        } else {
            let label = self.label()?;
            let value = value.ok_or_else(|| internal("a generated column"))?;
            if let Some(list) = self.program.lists.get_mut(list as usize) {
                list.push(value.saturating_add(1));
            }
            self.known.insert((env, source, column), (label, value));
            self.routines.push(Routine::Column {
                env,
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

    /// Reads a part of an entry of an index.
    fn entry(&mut self, cursor: CursorId, place: u32, to: Register) -> Result<()> {
        let missing = self.constant(OwnedValue::Null)?;
        self.emit(Instruction::Column {
            cursor,
            place,
            missing,
            to,
        })
    }

    /// Writes an expression, or plans its parts. With `truth`, only whether it is true
    /// matters.
    fn expand(
        &mut self,
        expr: ExprId,
        row: Option<SourceId>,
        to: Register,
        truth: bool,
    ) -> Result<()> {
        use Instruction as I;
        let resolved = self.resolved;
        let before = self.next;
        let value = |expr: ExprId, to| Work::Value { expr, row, to };
        let part = |expr: ExprId, to| match truth {
            true => Work::Truth { expr, row, to },
            false => value(expr, to),
        };
        // Goes to the end if the first half decides it.
        let decide = |and: bool, value, at| match and && truth {
            true => Work::Emit(I::JumpUnless { value, at }),
            false => Work::Emit(I::Decide { and, value, at }),
        };
        let written = resolved.expr(expr);
        match written {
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
            Expr::Rowid(source) => self.rowid(*source, row, to),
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
                    part(*left, to),
                    decide(and, to, end),
                    part(*right, other),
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
                let operator = *operator;
                let width = resolved.width(*left);
                if width > 1 {
                    // There is no room for a row at `to`.
                    let one = self.take(width.saturating_add(resolved.width(*right)))?;
                    let two = one.saturating_add(count(width)?);
                    let compared = self.compared(operator, (*left, one), (*right, two), to)?;
                    self.plan([
                        value(*left, one),
                        value(*right, two),
                        Work::Emit(compared),
                        Work::Release(before),
                    ]);
                    return Ok(());
                }
                let other = self.take(resolved.width(*right))?;
                let instruction = if calculates(operator) {
                    I::Calculate {
                        operator,
                        left: to,
                        right: other,
                        to,
                    }
                } else if compares(operator) {
                    self.compared(operator, (*left, to), (*right, other), to)?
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
                let first = self.take(resolved.width(*inner))?;
                let wide = resolved.width(*low).max(resolved.width(*high));
                let other = self.take(wide)?;
                let end = self.label()?;
                let (own, low) = ((*inner, first), (*low, other));
                let high = (*high, other);
                let low_half = self.compared(Binary::GreaterEqual, own, low, to)?;
                let high_half = self.compared(Binary::LessEqual, own, high, other)?;
                let mut steps = vec![
                    value(*inner, first),
                    value(low.0, other),
                    Work::Emit(low_half),
                    // `NOT` makes something else of false than of `NULL`.
                    match negated {
                        true => Work::Emit(I::Decide {
                            and: true,
                            value: to,
                            at: end,
                        }),
                        false => decide(true, to, end),
                    },
                    value(high.0, other),
                    Work::Emit(high_half),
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
                let wide = branches.iter().map(|(when, _)| resolved.width(*when));
                let wide = wide.max().unwrap_or(1);
                let first = self.take(base.map_or(1, |base| resolved.width(base)))?;
                let other = self.take(wide)?;
                let end = self.label()?;
                let mut steps = Vec::new();
                steps.extend(base.map(|base| value(base, first)));
                for (when, then) in branches {
                    let next = self.label()?;
                    steps.push(match base {
                        Some(_) => value(*when, other),
                        None => Work::Truth {
                            expr: *when,
                            row,
                            to: other,
                        },
                    });
                    if let Some(base) = base {
                        let (one, two) = ((*base, first), (*when, other));
                        let compared = self.compared(Binary::Equal, one, two, other)?;
                        steps.push(Work::Emit(compared));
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
            Expr::Call(function, arguments, fixed) => {
                self.call(function.name, arguments, *fixed, row, to)
            }
            Expr::Now(now) => {
                let name = match now {
                    Now::Date => "date",
                    Now::Time => "time",
                    Now::Timestamp => "datetime",
                };
                self.call(name, &[], Fixed::No, row, to)
            }
            Expr::InQuery {
                negated,
                value: inner,
                query,
            } => {
                let width = resolved.width(*inner);
                let first = self.take(width)?;
                let called = self.routine(*query, Use::Set(*inner))?;
                let how = resolved.members(*inner, *query)?;
                let mut steps = vec![value(*inner, first)];
                for (value, how) in (first..).zip(how) {
                    if let Some(affinity) = how.affinity {
                        steps.push(Work::Emit(I::Adapt { value, affinity }));
                    }
                }
                steps.extend([
                    Work::Emit(I::Enter { at: called.label }),
                    Work::Emit(I::Member {
                        set: called.place,
                        first,
                        to,
                    }),
                ]);
                if *negated {
                    steps.push(Work::Emit(I::Not { value: to, to }));
                }
                steps.push(Work::Release(before));
                self.plan(steps);
                Ok(())
            }
            Expr::Exists(query) => {
                let called = self.routine(*query, Use::Exists)?;
                self.emit(I::Enter { at: called.label })?;
                self.emit(I::Copy {
                    from: called.place,
                    to,
                })
            }
            Expr::Subquery(query) => {
                let called = self.routine(*query, Use::Value)?;
                self.emit(I::Enter { at: called.label })?;
                self.copy_row(called.place, to, resolved.width(expr))
            }
            Expr::Row(values) => {
                let steps: Vec<_> = values
                    .iter()
                    .zip(to..)
                    .map(|(one, to)| value(*one, to))
                    .collect();
                self.plan(steps);
                Ok(())
            }
            Expr::Aggregate(_) | Expr::Window(..) => {
                let from = self
                    .envs()
                    .find_map(|(_, env)| env.ready.get(&expr).copied());
                let from = from.ok_or_else(|| internal("an aggregate out of its place"))?;
                self.emit(I::Copy { from, to })
            }
            Expr::Raise(conflict, message) => self.raise(*conflict, *message, to),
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
        fixed: Fixed,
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
                        Work::Truth {
                            expr: *when,
                            row,
                            to: test,
                        },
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
            _ => Builtin::of(name)
                .ok_or_else(|| unsupported(format!("the function {name}(), for now")))?,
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
                collation: self.first_collation(arguments)?,
                fixed,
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

    /// The comparison of two values, or rows, that are in registers.
    fn compared(
        &mut self,
        operator: Binary,
        (one, left): (ExprId, Register),
        (two, right): (ExprId, Register),
        to: Register,
    ) -> Result<Instruction> {
        let how = self.resolved.comparisons(one, two)?;
        if let [how] = how[..] {
            return Ok(Instruction::Compare {
                operator,
                how,
                left,
                right,
                to,
            });
        }
        let place = count(self.program.comparisons.len())?;
        self.program.comparisons.push(how);
        Ok(Instruction::CompareRows {
            operator,
            how: place,
            left,
            right,
            to,
        })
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

/// The place of each column in the rows of a table. A column that is not stored has none.
fn layout(table: &Table) -> Result<Vec<Option<u32>>> {
    if !table.without_rowid() {
        let mut next = 0_u32;
        let places = table.columns.iter().map(|column| {
            let stored = !matches!(&column.generated, Some(Generated { stored: false, .. }));
            let place = stored.then_some(next);
            next = next.saturating_add(u32::from(stored));
            place
        });
        return Ok(places.collect());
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
    Ok(places)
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
pub(crate) fn default(table: &Table, column: usize) -> Result<OwnedValue> {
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
pub(crate) fn written(tree: &Tree, mut expr: WrittenId) -> Option<OwnedValue> {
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
