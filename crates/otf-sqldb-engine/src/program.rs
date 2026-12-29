//! What a statement is compiled to: a flat list of instructions that work on
//! registers and cursors.

use std::sync::Arc;

use otf_sqldb_format::{Collation, PageNumber};
use otf_sqldb_syntax::Binary;

use crate::affinity::Affinity;
use crate::aggregate::Grouping;
use crate::error::{Constraint, ErrorKind, Result, Undoes};
use crate::json::Json;
use crate::listing::Listing;
use crate::resolved::{Comparison, Fixed};
use crate::sort::{SortOrder, Sorting};
use crate::table::Table;
use crate::value::OwnedValue;
use crate::window::Windowing;

/// The number of a register, which holds a value.
pub(crate) type Register = u32;
/// The number of a cursor.
pub(crate) type CursorId = u32;
/// The place of an instruction.
pub(crate) type Place = u32;

/// One step. A result goes `to` a register.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Instruction {
    Constant {
        constant: u32,
        to: Register,
    },
    Integer {
        value: i64,
        to: Register,
    },
    /// From 1 on. One that was not given is `NULL`.
    Parameter {
        number: u32,
        to: Register,
    },
    Copy {
        from: Register,
        to: Register,
    },

    /// `+` and the like, and `||`.
    Calculate {
        operator: Binary,
        left: Register,
        right: Register,
        to: Register,
    },
    /// `=` and the like.
    Compare {
        operator: Binary,
        how: Comparison,
        left: Register,
        right: Register,
        to: Register,
    },
    /// `AND`, or else `OR`.
    Logic {
        and: bool,
        left: Register,
        right: Register,
        to: Register,
    },
    Not {
        value: Register,
        to: Register,
    },
    BitNot {
        value: Register,
        to: Register,
    },
    Minus {
        value: Register,
        to: Register,
    },
    IsNull {
        value: Register,
        negated: bool,
        to: Register,
    },
    /// Whether it is as true as `truth` says. `NULL` is neither.
    IsTruth {
        value: Register,
        truth: bool,
        negated: bool,
        to: Register,
    },
    Cast {
        value: Register,
        affinity: Affinity,
    },
    /// Makes JSON that a function made a text like any other.
    Plain {
        value: Register,
    },
    /// Makes an integer a real, and leaves other values.
    Widen {
        value: Register,
    },
    /// Changes a value as a column would.
    Convert {
        value: Register,
        affinity: Affinity,
    },
    /// Calls a function with the `count` registers from `first` on.
    Call {
        function: Builtin,
        first: Register,
        count: u32,
        /// How `min` and `max` compare texts.
        collation: Collation,
        /// Where the result must not depend on the time.
        fixed: Fixed,
        to: Register,
    },

    Jump {
        at: Place,
    },
    JumpIfNull {
        value: Register,
        at: Place,
    },
    /// Goes on only with a value that is true.
    JumpUnless {
        value: Register,
        at: Place,
    },
    JumpIf {
        value: Register,
        at: Place,
    },
    /// If the value alone decides `AND` or `OR`, makes it the result and jumps.
    Decide {
        and: bool,
        value: Register,
        at: Place,
    },

    /// Goes on at `at`, until `Return`.
    Enter {
        at: Place,
    },
    Return,

    /// Opens a cursor on a tree, one of rows by number or one of keys.
    Open {
        cursor: CursorId,
        root: PageNumber,
        keyed: bool,
    },
    /// Moves to the first row, or `back`wards the last. Jumps if there is none.
    First {
        cursor: CursorId,
        back: bool,
        at: Place,
    },
    /// Moves to the next row in that direction. Jumps if there is one.
    Next {
        cursor: CursorId,
        back: bool,
        at: Place,
    },
    /// Moves to the first row whose number is not below a register's, or backwards
    /// not above it. Jumps if there is none.
    SeekRow {
        cursor: CursorId,
        back: bool,
        value: Register,
        at: Place,
    },
    /// Jumps if the number of the current row is above a register's, or backwards
    /// below it.
    PastRow {
        cursor: CursorId,
        back: bool,
        value: Register,
        at: Place,
    },
    /// Moves to the row with this number, which an index says is there. If `later`, once
    /// something of the row is needed.
    FindRow {
        cursor: CursorId,
        value: Register,
        later: bool,
    },
    /// Moves to the first entry that is not before a key, or `after` all those that
    /// start with it. Backwards, to the entry before that one. Jumps if there is none.
    Seek {
        cursor: CursorId,
        back: bool,
        key: u32,
        after: bool,
        at: Place,
    },
    /// Jumps if the current entry is after a key, or backwards before it, or `equal`
    /// to it as far as that goes.
    Past {
        cursor: CursorId,
        back: bool,
        key: u32,
        equal: bool,
        at: Place,
    },
    /// Moves to the entry with this key, which an index says is there. If `later`, once
    /// something of the entry is needed.
    Find {
        cursor: CursorId,
        key: u32,
        later: bool,
    },
    /// Changes a value to what a comparison with a column of this kind sees.
    Adapt {
        value: Register,
        affinity: Affinity,
    },
    /// Makes an end of a range of row numbers a whole number that is inside. Jumps
    /// if there can be no such row.
    RowEdge {
        value: Register,
        high: bool,
        exclusive: bool,
        at: Place,
    },
    /// Sorts registers, and makes those `NULL` that repeat another.
    Gather {
        first: Register,
        count: u32,
        order: KeyOrder,
    },
    /// Copies the next of these registers. Jumps if there is no more, or a `NULL`.
    Item {
        first: Register,
        count: u32,
        /// How many it has given.
        given: Register,
        to: Register,
        at: Place,
    },
    /// A value of the current row, or if its record is too short a constant.
    Column {
        cursor: CursorId,
        place: u32,
        missing: u32,
        to: Register,
    },
    Rowid {
        cursor: CursorId,
        to: Register,
    },
    /// Makes registers `NULL`: those of a list in the program.
    Clear {
        list: u32,
    },

    /// Fails unless the value is a whole number, and makes it one.
    WholeNumber {
        value: Register,
    },
    /// Takes one from a number above 0, and jumps.
    Skip {
        value: Register,
        at: Place,
    },
    /// Takes one from a number above 0, and jumps if none is left.
    Count {
        value: Register,
        at: Place,
    },

    /// Starts to sort rows. Only as many are kept as `LIMIT` and `OFFSET` need, if
    /// these registers hold them.
    Sort {
        sorter: u32,
        limit: Option<Register>,
        offset: Option<Register>,
    },
    /// Adds the row that starts in this register.
    SortAdd {
        sorter: u32,
        first: Register,
    },
    /// Ends the adding.
    SortEnd {
        sorter: u32,
    },
    /// Takes the next row out, and jumps if there is one.
    SortNext {
        sorter: u32,
        first: Register,
        at: Place,
    },
    /// Jumps if the row in these registers was seen before.
    Seen {
        set: u32,
        first: Register,
        at: Place,
    },
    /// Jumps if the row in these registers is the same as the last one it was asked
    /// about, for rows of which equal ones follow each other.
    Repeats {
        set: u32,
        first: Register,
        at: Place,
    },
    /// Counts all entries of a tree.
    CountRows {
        cursor: CursorId,
        to: Register,
    },
    /// Jumps if there is no group yet, or the only one is that whose key starts in this
    /// register.
    SameGroup {
        grouping: u32,
        first: Register,
        at: Place,
    },
    /// Goes to the group whose key starts in this register.
    Group {
        first: Register,
        grouping: u32,
    },
    /// Lets an aggregate of the group see the values that start in this register.
    Step {
        grouping: u32,
        aggregate: u32,
        first: Register,
    },
    /// Jumps unless the group should keep the columns of the current row.
    UnlessKept {
        grouping: u32,
        at: Place,
    },
    /// Keeps them.
    Keep {
        grouping: u32,
        first: Register,
    },
    /// Takes the next group out, the results of its aggregates and what it kept, and
    /// jumps if there is one.
    NextGroup {
        grouping: u32,
        first: Register,
        at: Place,
    },

    /// Forgets the rows of a query with windows.
    ForgetWindows {
        windowing: u32,
    },
    /// Puts one in.
    WindowAdd {
        windowing: u32,
        first: Register,
    },
    /// Ends that.
    WindowEnd {
        windowing: u32,
    },
    /// Takes the next row with its results, and jumps if there is one.
    WindowNext {
        windowing: u32,
        first: Register,
        at: Place,
    },

    /// Forgets the rows of a set, or of groups.
    Forget {
        set: u32,
    },
    ForgetGroups {
        grouping: u32,
    },
    /// Adds a row to a set, in place of one like it.
    SetAdd {
        set: u32,
        first: Register,
    },
    SetRemove {
        set: u32,
        first: Register,
    },
    /// Moves the row like this one from a set into another, if there is one.
    SetMove {
        from: u32,
        set: u32,
        first: Register,
    },
    /// Takes the first row out of a set, and jumps if there is one.
    SetNext {
        set: u32,
        first: Register,
        at: Place,
    },
    /// Adds the row in these registers to a set, unless memory is short: then it jumps.
    Collect {
        set: u32,
        first: Register,
        at: Place,
    },
    /// Puts the last value of the next row of a set in its register. That is the first
    /// after the row in the registers, and must have its first `keys` values. Jumps if
    /// there is none.
    SetSeek {
        set: u32,
        first: Register,
        keys: u32,
        at: Place,
    },
    /// Copies the first value of a set after the `last`, which it becomes. Jumps if
    /// there is none.
    SetItem {
        set: u32,
        last: Register,
        to: Register,
        at: Place,
    },
    /// Whether `IN` a set there is the row.
    Member {
        set: u32,
        first: Register,
        to: Register,
    },
    /// `=` and the like, for rows.
    CompareRows {
        operator: Binary,
        how: u32,
        left: Register,
        right: Register,
        to: Register,
    },

    /// Drops the rows of a store.
    Drop {
        store: u32,
    },
    /// Adds a row to a store.
    Put {
        store: u32,
        first: Register,
    },
    /// Fills a store with what a listing has, or only what it has for a name.
    List {
        listing: u32,
        name: Option<Register>,
        store: u32,
    },
    /// Fills a store with the elements of JSON.
    Json {
        json: Register,
        path: Option<Register>,
        /// Whether also with those further inside.
        deep: bool,
        store: u32,
    },
    /// Copies the row with the number in `place`, and adds one to that. Jumps if there
    /// is none.
    Fetch {
        store: u32,
        place: Register,
        first: Register,
        at: Place,
    },
    /// Marks the row fetched last, as `place` says.
    Mark {
        store: u32,
        place: Register,
    },
    /// Takes all marks away.
    Unmark {
        store: u32,
    },
    /// Jumps if the row fetched last is marked.
    IfMarked {
        store: u32,
        place: Register,
        at: Place,
    },
    /// Lets a cursor stand for a row of `NULL`s until it moves.
    NullRow {
        cursor: CursorId,
    },
    IfNullRow {
        cursor: CursorId,
        at: Place,
    },

    /// Lets a routine start there when `Swap` comes to it.
    Start {
        routine: Register,
        at: Place,
    },
    /// Goes on where the routine was, and lets it stand for this place.
    Swap {
        routine: Register,
    },

    /// Fails if the value is `NULL`.
    NotNull {
        value: Register,
        failure: u32,
    },
    /// Fails if the value is false, but not if it is `NULL`.
    Check {
        value: Register,
        failure: u32,
    },
    Fail {
        failure: u32,
    },
    /// Changes the values of a row to what its columns take, or fails in a `STRICT`
    /// table.
    Conform {
        shape: u32,
        first: Register,
    },
    /// Notes a row number that a table with `AUTOINCREMENT` gave.
    SequenceUsed {
        sequence: u32,
        by: Register,
    },
    /// A number for a new row: above all others, and above those of its sequence.
    NewRow {
        root: PageNumber,
        sequence: Option<u32>,
        to: Register,
    },
    /// Jumps if there is a row with this number.
    RowTaken {
        root: PageNumber,
        value: Register,
        at: Place,
    },
    /// Jumps if there is an entry with this key and nothing in the key is `NULL`.
    /// Copies the values of the entry in these places to registers.
    EntryTaken {
        root: PageNumber,
        key: u32,
        places: u32,
        first: Register,
        at: Place,
    },
    /// Moves to the row with this number, or jumps if there is none.
    Locate {
        cursor: CursorId,
        value: Register,
        at: Place,
    },
    LocateKey {
        cursor: CursorId,
        key: u32,
        at: Place,
    },
    PutRow {
        root: PageNumber,
        rowid: Register,
        record: u32,
    },
    PutEntry {
        root: PageNumber,
        key: u32,
        record: u32,
    },
    /// Removes a row that is there.
    RemoveRow {
        root: PageNumber,
        rowid: Register,
    },
    RemoveEntry {
        root: PageNumber,
        key: u32,
    },
    /// Removes everything in a tree, and counts that as rows changed.
    Empty {
        root: PageNumber,
        counted: bool,
    },
    /// Counts a row as changed, and notes the number of one that was inserted.
    Changed {
        inserted: Option<Register>,
    },
    /// Reads the highest row number that a table with `AUTOINCREMENT` ever had, from
    /// the table at `root`. All programs of a statement share it.
    SequenceRead {
        root: PageNumber,
        table: u32,
        sequence: u32,
    },
    SequenceWrite {
        root: PageNumber,
        table: u32,
        sequence: u32,
    },
    /// Notes a key that has no parent, or had none for a while. All programs of a
    /// statement share these.
    NoteKey {
        link: u32,
        first: Register,
    },
    /// Takes one of them out and jumps, unless there is none.
    NextKey {
        link: u32,
        first: Register,
        at: Place,
    },

    /// Runs another program of the statement, with the values of its first registers.
    /// Jumps if that says to leave the row alone.
    Run {
        program: u32,
        first: Register,
        at: Place,
    },
    /// Ends a trigger, and lets the row that set it off alone.
    Leave,
    /// Fails as a trigger asks, with this message.
    Raise {
        message: Register,
        undoes: Undoes,
    },
    /// Ends a statement in a trigger: `changes()` tells what it did from here on.
    Counted,

    /// Gives the host the row in the result registers.
    Row,
    Halt,
}

/// The columns of a table, for [`Instruction::Conform`].
#[derive(Debug, Clone)]
pub(crate) struct Shape {
    pub table: Box<str>,
    pub strict: bool,
    /// `None` for one that is right already.
    pub columns: Vec<Option<ShapeColumn>>,
}

#[derive(Debug, Clone)]
pub(crate) struct ShapeColumn {
    pub name: Box<str>,
    pub type_name: Box<str>,
    pub affinity: Affinity,
}

/// One value of a record that is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Null,
    Register(Register),
    /// Of a column for reals, where a whole number takes less room.
    Real(Register),
}

/// Keys that could not be checked before the transaction ends.
#[derive(Debug, Clone)]
pub(crate) struct Later {
    pub link: u32,
    /// The table with the foreign key, and which of its keys.
    pub child: Box<str>,
    pub key: usize,
    pub parent: Arc<Table>,
}

/// How a part of a key is ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyOrder {
    pub collation: Collation,
    pub descending: bool,
}

/// What a set holds.
#[derive(Debug, Clone)]
pub(crate) struct SetOf {
    /// How the first values of a row are compared.
    pub orders: Arc<[SortOrder]>,
    /// How many it has.
    pub width: u32,
}

/// The functions the machine calls, by their names, and the fewest and most arguments
/// each takes.
macro_rules! builtins {
    ($($own:ident: $($name:literal)|+, $least:literal, $most:expr;)*) => {
        /// A function the machine calls.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        pub(crate) enum Builtin {
            $($own,)*
        }

        impl Builtin {
            /// All of them, by each name.
            #[cfg(test)]
            pub(crate) const ALL: &[(&str, Self)] = &[$($(($name, Self::$own),)+)*];

            /// The function of that name, in lower case.
            pub(crate) fn of(name: &str) -> Option<Self> {
                match name {
                    $($($name)|+ => Some(Self::$own),)*
                    _ => None,
                }
            }

            /// How many arguments it takes.
            pub(crate) const fn takes(self) -> std::ops::RangeInclusive<u32> {
                match self {
                    $(Self::$own => $least..=$most,)*
                }
            }
        }
    };
}

const ANY: u32 = u32::MAX;

builtins! {
    Arrow: "->", 2, 2;
    LongArrow: "->>", 2, 2;
    Abs: "abs", 1, 1;
    Acos: "acos", 1, 1;
    Acosh: "acosh", 1, 1;
    Asin: "asin", 1, 1;
    Asinh: "asinh", 1, 1;
    Atan: "atan", 1, 1;
    Atan2: "atan2", 2, 2;
    Atanh: "atanh", 1, 1;
    Ceil: "ceil" | "ceiling", 1, 1;
    Changes: "changes", 0, 0;
    Char: "char", 0, ANY;
    Concat: "concat", 1, ANY;
    ConcatWith: "concat_ws", 2, ANY;
    Cos: "cos", 1, 1;
    Cosh: "cosh", 1, 1;
    Date: "date", 0, ANY;
    DateTime: "datetime", 0, ANY;
    Degrees: "degrees", 1, 1;
    Exp: "exp", 1, 1;
    Floor: "floor", 1, 1;
    Format: "format" | "printf", 0, ANY;
    Glob: "glob", 2, 2;
    Hex: "hex", 1, 1;
    Instr: "instr", 2, 2;
    Json: "json", 1, 1;
    JsonArray: "json_array", 0, ANY;
    JsonArrayInsert: "json_array_insert", 0, ANY;
    JsonArrayLength: "json_array_length", 1, 2;
    JsonErrorPosition: "json_error_position", 1, 1;
    JsonExtract: "json_extract", 0, ANY;
    JsonInsert: "json_insert", 0, ANY;
    JsonObject: "json_object", 0, ANY;
    JsonPatch: "json_patch", 2, 2;
    JsonPretty: "json_pretty", 1, 2;
    JsonQuote: "json_quote", 1, 1;
    JsonRemove: "json_remove", 0, ANY;
    JsonReplace: "json_replace", 0, ANY;
    JsonSet: "json_set", 0, ANY;
    JsonType: "json_type", 1, 2;
    JsonValid: "json_valid", 1, 2;
    Jsonb: "jsonb", 1, 1;
    JsonbArray: "jsonb_array", 0, ANY;
    JsonbArrayInsert: "jsonb_array_insert", 0, ANY;
    JsonbExtract: "jsonb_extract", 0, ANY;
    JsonbInsert: "jsonb_insert", 0, ANY;
    JsonbObject: "jsonb_object", 0, ANY;
    JsonbPatch: "jsonb_patch", 2, 2;
    JsonbRemove: "jsonb_remove", 0, ANY;
    JsonbReplace: "jsonb_replace", 0, ANY;
    JsonbSet: "jsonb_set", 0, ANY;
    JulianDay: "julianday", 0, ANY;
    LastRowid: "last_insert_rowid", 0, 0;
    LeftTrim: "ltrim", 1, 2;
    Length: "length", 1, 1;
    Like: "like", 2, 3;
    Ln: "ln", 1, 1;
    Log: "log", 1, 2;
    Log10: "log10", 1, 1;
    Log2: "log2", 1, 1;
    Lower: "lower", 1, 1;
    Max: "max", 2, ANY;
    Min: "min", 2, ANY;
    Mod: "mod", 2, 2;
    OctetLength: "octet_length", 1, 1;
    OwnVersion: "sqldb_version", 0, 0;
    Pi: "pi", 0, 0;
    Pow: "pow" | "power", 2, 2;
    Quote: "quote", 1, 1;
    Radians: "radians", 1, 1;
    Random: "random", 0, 0;
    RandomBlob: "randomblob", 1, 1;
    Replace: "replace", 3, 3;
    RightTrim: "rtrim", 1, 2;
    Round: "round", 1, 2;
    Sign: "sign", 1, 1;
    Sin: "sin", 1, 1;
    Sinh: "sinh", 1, 1;
    Sqrt: "sqrt", 1, 1;
    Strftime: "strftime", 0, ANY;
    Substr: "substr" | "substring", 2, 3;
    Tan: "tan", 1, 1;
    Tanh: "tanh", 1, 1;
    Time: "time", 0, ANY;
    TimeDiff: "timediff", 2, 2;
    TotalChanges: "total_changes", 0, 0;
    Trim: "trim", 1, 2;
    Trunc: "trunc", 1, 1;
    TypeOf: "typeof", 1, 1;
    Unhex: "unhex", 1, 2;
    Unicode: "unicode", 1, 1;
    Unistr: "unistr", 1, 1;
    UnistrQuote: "unistr_quote", 1, 1;
    UnixEpoch: "unixepoch", 0, ANY;
    Upper: "upper", 1, 1;
    Version: "sqlite_version", 0, 0;
    ZeroBlob: "zeroblob", 1, 1;
}

impl Builtin {
    /// Whether it is about JSON.
    pub(crate) fn is_json(self) -> bool {
        (Self::Json..=Self::JsonbSet).contains(&self)
            || matches!(self, Self::Arrow | Self::LongArrow)
    }

    /// Its name, for an error about the time.
    pub(crate) fn time_name(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::Time => "time",
            Self::DateTime => "datetime",
            Self::JulianDay => "julianday",
            Self::UnixEpoch => "unixepoch",
            Self::TimeDiff => "timediff",
            _ => "strftime",
        }
    }
}

/// A compiled statement. It can run many times, against the schema it was compiled
/// for.
#[derive(Debug, Clone, Default)]
pub struct Program {
    pub(crate) code: Vec<Instruction>,
    pub(crate) constants: Vec<OwnedValue>,
    /// For [`Instruction::Clear`].
    pub(crate) lists: Vec<Vec<Register>>,
    /// The first parts of keys, each in a register.
    pub(crate) keys: Vec<Vec<(Register, KeyOrder)>>,
    /// For [`Instruction::Sort`].
    pub(crate) sorters: Vec<Sorting>,
    /// For [`Instruction::Seen`] and others.
    pub(crate) sets: Vec<SetOf>,
    /// For [`Instruction::Put`]: how many values a row has.
    pub(crate) stores: Vec<u32>,
    /// For [`Instruction::List`].
    pub(crate) listings: Vec<Arc<Listing>>,
    /// For [`Instruction::CompareRows`].
    pub(crate) comparisons: Vec<Vec<Comparison>>,
    /// For [`Instruction::Group`].
    pub(crate) groupings: Vec<Grouping>,
    pub(crate) windowings: Vec<Windowing>,
    /// For [`Instruction::Fail`] and others.
    pub(crate) failures: Vec<Constraint>,
    /// For [`Instruction::Conform`].
    pub(crate) shapes: Vec<Shape>,
    /// For [`Instruction::PutRow`] and `PutEntry`.
    pub(crate) records: Vec<Vec<Part>>,
    /// For [`Instruction::EntryTaken`].
    pub(crate) places: Vec<Vec<u32>>,
    /// The keys that are left for the end of the transaction.
    pub(crate) later: Vec<Later>,
    /// For [`Instruction::NoteKey`]: the keys of each foreign key.
    pub(crate) links: Vec<SetOf>,
    /// How many tables count their row numbers.
    pub(crate) sequences: u32,
    /// What [`Instruction::Run`] runs: triggers, and what foreign keys do. Those have
    /// none themselves.
    pub(crate) called: Vec<Program>,
    /// How many values it expects in its first registers.
    pub(crate) arguments: u32,
    /// Which of the triggers it is, if it is one.
    pub(crate) trigger: Option<u32>,
    /// How many triggers there are, and whether one can set off itself.
    pub(crate) triggers: u32,
    pub(crate) recursive: bool,
    /// Whether it changes anything.
    pub(crate) writes: bool,
    /// How it finds the rows of each table.
    pub(crate) plan: Vec<String>,
    pub(crate) registers: u32,
    pub(crate) cursors: u32,
    /// The registers of a row of the result.
    pub(crate) first: Register,
    pub(crate) columns: Vec<Box<str>>,
}

impl Program {
    /// The names of the columns of its result.
    #[must_use]
    pub fn columns(&self) -> &[Box<str>] {
        &self.columns
    }

    /// How it finds the rows of each table it reads, as SQLite's `EXPLAIN QUERY PLAN`
    /// would say.
    #[must_use]
    pub fn plan(&self) -> &[String] {
        &self.plan
    }

    /// Whether it changes the database, so that it needs a transaction to
    /// [`write`](Self::write) in.
    #[must_use]
    pub fn writes(&self) -> bool {
        self.writes
    }

    /// Checks that no instruction can use what the program does not have, so that
    /// the machine need not trust the compiler.
    pub(crate) fn verify(&self) -> Result<()> {
        let mut all = std::iter::once(self).chain(&self.called);
        all.try_for_each(|own| own.verify_in(self))
    }

    fn verify_in(&self, whole: &Self) -> Result<()> {
        let counts = |sequence: &u32| *sequence < whole.sequences;
        let linked = |link: &u32| whole.links.get(*link as usize);
        let wrong = |place: usize| {
            let what = format!("instruction {place} of {}", self.code.len());
            Err(ErrorKind::Internal(what).into())
        };
        let register = |register: &Register| *register < self.registers;
        let cursor = |cursor: &CursorId| *cursor < self.cursors;
        let constant = |constant: &u32| (*constant as usize) < self.constants.len();
        let place = |place: &Place| (*place as usize) < self.code.len();
        let range = |first: &Register, count: usize| {
            u64::from(*first).saturating_add(count as u64) <= u64::from(self.registers)
        };
        let key = |key: &u32| {
            let key = self.keys.get(*key as usize);
            key.is_some_and(|key| key.iter().all(|(value, _)| register(value)))
        };
        let sorting = |sorter: &u32| self.sorters.get(*sorter as usize);
        let grouping = |of: &u32| self.groupings.get(*of as usize);
        let windowing = |of: &u32| self.windowings.get(*of as usize);
        let stored = |store: &u32| self.stores.get(*store as usize);
        let failure = |failure: &u32| (*failure as usize) < self.failures.len();
        let record = |record: &u32| {
            let record = self.records.get(*record as usize);
            record.is_some_and(|parts| {
                parts.iter().all(|part| match part {
                    Part::Null => true,
                    Part::Register(value) | Part::Real(value) => register(value),
                })
            })
        };
        for (at, instruction) in self.code.iter().enumerate() {
            use Instruction as I;
            let right = match instruction {
                I::Constant { constant: id, to } => constant(id) && register(to),
                I::Integer { value: _, to } | I::Parameter { number: _, to } => register(to),
                I::Copy { from, to } => register(from) && register(to),
                I::Calculate {
                    operator,
                    left,
                    right,
                    to,
                } => calculates(*operator) && register(left) && register(right) && register(to),
                I::Compare {
                    operator,
                    how: _,
                    left,
                    right,
                    to,
                } => compares(*operator) && register(left) && register(right) && register(to),
                I::Logic {
                    and: _,
                    left,
                    right,
                    to,
                } => register(left) && register(right) && register(to),
                I::Not { value, to }
                | I::BitNot { value, to }
                | I::Minus { value, to }
                | I::IsNull {
                    value,
                    negated: _,
                    to,
                }
                | I::IsTruth {
                    value,
                    truth: _,
                    negated: _,
                    to,
                } => register(value) && register(to),
                I::Cast { value, affinity: _ }
                | I::Convert { value, affinity: _ }
                | I::Plain { value }
                | I::Widen { value }
                | I::Adapt { value, affinity: _ }
                | I::WholeNumber { value } => register(value),
                I::Call {
                    function,
                    first,
                    count,
                    collation: _,
                    fixed: _,
                    to,
                } => {
                    function.takes().contains(count)
                        && range(first, *count as usize)
                        && register(to)
                }
                I::Jump { at } | I::Enter { at } => place(at),
                I::JumpIfNull { value, at }
                | I::JumpUnless { value, at }
                | I::JumpIf { value, at }
                | I::Decide { and: _, value, at }
                | I::Skip { value, at }
                | I::Count { value, at }
                | I::RowEdge {
                    value,
                    high: _,
                    exclusive: _,
                    at,
                } => register(value) && place(at),
                I::SeekRow {
                    cursor: id,
                    back: _,
                    value,
                    at,
                }
                | I::PastRow {
                    cursor: id,
                    back: _,
                    value,
                    at,
                } => cursor(id) && register(value) && place(at),
                I::FindRow {
                    cursor: id, value, ..
                } => cursor(id) && register(value),
                I::Seek {
                    cursor: id,
                    back: _,
                    key: of,
                    after: _,
                    at,
                }
                | I::Past {
                    cursor: id,
                    back: _,
                    key: of,
                    equal: _,
                    at,
                } => cursor(id) && key(of) && place(at),
                I::Find {
                    cursor: id,
                    key: of,
                    ..
                } => cursor(id) && key(of),
                I::Gather {
                    first,
                    count,
                    order: _,
                } => range(first, *count as usize),
                I::Item {
                    first,
                    count,
                    given,
                    to,
                    at,
                } => range(first, *count as usize) && register(given) && register(to) && place(at),
                I::Open {
                    cursor: id,
                    root: _,
                    keyed: _,
                } => cursor(id),
                I::First {
                    cursor: id,
                    back: _,
                    at,
                }
                | I::Next {
                    cursor: id,
                    back: _,
                    at,
                } => cursor(id) && place(at),
                I::Column {
                    cursor: id,
                    place: _,
                    missing,
                    to,
                } => cursor(id) && constant(missing) && register(to),
                I::Rowid { cursor: id, to } => cursor(id) && register(to),
                I::Clear { list } => {
                    let list = self.lists.get(*list as usize);
                    list.is_some_and(|list| list.iter().all(register))
                }
                I::Sort {
                    sorter,
                    limit,
                    offset,
                } => {
                    let bounds = limit.iter().chain(offset).all(register);
                    sorting(sorter).is_some() && bounds
                }
                I::SortEnd { sorter } => sorting(sorter).is_some(),
                I::SortAdd { sorter, first } => {
                    sorting(sorter).is_some_and(|of| range(first, of.width as usize))
                }
                I::SortNext { sorter, first, at } => {
                    sorting(sorter).is_some_and(|of| range(first, of.width as usize)) && place(at)
                }
                I::Seen { set, first, at }
                | I::Repeats { set, first, at }
                | I::Collect { set, first, at }
                | I::SetNext { set, first, at } => {
                    let set = self.sets.get(*set as usize);
                    set.is_some_and(|set| range(first, set.width as usize)) && place(at)
                }
                I::CountRows { cursor: id, to } => cursor(id) && register(to),
                I::SameGroup {
                    grouping: of,
                    first,
                    at,
                } => grouping(of).is_some_and(|of| range(first, of.keys.len())) && place(at),
                I::Group {
                    first,
                    grouping: of,
                } => grouping(of).is_some_and(|of| range(first, of.keys.len())),
                I::Step {
                    grouping: of,
                    aggregate,
                    first,
                } => {
                    let of = grouping(of).and_then(|of| of.aggregates.get(*aggregate as usize));
                    of.is_some_and(|of| range(first, of.width()))
                }
                I::UnlessKept { grouping: of, at } => grouping(of).is_some() && place(at),
                I::Keep {
                    grouping: of,
                    first,
                } => grouping(of).is_some_and(|of| range(first, of.kept as usize)),
                I::NextGroup {
                    grouping: of,
                    first,
                    at,
                } => {
                    let width =
                        |of: &Grouping| of.aggregates.len().saturating_add(of.kept as usize);
                    grouping(of).is_some_and(|of| range(first, width(of))) && place(at)
                }
                I::ForgetWindows { windowing: of } | I::WindowEnd { windowing: of } => {
                    windowing(of).is_some()
                }
                I::WindowAdd {
                    windowing: of,
                    first,
                } => windowing(of).is_some_and(|of| range(first, of.width as usize)),
                I::WindowNext {
                    windowing: of,
                    first,
                    at,
                } => windowing(of).is_some_and(|of| range(first, of.width as usize)) && place(at),
                I::Forget { set } => (*set as usize) < self.sets.len(),
                I::ForgetGroups { grouping: of } => grouping(of).is_some(),
                I::SetAdd { set, first } | I::SetRemove { set, first } => {
                    let set = self.sets.get(*set as usize);
                    set.is_some_and(|set| range(first, set.width as usize))
                }
                I::SetMove { from, set, first } => {
                    let width = |set: &u32| Some(self.sets.get(*set as usize)?.width);
                    let own = width(set).filter(|own| width(from) == Some(*own));
                    own.is_some_and(|own| range(first, own as usize))
                }
                I::SetSeek {
                    set,
                    first,
                    keys,
                    at,
                } => {
                    let set = self.sets.get(*set as usize);
                    set.is_some_and(|set| *keys < set.width && range(first, set.width as usize))
                        && place(at)
                }
                I::SetItem { set, last, to, at } => {
                    let set = self.sets.get(*set as usize);
                    set.is_some_and(|set| set.width == 1)
                        && register(last)
                        && register(to)
                        && place(at)
                }
                I::Member { set, first, to } => {
                    let set = self.sets.get(*set as usize);
                    set.is_some_and(|set| range(first, set.width as usize)) && register(to)
                }
                I::CompareRows {
                    operator,
                    how,
                    left,
                    right,
                    to,
                } => {
                    let how = self.comparisons.get(*how as usize);
                    compares(*operator)
                        && how.is_some_and(|how| range(left, how.len()) && range(right, how.len()))
                        && register(to)
                }
                I::Drop { store } | I::Unmark { store } => stored(store).is_some(),
                I::List {
                    listing,
                    name,
                    store,
                } => {
                    let listing = self.listings.get(*listing as usize);
                    let width = listing.map(|own| own.lister().columns().len());
                    width.is_some()
                        && width == stored(store).map(|width| *width as usize)
                        && name.as_ref().is_none_or(register)
                }
                I::Json {
                    json, path, store, ..
                } => {
                    stored(store).is_some_and(|width| *width as usize == Json::COLUMNS)
                        && register(json)
                        && path.as_ref().is_none_or(register)
                }
                I::Put { store, first } => {
                    stored(store).is_some_and(|width| range(first, *width as usize))
                }
                I::Fetch {
                    store,
                    place: number,
                    first,
                    at,
                } => {
                    stored(store).is_some_and(|width| range(first, *width as usize))
                        && register(number)
                        && place(at)
                }
                I::Mark {
                    store,
                    place: number,
                } => stored(store).is_some() && register(number),
                I::IfMarked {
                    store,
                    place: number,
                    at,
                } => stored(store).is_some() && register(number) && place(at),
                I::NullRow { cursor: id } => cursor(id),
                I::IfNullRow { cursor: id, at } => cursor(id) && place(at),
                I::Start { routine, at } => register(routine) && place(at),
                I::Swap { routine } => register(routine),
                I::NotNull { value, failure: of } | I::Check { value, failure: of } => {
                    register(value) && failure(of)
                }
                I::Fail { failure: of } => failure(of),
                I::Conform { shape, first } => {
                    let shape = self.shapes.get(*shape as usize);
                    shape.is_some_and(|shape| range(first, shape.columns.len()))
                }
                I::SequenceUsed { sequence, by } => counts(sequence) && register(by),
                I::NewRow {
                    root: _,
                    sequence,
                    to,
                } => sequence.iter().all(counts) && register(to),
                I::RowTaken { root: _, value, at } => register(value) && place(at),
                I::EntryTaken {
                    root: _,
                    key: of,
                    places,
                    first,
                    at,
                } => {
                    let places = self.places.get(*places as usize);
                    key(of) && places.is_some_and(|of| range(first, of.len())) && place(at)
                }
                I::Locate {
                    cursor: id,
                    value,
                    at,
                } => cursor(id) && register(value) && place(at),
                I::LocateKey {
                    cursor: id,
                    key: of,
                    at,
                } => cursor(id) && key(of) && place(at),
                I::PutRow {
                    root: _,
                    rowid,
                    record: of,
                } => register(rowid) && record(of),
                I::PutEntry {
                    root: _,
                    key: of,
                    record: parts,
                } => key(of) && record(parts),
                I::RemoveRow { root: _, rowid } => register(rowid),
                I::RemoveEntry { root: _, key: of } => key(of),
                I::Empty {
                    root: _,
                    counted: _,
                } => true,
                I::Changed { inserted } => inserted.iter().all(register),
                I::SequenceRead {
                    root: _,
                    table,
                    sequence,
                }
                | I::SequenceWrite {
                    root: _,
                    table,
                    sequence,
                } => constant(table) && counts(sequence),
                I::NoteKey { link, first } => {
                    linked(link).is_some_and(|own| range(first, own.width as usize))
                }
                I::NextKey { link, first, at } => {
                    linked(link).is_some_and(|own| range(first, own.width as usize)) && place(at)
                }
                I::Run { program, first, at } => {
                    let called = whole.called.get(*program as usize);
                    called.is_some_and(|called| range(first, called.arguments as usize))
                        && place(at)
                }
                I::Raise { message, undoes: _ } => register(message),
                I::Row => std::ptr::eq(self, whole),
                I::Leave => !std::ptr::eq(self, whole),
                I::Counted | I::Return | I::Halt => true,
            };
            if !right {
                return wrong(at);
            }
        }
        if let Some(later) = self
            .later
            .iter()
            .find(|of| of.link as usize >= self.links.len())
        {
            return wrong(later.link as usize);
        }
        let ends = matches!(
            self.code.last(),
            Some(Instruction::Halt | Instruction::Return | Instruction::Jump { .. })
        );
        let own = range(&0, self.arguments as usize)
            && self.trigger.is_none_or(|own| own < whole.triggers)
            && range(&self.first, self.columns.len());
        if ends && own {
            Ok(())
        } else {
            wrong(self.code.len())
        }
    }
}

pub(crate) fn calculates(operator: Binary) -> bool {
    use Binary as B;
    matches!(
        operator,
        B::BitAnd
            | B::BitOr
            | B::ShiftLeft
            | B::ShiftRight
            | B::Add
            | B::Subtract
            | B::Multiply
            | B::Divide
            | B::Remainder
            | B::Concat
    )
}

pub(crate) fn compares(operator: Binary) -> bool {
    use Binary as B;
    matches!(
        operator,
        B::Equal
            | B::NotEqual
            | B::Is
            | B::IsNot
            | B::Less
            | B::LessEqual
            | B::Greater
            | B::GreaterEqual
    )
}

impl Instruction {
    /// Where it can jump.
    pub(crate) fn target(&mut self) -> Option<&mut Place> {
        use Instruction as I;
        match self {
            I::Jump { at }
            | I::Enter { at }
            | I::JumpIfNull { at, .. }
            | I::JumpUnless { at, .. }
            | I::JumpIf { at, .. }
            | I::Decide { at, .. }
            | I::Skip { at, .. }
            | I::Count { at, .. }
            | I::First { at, .. }
            | I::Next { at, .. }
            | I::SeekRow { at, .. }
            | I::PastRow { at, .. }
            | I::Seek { at, .. }
            | I::Past { at, .. }
            | I::RowEdge { at, .. }
            | I::Item { at, .. }
            | I::SortNext { at, .. }
            | I::Seen { at, .. }
            | I::Repeats { at, .. }
            | I::Collect { at, .. }
            | I::SetSeek { at, .. }
            | I::SameGroup { at, .. }
            | I::UnlessKept { at, .. }
            | I::NextGroup { at, .. }
            | I::WindowNext { at, .. }
            | I::SetNext { at, .. }
            | I::SetItem { at, .. }
            | I::Fetch { at, .. }
            | I::IfMarked { at, .. }
            | I::IfNullRow { at, .. }
            | I::Start { at, .. }
            | I::RowTaken { at, .. }
            | I::EntryTaken { at, .. }
            | I::Locate { at, .. }
            | I::NextKey { at, .. }
            | I::Run { at, .. }
            | I::LocateKey { at, .. } => Some(at),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::Lister;

    const ORDER: KeyOrder = KeyOrder {
        collation: Collation::Binary,
        descending: false,
    };

    fn program(code: &[Instruction]) -> Program {
        Program {
            code: code.to_vec(),
            constants: vec![OwnedValue::Null],
            lists: vec![vec![0, 1], vec![2]],
            keys: vec![vec![(1, ORDER)], vec![(2, ORDER)]],
            sorters: vec![Sorting {
                by: Vec::new(),
                width: 2,
            }],
            sets: vec![SetOf {
                orders: [SortOrder::plain(Collation::Binary); 2].into(),
                width: 2,
            }],
            stores: vec![2],
            listings: vec![Arc::new(Listing::empty(
                Lister::named("collation_list").unwrap(),
            ))],
            comparisons: vec![vec![crate::value::PLAIN; 2]],
            windowings: Vec::new(),
            groupings: vec![Grouping {
                keys: [SortOrder::plain(Collation::Binary)].into(),
                aggregates: Vec::new(),
                kept: 2,
            }],
            failures: vec![Constraint {
                kind: crate::error::ConstraintKind::Check,
                table: "t".into(),
                columns: Vec::new(),
                name: None,
                undoes: crate::error::Undoes::Statement,
            }],
            shapes: vec![Shape {
                table: "t".into(),
                strict: false,
                columns: vec![None, None],
            }],
            records: vec![vec![Part::Null, Part::Real(1)], vec![Part::Register(2)]],
            places: vec![vec![0, 1]],
            later: Vec::new(),
            links: vec![SetOf {
                orders: [SortOrder::plain(Collation::Binary); 2].into(),
                width: 2,
            }],
            sequences: 1,
            called: vec![called()],
            triggers: 1,
            writes: true,
            plan: Vec::new(),
            registers: 2,
            cursors: 1,
            first: 1,
            columns: vec!["a".into()],
            ..Program::default()
        }
    }

    /// A trigger that expects two values.
    fn called() -> Program {
        Program {
            code: vec![Instruction::Halt],
            registers: 2,
            arguments: 2,
            trigger: Some(0),
            ..Program::default()
        }
    }

    #[test]
    fn a_program_uses_only_what_it_has() {
        use Instruction as I;
        let right = [
            I::Constant { constant: 0, to: 1 },
            I::Clear { list: 0 },
            I::Call {
                function: Builtin::Glob,
                first: 0,
                count: 2,
                collation: Collation::Binary,
                fixed: Fixed::No,
                to: 0,
            },
            I::Column {
                cursor: 0,
                place: 9,
                missing: 0,
                to: 1,
            },
            I::First {
                cursor: 0,
                back: false,
                at: 5,
            },
            I::Seek {
                cursor: 0,
                back: false,
                key: 0,
                after: true,
                at: 5,
            },
            I::Gather {
                first: 0,
                count: 2,
                order: ORDER,
            },
        ];
        for instruction in right {
            program(&[I::Row, I::Row, I::Row, I::Row, instruction, I::Halt])
                .verify()
                .unwrap();
        }
        let wrong = [
            I::Constant { constant: 1, to: 1 },
            I::Constant { constant: 0, to: 2 },
            I::Copy { from: 2, to: 0 },
            I::Calculate {
                operator: Binary::Equal,
                left: 0,
                right: 0,
                to: 0,
            },
            I::Compare {
                operator: Binary::Add,
                how: crate::value::PLAIN,
                left: 0,
                right: 0,
                to: 0,
            },
            I::Call {
                function: Builtin::Glob,
                first: 1,
                count: 2,
                collation: Collation::Binary,
                fixed: Fixed::No,
                to: 0,
            },
            I::Call {
                function: Builtin::Glob,
                first: 0,
                count: 1,
                collation: Collation::Binary,
                fixed: Fixed::No,
                to: 0,
            },
            I::Call {
                function: Builtin::TypeOf,
                first: u32::MAX,
                count: 1,
                collation: Collation::Binary,
                fixed: Fixed::No,
                to: 0,
            },
            I::Jump { at: 2 },
            I::Sort {
                sorter: 0,
                limit: Some(0),
                offset: Some(2),
            },
            I::SortEnd { sorter: 1 },
            I::SortAdd {
                sorter: 0,
                first: 1,
            },
            I::SortNext {
                sorter: 0,
                first: 0,
                at: 2,
            },
            I::Seen {
                set: 0,
                first: 1,
                at: 0,
            },
            I::Seen {
                set: 1,
                first: 0,
                at: 0,
            },
            I::Repeats {
                set: 0,
                first: 1,
                at: 0,
            },
            I::Collect {
                set: 0,
                first: 0,
                at: 99,
            },
            I::SetSeek {
                set: 0,
                first: 0,
                keys: 2,
                at: 0,
            },
            I::CountRows { cursor: 1, to: 0 },
            I::CountRows { cursor: 0, to: 2 },
            I::SameGroup {
                grouping: 0,
                first: 2,
                at: 0,
            },
            I::SameGroup {
                grouping: 0,
                first: 0,
                at: 99,
            },
            I::Group {
                first: 2,
                grouping: 0,
            },
            I::Step {
                grouping: 0,
                aggregate: 0,
                first: 0,
            },
            I::UnlessKept { grouping: 1, at: 0 },
            I::Forget { set: 1 },
            I::ForgetGroups { grouping: 1 },
            I::ForgetWindows { windowing: 0 },
            I::WindowEnd { windowing: 0 },
            I::WindowAdd {
                windowing: 0,
                first: 0,
            },
            I::WindowNext {
                windowing: 0,
                first: 0,
                at: 0,
            },
            I::SetAdd { set: 0, first: 1 },
            I::SetRemove { set: 1, first: 0 },
            I::SetMove {
                from: 1,
                set: 0,
                first: 0,
            },
            I::SetMove {
                from: 0,
                set: 0,
                first: 1,
            },
            I::SetNext {
                set: 0,
                first: 0,
                at: 2,
            },
            I::SetItem {
                set: 0,
                last: 0,
                to: 0,
                at: 0,
            },
            I::Member {
                set: 0,
                first: 0,
                to: 2,
            },
            I::CompareRows {
                operator: Binary::Equal,
                how: 0,
                left: 0,
                right: 1,
                to: 0,
            },
            I::List {
                listing: 1,
                name: None,
                store: 0,
            },
            I::List {
                listing: 0,
                name: None,
                store: 1,
            },
            I::List {
                listing: 0,
                name: Some(2),
                store: 0,
            },
            // The store has not the width of its rows.
            I::Json {
                json: 0,
                path: None,
                deep: false,
                store: 0,
            },
            I::Drop { store: 1 },
            I::Unmark { store: 1 },
            I::Put { store: 0, first: 1 },
            I::Fetch {
                store: 0,
                place: 2,
                first: 0,
                at: 0,
            },
            I::Mark { store: 0, place: 2 },
            I::IfMarked {
                store: 1,
                place: 0,
                at: 0,
            },
            I::NullRow { cursor: 1 },
            I::IfNullRow { cursor: 0, at: 2 },
            I::Start { routine: 0, at: 2 },
            I::Swap { routine: 2 },
            I::Keep {
                grouping: 0,
                first: 1,
            },
            I::NextGroup {
                grouping: 0,
                first: 1,
                at: 0,
            },
            I::Count { value: 2, at: 0 },
            I::Clear { list: 1 },
            I::Clear { list: 2 },
            I::Open {
                cursor: 1,
                root: PageNumber::MIN,
                keyed: false,
            },
            I::Next {
                cursor: 1,
                back: false,
                at: 0,
            },
            I::SeekRow {
                cursor: 0,
                back: false,
                value: 2,
                at: 0,
            },
            I::PastRow {
                cursor: 0,
                back: false,
                value: 0,
                at: 2,
            },
            I::FindRow {
                cursor: 1,
                value: 0,
                later: true,
            },
            I::Seek {
                cursor: 0,
                back: false,
                key: 0,
                after: false,
                at: 2,
            },
            // A key with a register that is not there, and no key.
            I::Past {
                cursor: 0,
                back: false,
                key: 1,
                equal: false,
                at: 0,
            },
            I::Find {
                cursor: 0,
                key: 2,
                later: true,
            },
            I::Adapt {
                value: 2,
                affinity: Affinity::Text,
            },
            I::RowEdge {
                value: 0,
                high: false,
                exclusive: false,
                at: 2,
            },
            I::Gather {
                first: 1,
                count: 2,
                order: ORDER,
            },
            I::Item {
                first: 0,
                count: 1,
                given: 0,
                to: 2,
                at: 0,
            },
            I::Next {
                cursor: 0,
                back: false,
                at: 2,
            },
            I::Column {
                cursor: 0,
                place: 0,
                missing: 1,
                to: 0,
            },
        ];
        for instruction in wrong {
            let error = program(&[instruction, I::Halt]).verify().unwrap_err();
            assert!(
                matches!(error.kind, ErrorKind::Internal(_)),
                "{instruction:?}"
            );
        }
        // What the programs of a statement share, and how they call each other.
        let shared = [
            I::NoteKey { link: 1, first: 0 },
            I::NoteKey { link: 0, first: 1 },
            I::NextKey {
                link: 1,
                first: 0,
                at: 0,
            },
            I::NextKey {
                link: 0,
                first: 1,
                at: 0,
            },
            I::NextKey {
                link: 0,
                first: 0,
                at: 2,
            },
            I::SequenceUsed { sequence: 1, by: 0 },
            I::SequenceUsed { sequence: 0, by: 2 },
            I::NewRow {
                root: PageNumber::MIN,
                sequence: Some(1),
                to: 0,
            },
            I::SequenceRead {
                root: PageNumber::MIN,
                table: 0,
                sequence: 1,
            },
            I::SequenceWrite {
                root: PageNumber::MIN,
                table: 1,
                sequence: 0,
            },
            I::Run {
                program: 1,
                first: 0,
                at: 0,
            },
            I::Run {
                program: 0,
                first: 1,
                at: 0,
            },
            I::Run {
                program: 0,
                first: 0,
                at: 2,
            },
            I::Raise {
                message: 2,
                undoes: Undoes::Statement,
            },
        ];
        let calls = |code: &[I]| Program {
            called: vec![Program {
                code: code.to_vec(),
                constants: vec![OwnedValue::Null],
                ..called()
            }],
            ..program(&[I::Halt])
        };
        for instruction in shared {
            let code = [instruction, I::Halt];
            program(&code).verify().unwrap_err();
            calls(&code).verify().unwrap_err();
        }
        // Only a trigger lets a row alone, and only the statement gives rows.
        program(&[I::Leave, I::Halt]).verify().unwrap_err();
        calls(&[I::Leave, I::Halt]).verify().unwrap();
        calls(&[I::Row, I::Halt]).verify().unwrap_err();
        for own in [
            Program {
                registers: 1,
                ..called()
            },
            Program {
                trigger: Some(1),
                ..called()
            },
        ] {
            let program = Program {
                called: vec![own],
                ..program(&[I::Halt])
            };
            program.verify().unwrap_err();
        }
        // The end is never run past, and the result is there.
        program(&[]).verify().unwrap_err();
        program(&[I::Halt, I::Row]).verify().unwrap_err();
        let wide = Program {
            first: 2,
            ..program(&[I::Halt])
        };
        wide.verify().unwrap_err();
    }
}
