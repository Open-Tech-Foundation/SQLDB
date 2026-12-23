/// The kind of value a column prefers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Affinity {
    /// Any, as it is.
    Blob,
    /// Numbers become text.
    Text,
    /// Text that is a number becomes one.
    Numeric,
    /// As `Numeric`. Differs only in a `CAST`.
    Integer,
    /// As `Numeric`, and integers become reals.
    Real,
}

impl Affinity {
    /// That of a type, by SQLite's rules: they look for parts of words.
    #[must_use]
    pub fn of(type_name: &str) -> Self {
        let mut found = Self::Numeric;
        let mut last = [0; 4];
        for byte in type_name.bytes() {
            let [_, a, b, c] = last;
            last = [a, b, c, byte.to_ascii_lowercase()];
            match &last {
                b"char" | b"clob" | b"text" => found = Self::Text,
                b"blob" if matches!(found, Self::Numeric | Self::Real) => found = Self::Blob,
                b"real" | b"floa" | b"doub" if found == Self::Numeric => found = Self::Real,
                [_, b'i', b'n', b't'] => return Self::Integer,
                _ => {}
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affinities_are_found_as_sqlite_does() {
        for (name, expected) in [
            ("INT", Affinity::Integer),
            ("bigint unsigned", Affinity::Integer),
            ("CHARINT", Affinity::Integer),
            ("floating point", Affinity::Integer),
            ("VarChar(10)", Affinity::Text),
            ("CLOB", Affinity::Text),
            ("blobtext", Affinity::Text),
            ("textblob", Affinity::Text),
            ("BLOB", Affinity::Blob),
            ("realblob", Affinity::Blob),
            ("blob real", Affinity::Blob),
            ("int text", Affinity::Integer),
            ("DOUBLE", Affinity::Real),
            ("float", Affinity::Real),
            ("REAL", Affinity::Real),
            ("DECIMAL(10,5)", Affinity::Numeric),
            ("DATETIME", Affinity::Numeric),
            ("in t", Affinity::Numeric),
            ("", Affinity::Numeric),
        ] {
            assert_eq!(Affinity::of(name), expected, "{name}");
        }
    }
}
