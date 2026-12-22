//! SQLite with a fault added on purpose. A tool that misses one is broken.

use std::path::Path;

use crate::engine::{Class, Engine, Failure, Outcome, Sqlite, Value};

/// What is wrong with the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Loses the last row of answers with more than two.
    DropsRow,
    /// Gives integers as reals.
    WrongType,
    /// Gives ordered answers in the opposite order.
    WrongOrder,
    /// Accepts a statement that breaks a constraint, and does nothing.
    HidesError,
    /// Says `UNIQUE` failed when `NOT NULL` did.
    WrongClass,
    /// Refuses a common, valid statement.
    RefusesValid,
    /// Ignores `DELETE` without saying so.
    IgnoresDelete,
    /// Damages the file when it is closed.
    DamagesFile,
    /// Ends the process.
    Aborts,
    /// Never answers.
    Hangs,
    /// Never syncs, so a power cut can lose or damage anything.
    NeverSyncs,
    /// Syncs too rarely, so a power cut loses commits.
    SyncsRarely,
}

impl Fault {
    /// Every fault, with its name.
    pub const ALL: [(Self, &'static str); 12] = [
        (Self::DropsRow, "drops-row"),
        (Self::WrongType, "wrong-type"),
        (Self::WrongOrder, "wrong-order"),
        (Self::HidesError, "hides-error"),
        (Self::WrongClass, "wrong-class"),
        (Self::RefusesValid, "refuses-valid"),
        (Self::IgnoresDelete, "ignores-delete"),
        (Self::DamagesFile, "damages-file"),
        (Self::Aborts, "aborts"),
        (Self::Hangs, "hangs"),
        (Self::NeverSyncs, "never-syncs"),
        (Self::SyncsRarely, "syncs-rarely"),
    ];

    /// The fault with this name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let found = Self::ALL.iter().find(|(_, known)| *known == name);
        found.map(|(fault, _)| *fault)
    }

    /// Its name.
    #[must_use]
    pub fn name(self) -> &'static str {
        let found = Self::ALL.iter().find(|(fault, _)| *fault == self);
        found.map_or("", |(_, name)| name)
    }

    /// Opens a file with the faulty engine.
    ///
    /// # Errors
    ///
    /// When SQLite cannot open it.
    pub fn open(self, path: &Path) -> Result<Planted, Failure> {
        Ok(Planted {
            fault: self,
            inner: Some(Sqlite::open(path)?),
            path: path.to_path_buf(),
        })
    }
}

/// The faulty engine.
pub struct Planted {
    fault: Fault,
    /// Taken when it is closed.
    inner: Option<Sqlite>,
    path: std::path::PathBuf,
}

impl Engine for Planted {
    fn run(&mut self, sql: &str) -> Outcome {
        let Some(inner) = &mut self.inner else {
            return Ok(Vec::new());
        };
        let upper = sql.trim_start().to_uppercase();
        let is = |word: &str| upper.starts_with(word);
        match self.fault {
            Fault::IgnoresDelete if is("DELETE") => return Ok(Vec::new()),
            Fault::Aborts if upper.contains("GROUP BY") => std::process::abort(),
            Fault::Hangs if upper.contains("GROUP BY") => loop {
                std::thread::park();
            },
            Fault::RefusesValid if upper.contains("GROUP BY") => {
                return Err(Failure {
                    class: Class::Error,
                    message: "near \"GROUP\": syntax error".into(),
                    running: false,
                });
            }
            Fault::NeverSyncs if upper.contains("SYNCHRONOUS") => {
                return inner.run("PRAGMA synchronous = OFF");
            }
            Fault::SyncsRarely if upper.contains("SYNCHRONOUS") => {
                return inner.run("PRAGMA synchronous = NORMAL");
            }
            _ => {}
        }
        let mut outcome = inner.run(sql);
        match (&mut outcome, self.fault) {
            (Ok(rows), Fault::DropsRow) if is("SELECT") && rows.len() > 2 => {
                rows.pop();
            }
            (Ok(rows), Fault::WrongType) if is("SELECT") => {
                for value in rows.iter_mut().flatten() {
                    if let Value::Int(number) = value {
                        #[allow(clippy::cast_precision_loss)]
                        let real = *number as f64;
                        *value = Value::Real(real);
                    }
                }
            }
            (Ok(rows), Fault::WrongOrder) if upper.contains("ORDER BY") => rows.reverse(),
            (Err(failure), Fault::HidesError)
                if matches!(failure.class, Class::Unique | Class::NotNull | Class::Check) =>
            {
                return Ok(Vec::new());
            }
            (Err(failure), Fault::WrongClass) if failure.class == Class::NotNull => {
                failure.class = Class::Unique;
            }
            _ => {}
        }
        outcome
    }
}

impl Drop for Planted {
    fn drop(&mut self) {
        self.inner = None;
        if self.fault == Fault::DamagesFile
            && let Ok(mut bytes) = std::fs::read(&self.path)
            && bytes.len() > 5000
        {
            // The second page, which holds a table or an index.
            bytes[4096..4100].fill(0xFF);
            let _ = std::fs::write(&self.path, bytes);
        }
    }
}
