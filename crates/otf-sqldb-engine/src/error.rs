use std::fmt;

/// Why a statement cannot run.
#[derive(Debug)]
pub struct Error {
    /// What is wrong.
    pub kind: ErrorKind,
    /// The byte of the statement it is about, where that is known.
    pub at: Option<usize>,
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
    /// The schema holds a definition that is damaged.
    #[allow(missing_docs)]
    Schema { object: String, why: String },
    /// Well formed, and still not allowed. Says why.
    Invalid(String),
    /// More of something than the limits allow. Names it.
    Limit(&'static str),
}

/// What functions of this crate return.
pub type Result<T> = std::result::Result<T, Error>;

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self { kind, at: None }
    }
}

impl From<otf_sqldb_syntax::Error> for Error {
    fn from(error: otf_sqldb_syntax::Error) -> Self {
        Self {
            kind: ErrorKind::Syntax(error.kind),
            at: Some(error.at.start),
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
            ErrorKind::Schema { object, why } => {
                write!(f, "the definition of {object} is damaged: {why}")?;
            }
            ErrorKind::Invalid(why) => f.write_str(why)?,
            ErrorKind::Limit(what) => write!(f, "over the limit: {what}")?,
        }
        if let Some(at) = self.at {
            write!(f, ", at byte {at}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ErrorKind::Storage(error) => Some(error),
            _ => None,
        }
    }
}
