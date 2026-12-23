//! What a statement may touch, as the host decides.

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
}

/// Something a statement does, and where it says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access<'a> {
    /// What it does.
    pub action: Action<'a>,
    /// The view whose query does it. `None` for the statement itself.
    pub view: Option<&'a str>,
}

/// Decides what statements may do. It is asked while a statement is resolved, so
/// before anything runs, about each table, column and function in it, those that
/// its views use included. One refusal, and the statement is an error.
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
