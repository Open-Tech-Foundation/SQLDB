//! What a database's schema demands of its rows and indexes, checked:
//! `integrity_check`, `quick_check` and `foreign_key_check`.
//!
//! That pages and trees are whole is checked by the storage crate. This looks at each
//! row of a table, and at each entry of its indexes.

use std::cmp::Ordering;
use std::sync::Arc;

use otf_sqldb_format::{KeyPart, PageNumber, Record, Value};
use otf_sqldb_storage::{Cursor, Source};

use crate::affinity::Affinity;
use crate::compile::{Inspection, broken_keys, inspect};
use crate::error::{Error, ErrorKind, Result};
use crate::host::Session;
use crate::machine::{Row, RunLimits, Stop};
use crate::program::Program;
use crate::resolve::{QueryLimits, links, own_expressions};
use crate::resolved::{collation, unknown_collation};
use crate::schema::Schema;
use crate::table::{Index, IndexPart, Indexed, Table, TableKind};
use crate::value::OwnedValue;

/// How a [`Checker`] works.
#[allow(missing_docs)]
pub struct Checking<'a> {
    pub query: &'a QueryLimits,
    pub run: RunLimits,
    pub stop: Option<Stop<'a>>,
    pub session: Session<'a>,
    /// Whether to leave out what takes longest: that each row has its entries.
    pub quick: bool,
    /// How many problems to look for.
    pub most: usize,
}

/// Checks tables, one after another.
pub struct Checker<'a, S> {
    source: &'a S,
    checking: &'a Checking<'a>,
    problems: Vec<String>,
    /// All that was done, in instructions.
    steps: u64,
    /// When to ask again whether to stop.
    ask: u64,
    memory: usize,
}

/// Whether to go on.
#[derive(PartialEq, Eq)]
enum Next {
    More,
    /// There are as many problems as were asked for.
    Enough,
}

/// Between two questions whether to stop.
const PATIENCE: u64 = 1000;
/// So many bytes count as one instruction.
const BYTES: usize = 64;

fn internal(what: &str) -> Error {
    ErrorKind::Internal(what.to_owned()).into()
}

/// Whether an error is about what is checked, and no reason to stop.
fn is_finding(error: &Error) -> bool {
    match &error.kind {
        ErrorKind::Storage(error) => matches!(error, otf_sqldb_storage::Error::Page(..)),
        ErrorKind::Limit(_) | ErrorKind::Interrupted | ErrorKind::Internal(_) => false,
        _ => true,
    }
}

/// What a value is, if a column must not hold it.
fn wrong_type(table: &Table, column: usize, value: &OwnedValue) -> Option<String> {
    let own = table.columns.get(column)?;
    let is = |kinds: &str| {
        kinds.contains(match value {
            OwnedValue::Null => return true,
            OwnedValue::Integer(_) => 'i',
            OwnedValue::Real(_) => 'r',
            OwnedValue::Text(_) => 't',
            OwnedValue::Blob(_) => 'b',
        })
    };
    let (right, kind) = if table.strict() {
        let right = match &*own.type_name {
            "INT" | "INTEGER" => is("i"),
            // Where that is shorter, it is stored as an integer.
            "REAL" => is("ir"),
            "TEXT" => is("t"),
            "BLOB" => is("b"),
            _ => true,
        };
        (right, format!("non-{}", own.type_name))
    } else {
        match own.affinity {
            Affinity::Blob => return None,
            Affinity::Text => (is("tb"), "NUMERIC".to_owned()),
            // One that is a number should have become one.
            _ => {
                let number = is("t") && !is_text(value);
                (!number, "TEXT".to_owned())
            }
        }
    };
    (!right).then_some(kind)
}

/// Whether a value stays a text in a column for numbers, or is none.
fn is_text(value: &OwnedValue) -> bool {
    match value {
        OwnedValue::Text(_) => {
            matches!(
                value.clone().converted(Affinity::Numeric),
                OwnedValue::Text(_)
            )
        }
        // `NULL`, which is no wrong type.
        _ => true,
    }
}

/// How the key of an entry stands to that of the one before.
struct Order {
    /// Of all parts, and of those of the key alone.
    all: Ordering,
    key: Ordering,
    /// Whether a part of the key is `NULL`, and may be.
    null: bool,
    /// The last part, if that is all there is.
    last: Option<i64>,
}

/// Whether `NULL` is allowed for a part of an index, which then is equal to none.
fn may_be_null(table: &Table, part: &IndexPart) -> bool {
    match part.value {
        Indexed::Column(column) => {
            let own = table.columns.get(column);
            own.is_none_or(|own| !own.not_null)
        }
        _ => true,
    }
}

/// Compares two entries of an index.
fn compare(
    table: &Table,
    index: &Index,
    before: Option<&[u8]>,
    entry: &[u8],
) -> otf_sqldb_format::Result<Order> {
    let few = otf_sqldb_format::Error::Corrupt("an index entry with too few values");
    let mut before = match before {
        Some(before) => Some(Record::parse(before)?.values()),
        None => None,
    };
    let mut values = Record::parse(entry)?.values();
    let mut order = Order {
        all: Ordering::Equal,
        key: Ordering::Equal,
        null: false,
        last: None,
    };
    if before.is_none() {
        (order.all, order.key) = (Ordering::Less, Ordering::Less);
    }
    let mut last = Value::Null;
    // Of a table itself the rest is no key, and rows older than a column are shorter.
    let parts = if index.root == table.root {
        index.key
    } else {
        index.parts.len()
    };
    for (place, part) in index.parts.iter().enumerate().take(parts) {
        last = values.next().ok_or(few)??;
        if place < index.key {
            order.null |= last == Value::Null && may_be_null(table, part);
        }
        if let Some(before) = &mut before
            && order.all.is_eq()
        {
            let collation = part.collation.as_deref().and_then(collation);
            let old = before.next().ok_or(few)??;
            let mut one = old.compare(&last, collation.unwrap_or_default());
            if part.descending {
                one = one.reverse();
            }
            order.all = one;
            if place < index.key {
                order.key = one;
            }
        }
    }
    if let (Value::Integer(rowid), None) = (last, values.next()) {
        order.last = Some(rowid);
    }
    Ok(order)
}

impl<'a, S: Source> Checker<'a, S> {
    /// For what `source` holds. `problems` are those known before, which count too.
    pub fn new(source: &'a S, checking: &'a Checking<'a>, problems: Vec<String>) -> Self {
        let known = problems.iter().map(String::len);
        Self {
            source,
            checking,
            steps: 0,
            ask: 0,
            memory: known.fold(0, usize::saturating_add),
            problems,
        }
    }

    /// Checks a table and its indexes. What is not stored is left out.
    ///
    /// # Errors
    ///
    /// When the storage fails, a limit is passed or the check was stopped. Damage is
    /// not an error here, nor is a table that cannot be checked.
    pub fn table(&mut self, schema: &Schema, table: &Arc<Table>) -> Result<()> {
        if !matches!(table.kind, TableKind::Stored { .. }) || self.is_enough() {
            return Ok(());
        }
        let mut found = vec![0; table.indexes.len()];
        let rows = self.rows(schema, table, &mut found);
        let known = match rows {
            Ok(Next::Enough) => return Ok(()),
            Ok(Next::More) => true,
            Err(error) if is_finding(&error) => {
                let what = format!("cannot check the rows of {}: {error}", table.name);
                if self.report(what)? == Next::Enough {
                    return Ok(());
                }
                false
            }
            Err(error) => return Err(error),
        };
        for (place, index) in table.indexes.iter().enumerate() {
            let expected = found.get(place).copied().filter(|_| known);
            let next = match self.entries(table, index, expected) {
                Ok(next) => next,
                Err(error) if is_finding(&error) => {
                    self.report(format!("cannot check index {}: {error}", index.name))?
                }
                Err(error) => return Err(error),
            };
            if next == Next::Enough {
                break;
            }
        }
        Ok(())
    }

    /// The problems found.
    #[must_use]
    pub fn finish(self) -> Vec<String> {
        self.problems
    }

    fn is_enough(&self) -> bool {
        self.problems.len() >= self.checking.most
    }

    fn report(&mut self, what: String) -> Result<Next> {
        self.memory = self.memory.saturating_add(what.len());
        if self.memory > self.checking.run.memory {
            return Err(ErrorKind::Limit("memory").into());
        }
        self.problems.push(what);
        Ok(if self.is_enough() {
            Next::Enough
        } else {
            Next::More
        })
    }

    fn spend(&mut self, bytes: usize) -> Result<()> {
        let work = (bytes / BYTES).saturating_add(1);
        self.steps = self.steps.saturating_add(work as u64);
        if self
            .checking
            .run
            .steps
            .is_some_and(|most| self.steps > most)
        {
            return Err(ErrorKind::Limit("instructions run").into());
        }
        if self.steps >= self.ask {
            self.ask = self.steps.saturating_add(PATIENCE);
            if self.checking.stop.is_some_and(|stop| stop()) {
                return Err(ErrorKind::Interrupted.into());
            }
        }
        Ok(())
    }

    /// Checks each row, and counts those that each index should hold.
    fn rows(&mut self, schema: &Schema, table: &Arc<Table>, found: &mut [u64]) -> Result<Next> {
        let checking = self.checking;
        let resolved = own_expressions(schema, table, checking.query)?;
        let (program, inspection) = inspect(&resolved, checking.query)?;
        let mut rows = program
            .run(self.source, &[], checking.run, checking.stop)
            .within(checking.session);
        let mut done = 0;
        let mut number = 0_u64;
        loop {
            // What it does counts as ours.
            let left = |steps: u64| checking.run.steps.map(|most| most.saturating_sub(steps));
            rows.limit_steps(left(self.steps).map(|left| left.saturating_add(done)));
            let more = rows.advance_row()?;
            let steps = rows.steps();
            self.steps = self.steps.saturating_add(steps.saturating_sub(done));
            done = steps;
            if !more {
                return Ok(Next::More);
            }
            number = number.saturating_add(1);
            if self.row(table, &inspection, rows.current(), number, found)? == Next::Enough {
                return Ok(Next::Enough);
            }
        }
    }

    fn row(
        &mut self,
        table: &Table,
        inspection: &Inspection,
        row: Row<'_>,
        number: u64,
        found: &mut [u64],
    ) -> Result<Next> {
        let value = |place: usize| row.value(place).ok_or_else(|| internal("a value"));
        // Without row numbers, the first is 1.
        let name = match value(0)? {
            OwnedValue::Integer(rowid) => rowid.to_string(),
            _ => number.to_string(),
        };
        for (column, own) in table.columns.iter().enumerate() {
            if table.rowid_column == Some(column) {
                continue;
            }
            let value = value(column.saturating_add(inspection.columns))?;
            self.spend(0)?;
            let what = if own.not_null && *value == OwnedValue::Null {
                "NULL".to_owned()
            } else {
                match wrong_type(table, column, value) {
                    Some(kind) => kind,
                    None => continue,
                }
            };
            let what = format!("{what} value in {}.{}, row {name}", table.name, own.name);
            if self.report(what)? == Next::Enough {
                return Ok(Next::Enough);
            }
        }
        if value(inspection.failed)?.truth() == Some(true) {
            let what = format!("CHECK constraint failed in {}, row {name}", table.name);
            if self.report(what)? == Next::Enough {
                return Ok(Next::Enough);
            }
        }
        for (place, first) in &inspection.indexes {
            if value(*first)?.truth() != Some(true) {
                continue;
            }
            if let Some(found) = found.get_mut(*place) {
                *found = found.saturating_add(1);
            }
            let index = table.indexes.get(*place);
            let index = index.ok_or_else(|| internal("an index"))?;
            if self.checking.quick {
                continue;
            }
            let first = first.saturating_add(1);
            let mut key = Vec::with_capacity(index.parts.len());
            for (place, part) in (first..).zip(&index.parts) {
                key.push(KeyPart {
                    value: value(place)?.borrowed(),
                    collation: part
                        .collation
                        .as_deref()
                        .and_then(collation)
                        .unwrap_or_default(),
                    descending: part.descending,
                });
            }
            let what = match self.entry(index, &key) {
                Ok(None) => continue,
                Ok(Some(what)) => format!("row {name} {what} index {}", index.name),
                // Told when the index itself is checked.
                Err(error) if is_finding(&error) => continue,
                Err(error) => return Err(error),
            };
            if self.report(what)? == Next::Enough {
                return Ok(Next::Enough);
            }
        }
        Ok(Next::More)
    }

    /// Looks up the entry of a row. Gives what is wrong with it.
    fn entry(&mut self, index: &Index, key: &[KeyPart<'_>]) -> Result<Option<&'static str>> {
        let mut cursor = Cursor::on_index(self.source, root(index)?);
        self.spend(PER_LOOKUP)?;
        if !cursor.seek_key(key)? {
            return Ok(Some("missing from"));
        }
        // Texts that compare as equal can differ.
        if key.iter().all(|part| part.collation == Default::default()) {
            return Ok(None);
        }
        let record = self.record(&cursor)?;
        let values = Record::parse(&record).map_err(ErrorKind::Record)?.values();
        for (value, part) in values.zip(key).take(index.key) {
            let value = value.map_err(ErrorKind::Record)?;
            if value.compare(&part.value, Default::default()).is_ne() {
                return Ok(Some("values differ from"));
            }
        }
        Ok(None)
    }

    fn record(&mut self, cursor: &Cursor<'a, S>) -> Result<Vec<u8>> {
        let size = cursor.record_size()? as usize;
        if size > self.checking.run.length {
            return Err(ErrorKind::Limit("the bytes of a row").into());
        }
        self.spend(size)?;
        Ok(cursor.record()?.unwrap_or_default().into_owned())
    }

    /// Goes through an index: its entries must be in order, as many as `expected`, and
    /// no two the same if it is unique.
    fn entries(&mut self, table: &Table, index: &Index, expected: Option<u64>) -> Result<Next> {
        let root = root(index)?;
        for part in &index.parts {
            if let Some(name) = &part.collation
                && collation(name).is_none()
            {
                return Err(unknown_collation(name).into());
            }
        }
        let own = table.root == Some(root);
        let mut cursor = Cursor::on_index(self.source, root);
        let mut before: Option<Vec<u8>> = None;
        let mut count = 0_u64;
        let mut more = cursor.first()?;
        while more {
            count = count.saturating_add(1);
            let record = self.record(&cursor)?;
            let order =
                compare(table, index, before.as_deref(), &record).map_err(ErrorKind::Record)?;
            let what = if own {
                order.key.is_ge().then(|| {
                    let name = &table.name;
                    format!("row {count} not in PRIMARY KEY order for {name}")
                })
            } else if order.all.is_ge() {
                Some(format!(
                    "entry {count} out of order in index {}",
                    index.name
                ))
            } else if index.unique && order.key.is_eq() && !order.null {
                Some(format!("non-unique entry in index {}", index.name))
            } else if !table.without_rowid() && order.last.is_none() {
                Some(format!(
                    "rowid not at end-of-record for entry {count} of index {}",
                    index.name
                ))
            } else {
                None
            };
            if let Some(what) = what
                && self.report(what)? == Next::Enough
            {
                return Ok(Next::Enough);
            }
            before = Some(record);
            more = cursor.forward()?;
        }
        if !own && expected.is_some_and(|expected| expected != count) {
            return self.report(format!("wrong # of entries in index {}", index.name));
        }
        Ok(Next::More)
    }
}

/// What finding an entry counts as, in bytes.
const PER_LOOKUP: usize = 256;

fn root(index: &Index) -> Result<PageNumber> {
    let root = index.root;
    root.ok_or_else(|| internal("an index that is not stored"))
}

/// The roots of the trees of a table, and whether each is that of a table with row
/// numbers.
#[must_use]
pub fn trees(table: &Table) -> Vec<(PageNumber, bool)> {
    let own = table.root.filter(|_| !table.without_rowid());
    let own = own.map(|root| (root, true));
    let indexes = table.indexes.iter().filter_map(|index| index.root);
    own.into_iter()
        .chain(indexes.map(|root| (root, false)))
        .collect()
}

/// A program that gives the rows that a foreign key says something wrong about: their
/// table, their number, the table they should refer to, and which key it is. Of one
/// table, or of all.
///
/// # Errors
///
/// When a key makes no sense, or as [`compile`](crate::compile()).
pub fn check_foreign_keys(
    schema: &Schema,
    only: Option<&Arc<Table>>,
    limits: &QueryLimits,
) -> Result<Program> {
    broken_keys(&links(schema, only, limits)?, limits)
}
