//! Splits a text into tokens, where SQLite would.

/// How a keyword may be used where a name is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Only as a keyword.
    Reserved,
    /// As a name too, wherever the keyword would mean nothing.
    Name,
    /// As a name too, except for an alias without `AS`.
    Join,
}

macro_rules! keywords {
    ($($name:ident $text:literal $class:ident,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Keyword { $($name,)* }

        /// In alphabetical order.
        const KEYWORDS: &[(&str, Keyword, Class)] = &[
            $(($text, Keyword::$name, Class::$class),)*
        ];

        impl Keyword {
            pub(crate) fn class(self) -> Class {
                match self { $(Self::$name => Class::$class,)* }
            }
        }
    };
}

keywords! {
    Abort "ABORT" Name,
    Action "ACTION" Name,
    Add "ADD" Reserved,
    After "AFTER" Name,
    All "ALL" Reserved,
    Alter "ALTER" Reserved,
    Always "ALWAYS" Name,
    Analyze "ANALYZE" Name,
    And "AND" Reserved,
    As "AS" Reserved,
    Asc "ASC" Name,
    Attach "ATTACH" Name,
    Autoincrement "AUTOINCREMENT" Reserved,
    Before "BEFORE" Name,
    Begin "BEGIN" Name,
    Between "BETWEEN" Reserved,
    By "BY" Name,
    Cascade "CASCADE" Name,
    Case "CASE" Reserved,
    Cast "CAST" Name,
    Check "CHECK" Reserved,
    Collate "COLLATE" Reserved,
    Column "COLUMN" Name,
    Commit "COMMIT" Reserved,
    Conflict "CONFLICT" Name,
    Constraint "CONSTRAINT" Reserved,
    Create "CREATE" Reserved,
    Cross "CROSS" Join,
    Current "CURRENT" Name,
    CurrentDate "CURRENT_DATE" Name,
    CurrentTime "CURRENT_TIME" Name,
    CurrentTimestamp "CURRENT_TIMESTAMP" Name,
    Database "DATABASE" Name,
    Default "DEFAULT" Reserved,
    Deferrable "DEFERRABLE" Reserved,
    Deferred "DEFERRED" Name,
    Delete "DELETE" Reserved,
    Desc "DESC" Name,
    Detach "DETACH" Name,
    Distinct "DISTINCT" Reserved,
    Do "DO" Name,
    Drop "DROP" Reserved,
    Each "EACH" Name,
    Else "ELSE" Reserved,
    End "END" Name,
    Escape "ESCAPE" Reserved,
    Except "EXCEPT" Reserved,
    Exclude "EXCLUDE" Name,
    Exclusive "EXCLUSIVE" Name,
    Exists "EXISTS" Reserved,
    Explain "EXPLAIN" Name,
    Fail "FAIL" Name,
    Filter "FILTER" Reserved,
    First "FIRST" Name,
    Following "FOLLOWING" Name,
    For "FOR" Name,
    Foreign "FOREIGN" Reserved,
    From "FROM" Reserved,
    Full "FULL" Join,
    Generated "GENERATED" Name,
    Glob "GLOB" Name,
    Group "GROUP" Reserved,
    Groups "GROUPS" Name,
    Having "HAVING" Reserved,
    If "IF" Name,
    Ignore "IGNORE" Name,
    Immediate "IMMEDIATE" Name,
    In "IN" Reserved,
    Index "INDEX" Reserved,
    Indexed "INDEXED" Reserved,
    Initially "INITIALLY" Name,
    Inner "INNER" Join,
    Insert "INSERT" Reserved,
    Instead "INSTEAD" Name,
    Intersect "INTERSECT" Reserved,
    Into "INTO" Reserved,
    Is "IS" Reserved,
    Isnull "ISNULL" Reserved,
    Join "JOIN" Reserved,
    Key "KEY" Name,
    Last "LAST" Name,
    Left "LEFT" Join,
    Like "LIKE" Name,
    Limit "LIMIT" Reserved,
    Match "MATCH" Name,
    Materialized "MATERIALIZED" Name,
    Natural "NATURAL" Join,
    No "NO" Name,
    Not "NOT" Reserved,
    Nothing "NOTHING" Reserved,
    Notnull "NOTNULL" Reserved,
    Null "NULL" Reserved,
    Nulls "NULLS" Name,
    Of "OF" Name,
    Offset "OFFSET" Name,
    On "ON" Reserved,
    Or "OR" Reserved,
    Order "ORDER" Reserved,
    Others "OTHERS" Name,
    Outer "OUTER" Join,
    Over "OVER" Reserved,
    Partition "PARTITION" Name,
    Plan "PLAN" Name,
    Pragma "PRAGMA" Name,
    Preceding "PRECEDING" Name,
    Primary "PRIMARY" Reserved,
    Query "QUERY" Name,
    Raise "RAISE" Name,
    Range "RANGE" Name,
    Recursive "RECURSIVE" Name,
    References "REFERENCES" Reserved,
    Regexp "REGEXP" Name,
    Reindex "REINDEX" Name,
    Release "RELEASE" Name,
    Rename "RENAME" Name,
    Replace "REPLACE" Name,
    Restrict "RESTRICT" Name,
    Returning "RETURNING" Reserved,
    Right "RIGHT" Join,
    Rollback "ROLLBACK" Name,
    Row "ROW" Name,
    Rows "ROWS" Name,
    Savepoint "SAVEPOINT" Name,
    Select "SELECT" Reserved,
    Set "SET" Reserved,
    Table "TABLE" Reserved,
    Temp "TEMP" Name,
    Temporary "TEMPORARY" Name,
    Then "THEN" Reserved,
    Ties "TIES" Name,
    To "TO" Reserved,
    Transaction "TRANSACTION" Reserved,
    Trigger "TRIGGER" Name,
    Unbounded "UNBOUNDED" Name,
    Union "UNION" Reserved,
    Unique "UNIQUE" Reserved,
    Update "UPDATE" Reserved,
    Using "USING" Reserved,
    Vacuum "VACUUM" Name,
    Values "VALUES" Reserved,
    View "VIEW" Name,
    Virtual "VIRTUAL" Name,
    When "WHEN" Reserved,
    Where "WHERE" Reserved,
    Window "WINDOW" Reserved,
    With "WITH" Name,
    Without "WITHOUT" Name,
}

/// The length of `CURRENT_TIMESTAMP`.
const LONGEST: usize = 17;

/// The keyword that a word is, in any case.
pub(crate) fn keyword(word: &str) -> Option<Keyword> {
    let mut upper = [0; LONGEST];
    let upper = upper.get_mut(..word.len())?;
    upper.copy_from_slice(word.as_bytes());
    upper.make_ascii_uppercase();
    let found = KEYWORDS.binary_search_by(|(text, ..)| text.as_bytes().cmp(upper));
    KEYWORDS.get(found.ok()?).map(|(_, keyword, _)| *keyword)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Token {
    End,
    /// Characters that are no token.
    Illegal,
    Word(Keyword),
    /// A name without quotes.
    Id,
    /// A name in `""`, `[]` or backquotes.
    Quoted,
    String,
    Blob,
    Integer,
    Float,
    /// A number with `_` in it, perhaps in wrong places.
    Separated,
    Variable,
    Semi,
    Open,
    Close,
    Comma,
    Dot,
    Star,
    Slash,
    Percent,
    Plus,
    Minus,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    ShiftLeft,
    ShiftRight,
    BitAnd,
    BitOr,
    BitNot,
    Concat,
    Arrow,
    LongArrow,
}

struct Scan<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Scan<'_> {
    /// A byte ahead, or 0 past the end.
    fn ahead(&self, by: usize) -> u8 {
        let at = self.at.saturating_add(by);
        self.bytes.get(at).copied().unwrap_or(0)
    }

    fn skip(&mut self, by: usize) {
        self.at = self.at.saturating_add(by).min(self.bytes.len());
    }

    fn skip_while(&mut self, accept: impl Fn(u8) -> bool) {
        // No kind of token goes on over a zero byte.
        while self.ahead(0) != 0 && accept(self.ahead(0)) {
            self.skip(1);
        }
    }

    /// Spaces and comments. A comment without an end reaches to that of the text.
    fn skip_space(&mut self) {
        loop {
            match (self.ahead(0), self.ahead(1), self.ahead(2)) {
                // A vertical tab may not come first.
                (b' ' | b'\t' | b'\n' | b'\x0c' | b'\r', ..) => {
                    self.skip_while(|byte| matches!(byte, b' ' | b'\t'..=b'\r'));
                }
                // A byte order mark.
                (0xef, 0xbb, 0xbf) => self.skip(3),
                (b'-', b'-', _) => self.skip_while(|byte| byte != b'\n'),
                (b'/', b'*', third) if third != 0 => {
                    self.skip(2);
                    while self.ahead(0) != 0 && (self.ahead(0), self.ahead(1)) != (b'*', b'/') {
                        self.skip(1);
                    }
                    if self.ahead(0) != 0 {
                        self.skip(2);
                    }
                }
                _ => return,
            }
        }
    }

    fn take(&mut self, length: usize, token: Token) -> Token {
        self.skip(length);
        token
    }

    /// Up to the quote that ends it. Two of them stand for one.
    fn quoted(&mut self, quote: u8, token: Token) -> Token {
        self.skip(1);
        loop {
            self.skip_while(|byte| byte != quote);
            if self.ahead(0) == 0 {
                return Token::Illegal;
            }
            self.skip(1);
            if self.ahead(0) != quote {
                return token;
            }
            self.skip(1);
        }
    }

    /// Digits. Returns whether `_` is among them.
    fn digits(&mut self, accept: impl Fn(u8) -> bool) -> bool {
        let start = self.at;
        self.skip_while(|byte| accept(byte) || byte == b'_');
        self.bytes
            .get(start..self.at)
            .is_some_and(|digits| digits.contains(&b'_'))
    }

    fn number(&mut self) -> Token {
        let digit = |byte: u8| byte.is_ascii_digit();
        let mut token = Token::Integer;
        let mut separated;
        if self.ahead(0) == b'0'
            && self.ahead(1).eq_ignore_ascii_case(&b'x')
            && self.ahead(2).is_ascii_hexdigit()
        {
            self.skip(2);
            separated = self.digits(|byte| byte.is_ascii_hexdigit());
        } else {
            separated = self.digits(digit);
            if self.ahead(0) == b'.' {
                self.skip(1);
                separated |= self.digits(digit);
                token = Token::Float;
            }
            if self.ahead(0).eq_ignore_ascii_case(&b'e') {
                let sign = usize::from(matches!(self.ahead(1), b'+' | b'-'));
                if digit(self.ahead(sign.saturating_add(1))) {
                    self.skip(sign.saturating_add(1));
                    separated |= self.digits(digit);
                    token = Token::Float;
                }
            }
        }
        if in_word(self.ahead(0)) {
            self.skip_while(in_word);
            Token::Illegal
        } else if separated {
            Token::Separated
        } else {
            token
        }
    }

    fn blob(&mut self) -> Token {
        self.skip(2);
        let start = self.at;
        self.skip_while(|byte| byte.is_ascii_hexdigit());
        let even = self.at.saturating_sub(start).is_multiple_of(2);
        let whole = self.ahead(0) == b'\'' && even;
        self.skip_while(|byte| byte != b'\'');
        self.skip(1);
        if whole { Token::Blob } else { Token::Illegal }
    }

    /// `:a`, `@a`, `$a`, and as in Tcl `$a::b(c)`.
    fn variable(&mut self) -> Token {
        self.skip(1);
        let mut named = false;
        loop {
            let byte = self.ahead(0);
            if in_word(byte) {
                named = true;
                self.skip(1);
            } else if byte == b'(' && named {
                self.skip_while(|byte| !matches!(byte, b' ' | b'\t'..=b'\r' | b')'));
                if self.ahead(0) != b')' {
                    return Token::Illegal;
                }
                return self.take(1, Token::Variable);
            } else if byte == b':' && self.ahead(1) == b':' {
                self.skip(2);
            } else if named {
                return Token::Variable;
            } else {
                return Token::Illegal;
            }
        }
    }
}

fn in_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | 0x80..)
}

/// The first token from `at` on: what it is, where it starts and where it ends.
pub(crate) fn next(sql: &str, at: usize) -> (Token, usize, usize) {
    let bytes = sql.as_bytes();
    let mut scan = Scan { bytes, at };
    scan.skip_space();
    let start = scan.at;
    if start >= bytes.len() {
        return (Token::End, start, start);
    }
    let token = match (scan.ahead(0), scan.ahead(1)) {
        (b'-', b'>') if scan.ahead(2) == b'>' => scan.take(3, Token::LongArrow),
        (b'-', b'>') => scan.take(2, Token::Arrow),
        (b'-', _) => scan.take(1, Token::Minus),
        (b'(', _) => scan.take(1, Token::Open),
        (b')', _) => scan.take(1, Token::Close),
        (b';', _) => scan.take(1, Token::Semi),
        (b'+', _) => scan.take(1, Token::Plus),
        (b'*', _) => scan.take(1, Token::Star),
        (b'/', _) => scan.take(1, Token::Slash),
        (b'%', _) => scan.take(1, Token::Percent),
        (b',', _) => scan.take(1, Token::Comma),
        (b'&', _) => scan.take(1, Token::BitAnd),
        (b'~', _) => scan.take(1, Token::BitNot),
        (b'=', b'=') => scan.take(2, Token::Equal),
        (b'=', _) => scan.take(1, Token::Equal),
        (b'<', b'=') => scan.take(2, Token::LessEqual),
        (b'<', b'>') | (b'!', b'=') => scan.take(2, Token::NotEqual),
        (b'<', b'<') => scan.take(2, Token::ShiftLeft),
        (b'<', _) => scan.take(1, Token::Less),
        (b'>', b'=') => scan.take(2, Token::GreaterEqual),
        (b'>', b'>') => scan.take(2, Token::ShiftRight),
        (b'>', _) => scan.take(1, Token::Greater),
        (b'|', b'|') => scan.take(2, Token::Concat),
        (b'|', _) => scan.take(1, Token::BitOr),
        (b'\'', _) => scan.quoted(b'\'', Token::String),
        (quote @ (b'"' | b'`'), _) => scan.quoted(quote, Token::Quoted),
        (b'[', _) => {
            scan.skip_while(|byte| byte != b']');
            if scan.ahead(0) == 0 {
                Token::Illegal
            } else {
                scan.take(1, Token::Quoted)
            }
        }
        (b'0'..=b'9', _) | (b'.', b'0'..=b'9') => scan.number(),
        (b'.', _) => scan.take(1, Token::Dot),
        (b'?', _) => {
            scan.skip(1);
            scan.skip_while(|byte| byte.is_ascii_digit());
            Token::Variable
        }
        (b':' | b'@' | b'$' | b'#', _) => scan.variable(),
        (b'x' | b'X', b'\'') => scan.blob(),
        (first, _) if in_word(first) => {
            scan.skip_while(in_word);
            let word = sql.get(start..scan.at).and_then(keyword);
            word.map_or(Token::Id, Token::Word)
        }
        _ => scan.take(1, Token::Illegal),
    };
    (token, start, scan.at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(sql: &str) -> Vec<(Token, &str)> {
        let mut at = 0;
        let mut found = Vec::new();
        loop {
            let (token, start, end) = next(sql, at);
            if token == Token::End {
                return found;
            }
            assert!(end > at, "{sql}");
            found.push((token, &sql[start..end]));
            at = end;
        }
    }

    fn kinds(sql: &str) -> Vec<Token> {
        tokens(sql).into_iter().map(|(token, _)| token).collect()
    }

    #[test]
    fn keywords_are_in_order_and_found_in_any_case() {
        assert!(KEYWORDS.is_sorted_by(|a, b| a.0 < b.0));
        assert_eq!(KEYWORDS.len(), 147);
        for (text, found, class) in KEYWORDS {
            assert_eq!(keyword(&text.to_lowercase()), Some(*found));
            assert_eq!(found.class(), *class);
        }
        let longest = KEYWORDS.iter().map(|(text, ..)| text.len()).max();
        assert_eq!(longest, Some(LONGEST));
        for word in ["", "selec", "selects", "x", "current_timestamps", "\u{e9}"] {
            assert_eq!(keyword(word), None);
        }
    }

    #[test]
    fn operators_are_as_long_as_they_can_be() {
        use Token::*;
        let sql = "= == != <> < <= << > >= >> | || -> ->> - & ~ + * / % ( ) , . ;";
        let all = [
            Equal,
            Equal,
            NotEqual,
            NotEqual,
            Less,
            LessEqual,
            ShiftLeft,
            Greater,
            GreaterEqual,
            ShiftRight,
            BitOr,
            Concat,
            Arrow,
            LongArrow,
            Minus,
            BitAnd,
            BitNot,
            Plus,
            Star,
            Slash,
            Percent,
            Open,
            Close,
            Comma,
            Dot,
            Semi,
        ];
        assert_eq!(kinds(sql), all);
        assert_eq!(kinds("\u{b}! ^ { \\"), [Illegal; 5]);
    }

    #[test]
    fn numbers() {
        use Token::*;
        for (sql, token) in [
            ("0", Integer),
            ("0x1F", Integer),
            ("1.", Float),
            (".5", Float),
            ("1e5", Float),
            ("1.5E-3", Float),
            ("1e+5", Float),
            ("1_000", Separated),
            ("0xf_f", Separated),
            ("1_", Separated),
            ("1a", Illegal),
            ("0x", Illegal),
            ("0xg", Illegal),
            ("1e", Illegal),
            ("1$", Illegal),
        ] {
            assert_eq!(tokens(sql), [(token, sql)]);
        }
        assert_eq!(tokens("1.2.3"), [(Float, "1.2"), (Float, ".3")]);
        assert_eq!(tokens("1e+x")[0], (Illegal, "1e"));
    }

    #[test]
    fn strings_names_blobs_and_variables() {
        use Token::*;
        for (sql, token) in [
            ("'it''s'", String),
            ("''", String),
            ("\"a\"\"b\"", Quoted),
            ("`a``b`", Quoted),
            ("[a\"b]", Quoted),
            ("'open", Illegal),
            ("'open''", Illegal),
            ("[open", Illegal),
            ("x''", Blob),
            ("X'0aF1'", Blob),
            ("x'0'", Illegal),
            ("x'0g'", Illegal),
            ("x'00", Illegal),
            ("xylem", Id),
            ("_a$1\u{e9}", Id),
            ("?", Variable),
            ("?12", Variable),
            (":a1", Variable),
            ("@a", Variable),
            ("#a", Variable),
            ("$a::b(c)", Variable),
            ("$a(b", Illegal),
            (":", Illegal),
            ("$::", Illegal),
        ] {
            assert_eq!(tokens(sql), [(token, sql)]);
        }
        assert_eq!(tokens("$a(b c)")[0], (Illegal, "$a(b"));
    }

    #[test]
    fn spaces_and_comments() {
        use Token::*;
        for sql in [
            "",
            " \t\r\n\x0c",
            " \x0b",
            "--",
            "-- a",
            "/* a",
            "/* a * /",
            "\u{feff}",
        ] {
            assert_eq!(tokens(sql), [], "{sql:?}");
        }
        assert_eq!(kinds("/*/ 1 */ 2"), [Integer]);
        assert_eq!(kinds("1 -- 2\n 3"), [Integer, Integer]);
        assert_eq!(kinds("1/**/2"), [Integer, Integer]);
        // At the end of the text this starts no comment.
        assert_eq!(kinds("/*"), [Slash, Star]);
    }

    #[test]
    fn a_zero_byte_ends_nothing_quietly() {
        for sql in [
            "\0", "\0 1", "'a\0b'", "[a\0]", "/* \0 */", "-- \0", "x'\0'",
        ] {
            assert!(kinds(sql).contains(&Token::Illegal), "{sql:?}");
        }
    }
}
