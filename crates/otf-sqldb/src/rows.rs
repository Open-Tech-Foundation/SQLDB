use std::fmt;

use otf_sqldb_engine::{self as engine, ErrorKind, Result};
use otf_sqldb_storage::{Changes, Reader, Storage};

use crate::Value;

/// Where the rows of a query are read.
pub(crate) enum Running<'c, S: Storage> {
    /// In a snapshot of its own, which goes with the rows.
    Alone(engine::Rows<'c, Reader<S>>),
    /// In the snapshot of a transaction.
    Reading(engine::Rows<'c, &'c Reader<S>>),
    /// In a transaction that writes.
    Writing(engine::Rows<'c, &'c Changes<S>>),
    /// Of a statement that wrote, and has ended.
    Kept(engine::KeptRows),
}

/// The rows of a query. They are read as they are asked for, but those of `RETURNING`
/// are there already: all is written by then.
pub struct Rows<'c, S: Storage> {
    pub(crate) running: Running<'c, S>,
    pub(crate) names: &'c [Box<str>],
}

impl<S: Storage> fmt::Debug for Rows<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rows")
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

impl<S: Storage> Rows<'_, S> {
    /// The next row, or `None` after the last. After an error there are no more.
    ///
    /// # Errors
    ///
    /// When the database is damaged or cannot be read, a value is not allowed where it
    /// is used, a limit is passed, or the query was interrupted.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Row<'_>>> {
        let row = match &mut self.running {
            Running::Alone(rows) => rows.next(),
            Running::Reading(rows) => rows.next(),
            Running::Writing(rows) => rows.next(),
            Running::Kept(rows) => Ok(rows.next()),
        }?;
        let names = self.names;
        Ok(row.map(|row| Row { row, names }))
    }

    /// The names of the columns.
    #[must_use]
    pub fn names(&self) -> &[Box<str>] {
        self.names
    }
}

/// A row. It is there until the next one is asked for.
#[derive(Debug, Clone, Copy)]
pub struct Row<'r> {
    row: engine::Row<'r>,
    names: &'r [Box<str>],
}

impl<'r> Row<'r> {
    /// The value of a column, from 0 on.
    ///
    /// # Errors
    ///
    /// When there is no such column, or its value is of another type.
    pub fn get<T: FromValue<'r>>(&self, column: usize) -> Result<T> {
        let Some(value) = self.row.value(column) else {
            let why = format!("there is no column {column}");
            return Err(ErrorKind::Invalid(why).into());
        };
        T::from_value(value).ok_or_else(|| {
            let name = self.names.get(column).map(|name| &**name);
            let why = format!(
                "column {column}, {}, holds {} and not {}",
                name.unwrap_or_default(),
                kind(value),
                T::EXPECTED,
            );
            ErrorKind::Invalid(why).into()
        })
    }

    /// All values.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &'r Value> + use<'r> {
        self.row.iter()
    }

    /// The names of the columns.
    #[must_use]
    pub fn names(&self) -> &'r [Box<str>] {
        self.names
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "NULL",
        Value::Integer(_) => "an integer",
        Value::Real(_) => "a real",
        // Such text can only be asked for as a `Value`.
        Value::Text(bytes) if std::str::from_utf8(bytes).is_err() => "text that is not UTF-8",
        Value::Text(_) => "text",
        Value::Blob(_) => "a blob",
    }
}

/// What a [`Value`] can be read as. Nothing is converted but an integer to a real, and
/// only what fits is read.
pub trait FromValue<'r>: Sized {
    /// What it reads, for the message of an error.
    const EXPECTED: &'static str;

    /// Reads a value, if it is of this type.
    fn from_value(value: &'r Value) -> Option<Self>;
}

macro_rules! read {
    ($($type:ty, $expected:literal: $pattern:pat => $made:expr;)*) => {$(
        impl<'r> FromValue<'r> for $type {
            const EXPECTED: &'static str = $expected;

            fn from_value(value: &'r Value) -> Option<Self> {
                match value {
                    $pattern => $made,
                    _ => None,
                }
            }
        }
    )*};
}

read! {
    i64, "an integer": Value::Integer(value) => Some(*value);
    i32, "an integer of 32 bits": Value::Integer(value) => i32::try_from(*value).ok();
    u32, "an integer of 32 bits": Value::Integer(value) => u32::try_from(*value).ok();
    u64, "a positive integer": Value::Integer(value) => u64::try_from(*value).ok();
    usize, "a positive integer": Value::Integer(value) => usize::try_from(*value).ok();
    bool, "0 or 1": Value::Integer(value @ (0 | 1)) => Some(*value == 1);
    &'r str, "text": Value::Text(bytes) => std::str::from_utf8(bytes).ok();
    String, "text": Value::Text(bytes) => std::str::from_utf8(bytes).ok().map(Into::into);
    &'r [u8], "a blob": Value::Blob(bytes) => Some(bytes);
    Vec<u8>, "a blob": Value::Blob(bytes) => Some(bytes.to_vec());
}

impl<'r> FromValue<'r> for f64 {
    const EXPECTED: &'static str = "a number";

    #[allow(clippy::cast_precision_loss)]
    fn from_value(value: &'r Value) -> Option<Self> {
        match value {
            Value::Real(value) => Some(*value),
            Value::Integer(value) => Some(*value as Self),
            _ => None,
        }
    }
}

impl<'r> FromValue<'r> for &'r Value {
    const EXPECTED: &'static str = "a value";

    fn from_value(value: &'r Value) -> Option<Self> {
        Some(value)
    }
}

impl<'r> FromValue<'r> for Value {
    const EXPECTED: &'static str = "a value";

    fn from_value(value: &'r Value) -> Option<Self> {
        Some(value.clone())
    }
}

impl<'r, T: FromValue<'r>> FromValue<'r> for Option<T> {
    const EXPECTED: &'static str = T::EXPECTED;

    fn from_value(value: &'r Value) -> Option<Self> {
        match value {
            Value::Null => Some(None),
            other => T::from_value(other).map(Some),
        }
    }
}
