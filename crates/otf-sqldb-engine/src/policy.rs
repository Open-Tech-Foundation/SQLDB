//! What a statement may touch, as the host decides.

use std::fmt;

/// Something a statement does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action<'a> {
    /// Reads rows of a table or view, perhaps without any of its columns.
    ReadTable(&'a str),
    /// Reads a column of a table or view.
    #[allow(missing_docs)]
    ReadColumn {
        table: &'a str,
        /// The row number of a table that has no other name for it is `rowid`.
        column: &'a str,
    },
    /// Calls a function, by its name in lower case.
    Call(&'a str),
    /// Adds rows to a table or view.
    Insert(&'a str),
    /// Changes a column of a table or view.
    #[allow(missing_docs)]
    Update {
        table: &'a str,
        /// As in [`Action::ReadColumn`].
        column: &'a str,
    },
    /// Removes rows from a table or view.
    Delete(&'a str),
    /// Makes, changes or drops a table, index, view or trigger, by its name.
    ChangeSchema(&'a str),
    /// `VACUUM`, `REINDEX` or `ANALYZE`, by that name.
    Maintain(&'static str),
    /// Starts or ends a transaction or savepoint.
    Transaction,
    /// Runs a pragma, by its name in lower case.
    #[allow(missing_docs)]
    Pragma {
        name: &'a str,
        /// Whether it is given a value. What `table_info` lists something about, or
        /// `integrity_check` checks, is none.
        value: bool,
    },
}

/// A part of the schema that does something for a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inside<'a> {
    /// The query of a view.
    View(&'a str),
    /// A trigger.
    Trigger(&'a str),
    /// A generated column of a table, which reads others.
    Table(&'a str),
}

impl fmt::Display for Inside<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::View(name) => write!(f, "the view {name}"),
            Self::Trigger(name) => write!(f, "the trigger {name}"),
            Self::Table(name) => write!(f, "the table {name}"),
        }
    }
}

/// Something a statement does, and where it says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access<'a> {
    /// What it does.
    pub action: Action<'a>,
    /// The part of the schema that does it. `None` for the statement itself.
    pub inside: Option<Inside<'a>>,
}

/// Decides what statements may do. It is asked while a statement is resolved, so
/// before anything runs, about each table, column and function in it, those that
/// its views and triggers use included. One refusal, and the statement is an error.
///
/// It is not asked about what a table does with its own rows when they are written:
/// its checks, defaults and indexes.
///
/// Later versions add actions. A policy should refuse those it does not know.
pub trait Policy {
    /// Whether a statement may do this.
    fn allows(&self, access: &Access<'_>) -> bool;
}

impl<F: Fn(&Access<'_>) -> bool> Policy for F {
    fn allows(&self, access: &Access<'_>) -> bool {
        self(access)
    }
}

/// Allows everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl Policy for AllowAll {
    fn allows(&self, _access: &Access<'_>) -> bool {
        true
    }
}

/// Allows only what changes nothing: queries, transactions, and pragmas that are
/// given no value.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOnly;

impl Policy for ReadOnly {
    fn allows(&self, access: &Access<'_>) -> bool {
        matches!(
            access.action,
            Action::ReadTable(_)
                | Action::ReadColumn { .. }
                | Action::Call(_)
                | Action::Transaction
        ) || match access.action {
            // These do something even so.
            Action::Pragma { name, value } => {
                let acts = ["optimize", "wal_checkpoint", "incremental_vacuum"];
                !value && !acts.contains(&name)
            }
            _ => false,
        }
    }
}

/// Allows everything but changes to the schema.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSchemaChanges;

impl Policy for NoSchemaChanges {
    fn allows(&self, access: &Access<'_>) -> bool {
        !matches!(access.action, Action::ChangeSchema(_))
    }
}
