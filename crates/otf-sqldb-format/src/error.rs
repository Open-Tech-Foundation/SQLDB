use std::fmt;

/// Why bytes could not be read as part of a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// This is not a SQLite database at all.
    NotADatabase(&'static str),
    /// The bytes break a rule of the format. Says which.
    Corrupt(&'static str),
    /// Valid, but not supported here. Names what is not.
    Unsupported(&'static str),
}

/// What functions of this crate return.
pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotADatabase(why) => write!(f, "not a database: {why}"),
            Self::Corrupt(what) => write!(f, "damaged database: {what}"),
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
        }
    }
}

impl std::error::Error for Error {}
