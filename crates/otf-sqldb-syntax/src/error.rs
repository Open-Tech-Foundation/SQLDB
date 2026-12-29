use std::fmt;
use std::ops::Range;

/// Why a text is not SQL that SQLDB runs, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// What is wrong.
    pub kind: ErrorKind,
    /// The bytes of the text it is about.
    pub at: Range<usize>,
}

/// What is wrong with a text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Something stands where it may not. Names it, unless it is a value.
    Syntax(String),
    /// The text ends in the middle of a statement.
    Incomplete,
    /// Characters that mean nothing in SQL, such as a string without its end.
    Unrecognized,
    /// SQL that SQLite may know, and SQLDB does not. Names it.
    Unsupported(&'static str),
    /// `ATTACH` or `DETACH`, which it names. SQLDB never opens another file by name.
    Attach(&'static str),
    /// Well formed, and still not allowed. Says why.
    Invalid(&'static str),
    /// More of something than the [`Options`](crate::Options) allow. Names it.
    Limit(&'static str),
}

/// What functions of this crate return.
pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = self.at.start;
        match &self.kind {
            ErrorKind::Syntax(near) => write!(f, "syntax error near {near} (at byte {at})"),
            ErrorKind::Incomplete => write!(f, "the statement is not complete"),
            ErrorKind::Unrecognized => write!(f, "unrecognised characters at byte {at}"),
            ErrorKind::Unsupported(what) | ErrorKind::Attach(what) => {
                write!(f, "not supported: {what}")
            }
            ErrorKind::Invalid(why) => write!(f, "{why} (at byte {at})"),
            ErrorKind::Limit(what) => write!(f, "over the limit: {what}"),
        }
    }
}

impl std::error::Error for Error {}
