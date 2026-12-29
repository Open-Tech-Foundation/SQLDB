use std::fmt;

/// Why a statement cannot run, or has stopped.
#[derive(Debug)]
pub struct Error {
    /// What is wrong.
    pub kind: ErrorKind,
    /// The byte of the statement it is about, where that is known.
    pub at: Option<usize>,
    /// The part of the schema that is wrong, if not the statement itself, such as
    /// `the view v`.
    pub inside: Option<Box<str>>,
}

/// What is wrong with a statement, or with the database it is for.
///
/// Names of tables and columns are given, values never.
#[derive(Debug)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The text is not SQL.
    Syntax(otf_sqldb_syntax::ErrorKind),
    /// The database cannot be read or written.
    Storage(otf_sqldb_storage::Error),
    /// A row of a table is damaged.
    Record(otf_sqldb_format::Error),
    /// The schema holds a definition that is damaged.
    #[allow(missing_docs)]
    Schema { object: String, why: String },
    /// A name that nothing has. Says what kind of thing it should be.
    #[allow(missing_docs)]
    NoSuch { what: &'static str, name: String },
    /// A column that several tables have.
    Ambiguous(String),
    /// What the host's policy does not allow.
    Denied(String),
    /// What SQLDB cannot do, or not yet. Names it.
    Unsupported(String),
    /// Well formed, and still not allowed. Says why.
    Invalid(String),
    /// A row that a constraint of its table does not allow.
    Constraint(Constraint),
    /// What a trigger does not allow, by `RAISE`. Holds its message.
    #[allow(missing_docs)]
    Raised { message: String, undoes: Undoes },
    /// More of something than the limits allow. Names it.
    Limit(&'static str),
    /// The host stopped the statement.
    Interrupted,
    /// A fault in SQLDB itself.
    Internal(String),
}

/// A constraint that a row does not meet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constraint {
    /// What it demands.
    pub kind: ConstraintKind,
    /// The table it is of. Empty for a foreign key.
    pub table: Box<str>,
    /// The columns it is about. None for a `CHECK`, a foreign key or an index on
    /// expressions.
    pub columns: Vec<Box<str>>,
    /// Its name or, if it has none, the text of a `CHECK` or the name of an index on
    /// expressions.
    pub name: Option<Box<str>>,
    /// What is to be undone.
    pub undoes: Undoes,
}

/// The kinds of [`Constraint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
#[non_exhaustive]
pub enum ConstraintKind {
    NotNull,
    Check,
    Unique,
    PrimaryKey,
    ForeignKey,
    /// A value that a `STRICT` table does not take. Holds the type it has.
    Type(&'static str),
}

/// What a failed statement leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undoes {
    /// Nothing of it. The transaction goes on.
    Statement,
    /// Nothing of the transaction, as `OR ROLLBACK` asks.
    Transaction,
    /// What it did before it failed, as `OR FAIL` asks.
    Nothing,
}

impl fmt::Display for Constraint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            ConstraintKind::NotNull => "NOT NULL",
            ConstraintKind::Check => "CHECK",
            ConstraintKind::Unique | ConstraintKind::PrimaryKey => "UNIQUE",
            ConstraintKind::ForeignKey => return f.write_str("FOREIGN KEY constraint failed"),
            ConstraintKind::Type(found) => {
                let name = self.name.as_deref().unwrap_or_default();
                write!(f, "cannot store {found} value in {name} column ")?;
                let column = self.columns.first().map(|name| &**name);
                return write!(f, "{}.{}", self.table, column.unwrap_or_default());
            }
        };
        write!(f, "{kind} constraint failed: ")?;
        if self.columns.is_empty() {
            let name = self.name.as_deref().unwrap_or_default();
            return match self.kind {
                ConstraintKind::Unique => write!(f, "index '{name}'"),
                _ => f.write_str(name),
            };
        }
        for (place, column) in self.columns.iter().enumerate() {
            let between = if place > 0 { ", " } else { "" };
            write!(f, "{between}{}.{column}", self.table)?;
        }
        Ok(())
    }
}

/// What functions of this crate return.
pub type Result<T> = std::result::Result<T, Error>;

/// What went wrong, for a program to act on. These stay as they are from version to
/// version, and new ones can come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
#[non_exhaustive]
pub enum ErrorCode {
    Syntax,
    /// No table, column or the like of that name.
    NoSuch,
    Ambiguous,
    Denied,
    Unsupported,
    /// `ATTACH` or `DETACH`. SQLDB never opens another file by name, so unlike what is
    /// `Unsupported` this does not wait for a later version.
    Attach,
    Invalid,
    NotNullViolation,
    CheckViolation,
    UniqueViolation,
    PrimaryKeyViolation,
    ForeignKeyViolation,
    /// A type that a `STRICT` table does not take.
    TypeViolation,
    /// A trigger said so, by `RAISE`.
    Raised,
    LimitExceeded,
    Interrupted,
    /// Someone else uses the database. Trying again can help.
    Busy,
    /// Someone committed since the transaction began to read. It has to start again.
    BusySnapshot,
    Corrupt,
    ReadOnly,
    Io,
    /// A sync failed earlier, so nothing is written until the database is opened again.
    /// Trying again cannot help. What was committed is there.
    Stopped,
    /// A fault in SQLDB itself.
    Internal,
}

impl Error {
    /// What went wrong, for a program to act on.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        use otf_sqldb_format::Error as Format;
        use otf_sqldb_storage::Error as Storage;
        let format = |error: &Format| match error {
            Format::Unsupported(_) => ErrorCode::Unsupported,
            _ => ErrorCode::Corrupt,
        };
        match &self.kind {
            ErrorKind::Syntax(otf_sqldb_syntax::ErrorKind::Limit(_)) | ErrorKind::Limit(_) => {
                ErrorCode::LimitExceeded
            }
            ErrorKind::Syntax(otf_sqldb_syntax::ErrorKind::Unsupported(_))
            | ErrorKind::Unsupported(_) => ErrorCode::Unsupported,
            ErrorKind::Syntax(otf_sqldb_syntax::ErrorKind::Attach(_)) => ErrorCode::Attach,
            ErrorKind::Syntax(_) => ErrorCode::Syntax,
            ErrorKind::Storage(error) => match error {
                Storage::Io(_) => ErrorCode::Io,
                Storage::Stopped => ErrorCode::Stopped,
                Storage::Unsupported(_) => ErrorCode::Unsupported,
                Storage::Page(_, error) => format(error),
                Storage::ReadOnly(_) => ErrorCode::ReadOnly,
                Storage::Full | Storage::TooLarge => ErrorCode::LimitExceeded,
                Storage::Busy => ErrorCode::Busy,
                Storage::BusySnapshot => ErrorCode::BusySnapshot,
                _ => ErrorCode::Invalid,
            },
            ErrorKind::Record(error) => format(error),
            ErrorKind::Schema { .. } => ErrorCode::Corrupt,
            ErrorKind::NoSuch { .. } => ErrorCode::NoSuch,
            ErrorKind::Ambiguous(_) => ErrorCode::Ambiguous,
            ErrorKind::Denied(_) => ErrorCode::Denied,
            ErrorKind::Invalid(_) => ErrorCode::Invalid,
            ErrorKind::Constraint(constraint) => match constraint.kind {
                ConstraintKind::NotNull => ErrorCode::NotNullViolation,
                ConstraintKind::Check => ErrorCode::CheckViolation,
                ConstraintKind::Unique => ErrorCode::UniqueViolation,
                ConstraintKind::PrimaryKey => ErrorCode::PrimaryKeyViolation,
                ConstraintKind::ForeignKey => ErrorCode::ForeignKeyViolation,
                ConstraintKind::Type(_) => ErrorCode::TypeViolation,
            },
            ErrorKind::Raised { .. } => ErrorCode::Raised,
            ErrorKind::Interrupted => ErrorCode::Interrupted,
            ErrorKind::Internal(_) => ErrorCode::Internal,
        }
    }

    /// What is to be undone when a statement fails with this.
    #[must_use]
    pub fn undoes(&self) -> Undoes {
        match &self.kind {
            ErrorKind::Constraint(constraint) => constraint.undoes,
            ErrorKind::Raised { undoes, .. } => *undoes,
            _ => Undoes::Statement,
        }
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self {
            kind,
            at: None,
            inside: None,
        }
    }
}

impl From<otf_sqldb_syntax::Error> for Error {
    fn from(error: otf_sqldb_syntax::Error) -> Self {
        Self {
            kind: ErrorKind::Syntax(error.kind),
            at: Some(error.at.start),
            inside: None,
        }
    }
}

impl From<otf_sqldb_storage::Error> for Error {
    fn from(error: otf_sqldb_storage::Error) -> Self {
        ErrorKind::Storage(error).into()
    }
}

impl From<otf_sqldb_format::Error> for Error {
    /// For what is wrong with the schema's rows, which start on page 1.
    fn from(error: otf_sqldb_format::Error) -> Self {
        otf_sqldb_storage::Error::Page(1, error).into()
    }
}

pub(crate) fn invalid(why: impl Into<String>) -> Error {
    ErrorKind::Invalid(why.into()).into()
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ErrorKind::Syntax(kind) => {
                let at = self.at.unwrap_or_default();
                let error = otf_sqldb_syntax::Error {
                    kind: kind.clone(),
                    at: at..at,
                };
                return error.fmt(f);
            }
            ErrorKind::Storage(error) => return error.fmt(f),
            ErrorKind::Record(error) => write!(f, "a row: {error}")?,
            ErrorKind::Schema { object, why } => {
                write!(f, "the definition of {object} is damaged: {why}")?;
            }
            ErrorKind::NoSuch { what, name } => write!(f, "no such {what}: {name}")?,
            ErrorKind::Ambiguous(name) => write!(f, "ambiguous column name: {name}")?,
            ErrorKind::Denied(what) => write!(f, "not allowed: {what}")?,
            ErrorKind::Unsupported(what) => write!(f, "not supported: {what}")?,
            ErrorKind::Invalid(why) => f.write_str(why)?,
            ErrorKind::Constraint(constraint) => constraint.fmt(f)?,
            ErrorKind::Raised { message, .. } => f.write_str(message)?,
            ErrorKind::Limit(what) => write!(f, "over the limit: {what}")?,
            ErrorKind::Interrupted => f.write_str("interrupted")?,
            ErrorKind::Internal(what) => write!(f, "a fault in SQLDB: {what}")?,
        }
        if let Some(at) = self.at {
            write!(f, " (at byte {at})")?;
        }
        if let Some(inside) = &self.inside {
            write!(f, ", in {inside}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ErrorKind::Storage(error) => Some(error),
            ErrorKind::Record(error) => Some(error),
            _ => None,
        }
    }
}
