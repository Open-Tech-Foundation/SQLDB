//! The instructions that check rows and write them.

use std::hash::{BuildHasher, RandomState};

use otf_sqldb_format::{PageNumber, Record, Value, write_record};
use otf_sqldb_storage::{Changes, Source, Storage};

use super::{Base, Rows, Slot, internal, key_parts, lost};
use crate::affinity::Affinity;
use crate::error::{Constraint, ConstraintKind, ErrorKind, Result, Undoes};
use crate::program::{Instruction, Part, Register, Shape, ShapeColumn};
use crate::value::OwnedValue;

/// The whole numbers that take no more room than a real in any case.
const SHORT: i64 = 1 << 47;

/// What a table for `AUTOINCREMENT` numbers says about one table.
#[derive(Debug, Default)]
pub(super) struct Sequence {
    row: Option<i64>,
    value: i64,
    /// What the row says.
    was: Option<i64>,
}

fn sequence<S: Source>(source: &S, root: PageNumber, table: &[u8]) -> Result<Sequence> {
    let mut cursor = otf_sqldb_storage::Cursor::on_table(source, root);
    let mut more = cursor.first()?;
    while more {
        let record = cursor.record()?.unwrap_or_default();
        let wrong = |error| ErrorKind::Record(error);
        let mut values = Record::parse(&record).map_err(wrong)?.values();
        let name = values.next().transpose().map_err(wrong)?;
        if name == Some(Value::Text(table)) {
            let value = values.next().transpose().map_err(wrong)?;
            let value = value.map_or(OwnedValue::Null, OwnedValue::from);
            let value = match value.cast(Affinity::Integer) {
                OwnedValue::Integer(value) => value,
                _ => 0,
            };
            return Ok(Sequence {
                row: cursor.rowid()?,
                value,
                was: Some(value),
            });
        }
        drop(record);
        more = cursor.forward()?;
    }
    Ok(Sequence::default())
}

/// A number for a row after all others.
fn next_row<T: Storage>(changes: &Changes<T>, root: PageNumber, least: Option<i64>) -> Result<i64> {
    let mut cursor = changes.table(root);
    let last = if cursor.last()? {
        cursor.rowid()?
    } else {
        None
    };
    let last = match (last, least) {
        (Some(last), Some(least)) => last.max(least),
        (last, least) => last.or(least).unwrap_or(0),
    };
    if let Some(next) = last.checked_add(1) {
        return Ok(next);
    }
    let full = || ErrorKind::Limit("row numbers").into();
    if least.is_some() {
        return Err(full());
    }
    // The last number is taken, but others are free. SQLite looks for one like this
    // too.
    for _ in 0..100 {
        let random = RandomState::new().hash_one(root) >> 2;
        let next = i64::try_from(random).unwrap_or_default().saturating_add(1);
        if !cursor.seek_row(next)? {
            return Ok(next);
        }
    }
    Err(full())
}

/// The value as a `STRICT` table takes it, or the type that is wrong.
fn strict(
    value: OwnedValue,
    type_name: &str,
    affinity: Affinity,
) -> std::result::Result<OwnedValue, &'static str> {
    if type_name == "ANY" || value == OwnedValue::Null {
        return Ok(value);
    }
    let value = value.converted(affinity);
    match (&value, type_name) {
        (OwnedValue::Integer(_), "INT" | "INTEGER")
        | (OwnedValue::Real(_), "REAL")
        | (OwnedValue::Text(_), "TEXT")
        | (OwnedValue::Blob(_), "BLOB") => Ok(value),
        (OwnedValue::Integer(_), _) => Err("INT"),
        (OwnedValue::Real(_), _) => Err("REAL"),
        (OwnedValue::Text(_), _) => Err("TEXT"),
        _ => Err("BLOB"),
    }
}

impl<B: Base> Rows<'_, B> {
    fn changes(&mut self) -> Result<&mut Changes<B::Storage>> {
        let changes = self.base.changes();
        changes.ok_or_else(|| internal("a statement that writes, outside a transaction"))
    }

    fn sequence(&mut self, sequence: u32) -> Result<&mut Sequence> {
        let own = self.sequences.get_mut(sequence as usize);
        own.ok_or_else(|| internal("a sequence"))
    }

    pub(super) fn write(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        match instruction {
            I::NotNull { value, failure } => {
                if *self.get(value)? == OwnedValue::Null {
                    return Err(self.failure(failure));
                }
                Ok(())
            }
            I::Check { value, failure } => {
                if self.truth(value)? == Some(false) {
                    return Err(self.failure(failure));
                }
                Ok(())
            }
            I::Fail { failure } => Err(self.failure(failure)),
            I::Conform { shape, first } => {
                let program = self.program;
                let shape = program.shapes.get(shape as usize);
                self.conform(shape.ok_or_else(|| internal("a shape"))?, first)
            }
            I::SequenceUsed { sequence, by } => {
                let used = self.integer(by)?;
                let own = self.sequence(sequence)?;
                own.value = own.value.max(used);
                Ok(())
            }
            I::NewRow { root, sequence, to } => {
                let least = sequence.map(|own| self.sequence(own).map(|own| own.value));
                let least = least.transpose()?;
                let next = next_row(self.changes()?, root, least)?;
                self.give(to, OwnedValue::Integer(next))
            }
            I::RowTaken { root, value, at } => {
                let number = self.get(value)?.whole();
                let taken = match number {
                    Some(number) => otf_sqldb_storage::Cursor::on_table(self.base.source(), root)
                        .seek_row(number)?,
                    None => false,
                };
                self.jump_if(taken, at);
                Ok(())
            }
            I::EntryTaken { .. } => self.entry_taken(instruction),
            I::Locate { cursor, value, at } => {
                let number = self.integer(value)?;
                let found = self.go(cursor, |cursor| cursor.seek_row(number))?;
                self.jump_if(!found, at);
                Ok(())
            }
            I::LocateKey { cursor, key, at } => {
                let found = self.seek(cursor, key, false)?;
                self.jump_if(!found, at);
                Ok(())
            }
            I::PutRow {
                root,
                rowid,
                record,
            } => {
                let number = self.integer(rowid)?;
                let record = self.record(record)?;
                self.changes()?.put_row(root, number, &record)?;
                Ok(())
            }
            I::PutEntry { root, key, record } => {
                let record = self.record(record)?;
                let key = key_parts(self.program, &self.registers, key)?;
                let changes = self.base.changes();
                let changes = changes.ok_or_else(|| internal("no transaction"))?;
                changes.put_entry(root, &key, &record)?;
                Ok(())
            }
            I::RemoveRow { root, rowid } => {
                let number = self.integer(rowid)?;
                if self.changes()?.remove_row(root, number)? {
                    Ok(())
                } else {
                    Err(lost())
                }
            }
            I::RemoveEntry { root, key } => {
                let key = key_parts(self.program, &self.registers, key)?;
                let changes = self.base.changes();
                let changes = changes.ok_or_else(|| internal("no transaction"))?;
                if changes.remove_entry(root, &key)? {
                    Ok(())
                } else {
                    Err(lost())
                }
            }
            I::Empty { root, counted } => {
                let count = self.changes()?.clear(root)?;
                if counted {
                    self.changed = self.changed.saturating_add(count);
                }
                Ok(())
            }
            I::Changed { inserted } => {
                self.changed = self.changed.saturating_add(1);
                if let Some(rowid) = inserted {
                    self.inserted = Some(self.integer(rowid)?);
                }
                Ok(())
            }
            I::SequenceRead {
                root,
                table,
                sequence: to,
            } => {
                let table = self.program.constants.get(table as usize);
                let table = table.cloned().unwrap_or_default().into_bytes();
                let found = sequence(self.changes()?, root, &table)?;
                *self.sequence(to)? = found;
                Ok(())
            }
            I::SequenceWrite {
                root,
                table,
                sequence,
            } => {
                let name = self.program.constants.get(table as usize);
                let name = name.cloned().unwrap_or_default();
                let Sequence { row, value, was } = *self.sequence(sequence)?;
                if was == Some(value) {
                    // A trigger may have changed it.
                    return Ok(());
                }
                let record = write_record(&[name.borrowed(), Value::Integer(value)]);
                let row = match row {
                    Some(row) => row,
                    None => next_row(self.changes()?, root, None)?,
                };
                self.changes()?.put_row(root, row, &record)?;
                Ok(())
            }
            I::Raise { message, undoes } => {
                let message = match self.get(message)? {
                    OwnedValue::Null => String::new(),
                    message => {
                        let text = message.clone().into_bytes();
                        String::from_utf8_lossy(&text).into_owned()
                    }
                };
                Err(ErrorKind::Raised { message, undoes }.into())
            }
            I::Counted => {
                self.before = Some(self.changed);
                self.more = self.more.saturating_add(self.changed);
                self.changed = 0;
                Ok(())
            }
            _ => Err(internal("a step that writes")),
        }
    }

    fn failure(&self, failure: u32) -> crate::Error {
        match self.program.failures.get(failure as usize) {
            Some(failure) => ErrorKind::Constraint(failure.clone()).into(),
            None => internal("a failure"),
        }
    }

    fn conform(&mut self, shape: &Shape, first: Register) -> Result<()> {
        for (register, column) in (first..).zip(&shape.columns) {
            let Some(ShapeColumn {
                name,
                type_name,
                affinity,
            }) = column
            else {
                continue;
            };
            if !shape.strict {
                if *affinity != Affinity::Blob {
                    self.change(register, |value| value.converted(*affinity))?;
                }
                continue;
            }
            let mut wrong = None;
            self.change(register, |value| {
                strict(value, type_name, *affinity).unwrap_or_else(|found| {
                    wrong = Some(found);
                    OwnedValue::Null
                })
            })?;
            if let Some(found) = wrong {
                return Err(ErrorKind::Constraint(Constraint {
                    kind: ConstraintKind::Type(found),
                    table: shape.table.clone(),
                    columns: vec![name.clone()],
                    name: Some(type_name.clone()),
                    undoes: Undoes::Statement,
                })
                .into());
            }
        }
        Ok(())
    }

    fn entry_taken(&mut self, instruction: Instruction) -> Result<()> {
        let Instruction::EntryTaken {
            root,
            key,
            places,
            first,
            at,
        } = instruction
        else {
            return Err(internal("a key to look for"));
        };
        let program = self.program;
        let key = key_parts(program, &self.registers, key)?;
        if key.iter().any(|part| part.value == Value::Null) {
            return Ok(());
        }
        let mut cursor = otf_sqldb_storage::Cursor::on_index(self.base.source(), root);
        if !cursor.seek_key(&key)? {
            return Ok(());
        }
        if cursor.record_size()? as usize > self.limits.length {
            return Err(ErrorKind::Limit("the bytes of a row").into());
        }
        let record = cursor.record()?.unwrap_or_default();
        let wrong = |error| ErrorKind::Record(error);
        let mut values = Vec::new();
        for value in Record::parse(&record).map_err(wrong)?.values() {
            values.push(OwnedValue::from(value.map_err(wrong)?));
        }
        let size = record.len();
        drop(record);
        self.spend(size)?;
        let places = program.places.get(places as usize);
        let places = places.ok_or_else(|| internal("places"))?;
        for (to, place) in (first..).zip(places) {
            let value = values.get(*place as usize).cloned().unwrap_or_default();
            let made = value.size();
            let json = false;
            self.put(to, Slot { value, made, json })?;
        }
        self.at = at;
        Ok(())
    }

    /// The bytes of a record that is made from registers.
    fn record(&mut self, record: u32) -> Result<Vec<u8>> {
        let parts = self.program.records.get(record as usize);
        let parts = parts.ok_or_else(|| internal("a record"))?;
        let mut values = Vec::with_capacity(parts.len());
        let mut bytes = 0_usize;
        for part in parts {
            let value = match part {
                Part::Null => Value::Null,
                Part::Register(from) => self.get(*from)?.borrowed(),
                Part::Real(from) => match self.get(*from)? {
                    OwnedValue::Real(real) => match OwnedValue::Real(*real).whole() {
                        Some(whole)
                            if (-SHORT..SHORT).contains(&whole)
                                && !(whole == 0 && real.is_sign_negative()) =>
                        {
                            Value::Integer(whole)
                        }
                        _ => Value::Real(*real),
                    },
                    other => other.borrowed(),
                },
            };
            if let Value::Text(content) | Value::Blob(content) = value {
                bytes = bytes.saturating_add(content.len());
            }
            values.push(value);
        }
        // Before it is made.
        if bytes > self.limits.length {
            return Err(ErrorKind::Limit("the bytes of a row").into());
        }
        let record = write_record(&values);
        if record.len() > self.limits.length {
            return Err(ErrorKind::Limit("the bytes of a row").into());
        }
        self.spend(record.len())?;
        Ok(record)
    }
}
