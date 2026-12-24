//! The syntax tree.
//!
//! A node that can hold others of its kind is in an array of the [`Tree`], and
//! named by its number there. So a tree of any depth is built, walked and freed
//! without recursion.

use std::ops::Range;

/// A name, without its quotes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    /// The name itself.
    pub text: Box<str>,
    /// How it was quoted.
    pub quote: Quote,
    /// The bytes of the text it takes, quotes included.
    pub at: Range<u32>,
}

/// How a name was quoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quote {
    /// Not at all.
    None,
    /// As `"name"`. In old schemas this may also be a string.
    Double,
    /// As `[name]` or with backquotes.
    Other,
    /// As `'name'`, which SQLite takes for a name where no string can be.
    Single,
}

/// A name with the schema it is in, if that was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectName {
    /// `main` or `temp`.
    pub schema: Option<Name>,
    /// The table, index, view, trigger or pragma.
    pub name: Name,
}

macro_rules! ids {
    ($($(#[$doc:meta])* $id:ident $array:ident $get:ident $node:ty,)*) => {
        $(
            $(#[$doc])*
            #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $id(pub(crate) u32);
        )*

        impl Tree {
            $(
                /// The node of that number.
                ///
                /// # Panics
                ///
                /// If the number is of another, larger tree.
                // Numbers come from the parser only, never from its input.
                #[allow(clippy::indexing_slicing)]
                #[must_use]
                pub fn $get(&self, id: $id) -> &$node {
                    &self.$array[id.0 as usize]
                }
            )*
        }
    };
}

ids! {
    /// The number of an [`Expr`] in its [`Tree`].
    ExprId exprs expr Expr,
    /// The number of a [`Select`] in its [`Tree`].
    SelectId selects select Select,
    /// The number of what follows a `FROM`, in its [`Tree`].
    FromId froms from Vec<Source>,
}

/// The expressions and queries of one statement.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tree {
    pub(crate) exprs: Vec<Expr>,
    /// Where each expression starts in the text.
    pub(crate) starts: Vec<u32>,
    pub(crate) selects: Vec<Select>,
    pub(crate) froms: Vec<Vec<Source>>,
    pub(crate) parameters: Vec<Option<Box<str>>>,
}

impl Tree {
    /// Where an expression starts in the text, for messages.
    #[must_use]
    pub fn start(&self, id: ExprId) -> usize {
        self.starts.get(id.0 as usize).map_or(0, |at| *at as usize)
    }

    /// The parameters, from number 1 on, each with its name as written. One like
    /// `?` has none, nor has a number that was skipped.
    #[must_use]
    pub fn parameters(&self) -> &[Option<Box<str>>] {
        &self.parameters
    }
}

/// A node directly below another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Child {
    /// An expression.
    Expr(ExprId),
    /// A query.
    Select(SelectId),
    /// Tables in brackets, or those of a query.
    From(FromId),
}

/// A value written out.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// `NULL`
    Null,
    /// A whole number of 64 bits, decimal or hexadecimal.
    Integer(i64),
    /// Any other number. May be infinite.
    Real(f64),
    /// `'text'`
    Text(Box<str>),
    /// `x'00ff'`
    Blob(Box<[u8]>),
}

/// What `CURRENT_…` stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Now {
    /// `CURRENT_DATE`
    Date,
    /// `CURRENT_TIME`
    Time,
    /// `CURRENT_TIMESTAMP`
    Timestamp,
}

/// An operator before its operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Unary {
    Not,
    BitNot,
    Minus,
    Plus,
}

/// An operator between two operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Binary {
    Or,
    And,
    Equal,
    NotEqual,
    /// `IS`, and `IS NOT DISTINCT FROM`.
    Is,
    /// `IS NOT`, and `IS DISTINCT FROM`.
    IsNot,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    BitAnd,
    BitOr,
    ShiftLeft,
    ShiftRight,
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Concat,
    /// `->`
    Arrow,
    /// `->>`
    LongArrow,
}

/// An operator that calls the function of its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Matching {
    Like,
    Glob,
    Regexp,
    Match,
}

/// What a constraint or statement does about a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Conflict {
    Rollback,
    Abort,
    Fail,
    Ignore,
    Replace,
}

/// An expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A value written out.
    Literal(Literal),
    /// `CURRENT_DATE` and the like.
    Now(Now),
    /// A column. Perhaps `TRUE`, `FALSE` or `rowid`, which are ordinary names.
    #[allow(missing_docs)]
    Column {
        schema: Option<Name>,
        table: Option<Name>,
        column: Name,
    },
    /// A parameter, by its number from 1 on.
    Parameter(u32),
    /// `NOT a`
    Unary(Unary, ExprId),
    /// `a + b`
    Binary(Binary, ExprId, ExprId),
    /// `a COLLATE name`
    Collate(ExprId, Name),
    /// `a [NOT] LIKE b [ESCAPE c]`
    #[allow(missing_docs)]
    Matching {
        operator: Matching,
        negated: bool,
        value: ExprId,
        pattern: ExprId,
        escape: Option<ExprId>,
    },
    /// `a IS NULL` as `a ISNULL`, and `a NOT NULL`.
    #[allow(missing_docs)]
    IsNull { value: ExprId, negated: bool },
    /// `a [NOT] BETWEEN b AND c`
    #[allow(missing_docs)]
    Between {
        negated: bool,
        value: ExprId,
        low: ExprId,
        high: ExprId,
    },
    /// `a [NOT] IN (…)`
    #[allow(missing_docs)]
    In {
        negated: bool,
        value: ExprId,
        among: Among,
    },
    /// `EXISTS (SELECT …)`
    Exists(SelectId),
    /// `(SELECT …)`
    Subquery(SelectId),
    /// `(a, b)`
    Row(Vec<ExprId>),
    /// `CASE a WHEN b THEN c ELSE d END`
    #[allow(missing_docs)]
    Case {
        value: Option<ExprId>,
        branches: Vec<(ExprId, ExprId)>,
        otherwise: Option<ExprId>,
    },
    /// `CAST(a AS type)`
    Cast(ExprId, TypeName),
    /// `name(…)`
    Call(Box<Call>),
    /// `RAISE(…)`, where [`Conflict::Ignore`] has no message.
    Raise(Conflict, Option<ExprId>),
}

/// What `IN` looks in.
#[derive(Debug, Clone, PartialEq)]
pub enum Among {
    /// `(a, b)`. May be empty.
    List(Vec<ExprId>),
    /// `(SELECT …)`
    Select(SelectId),
    /// A table, or with arguments a table function.
    Table(ObjectName, Option<Vec<ExprId>>),
}

/// The name of a type, as written, or empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeName(pub Box<str>);

/// A call of a function.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// Its name.
    pub name: Name,
    /// Whether `DISTINCT` stands before the arguments.
    pub distinct: bool,
    /// The arguments. `None` for `*`.
    pub arguments: Option<Vec<ExprId>>,
    /// `ORDER BY` after the arguments.
    pub order_by: Vec<Ordering>,
    /// `FILTER (WHERE …)`
    pub filter: Option<ExprId>,
    /// `OVER …`
    pub over: Option<Over>,
}

/// The window of a function.
#[derive(Debug, Clone, PartialEq)]
pub enum Over {
    /// One that the `WINDOW` clause names.
    Named(Name),
    /// One written out.
    Window(Window),
}

/// A window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Window {
    /// The window it adds to.
    pub base: Option<Name>,
    /// `PARTITION BY`
    pub partition_by: Vec<ExprId>,
    /// `ORDER BY`
    pub order_by: Vec<Ordering>,
    /// The frame, if one was given.
    pub frame: Option<Frame>,
}

/// Which rows around the current one a window function sees.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Frame {
    pub unit: FrameUnit,
    pub start: Bound,
    /// The current row, if none was given.
    pub end: Bound,
    pub exclude: Option<Exclude>,
}

/// What the bounds of a frame count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum FrameUnit {
    Range,
    Rows,
    Groups,
}

/// One end of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// `UNBOUNDED PRECEDING` as a start, `UNBOUNDED FOLLOWING` as an end.
    Unbounded,
    /// `a PRECEDING`
    Preceding(ExprId),
    /// `CURRENT ROW`
    CurrentRow,
    /// `a FOLLOWING`
    Following(ExprId),
}

/// Rows left out of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Exclude {
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

/// One term of an `ORDER BY`, or one part of an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ordering {
    /// What is ordered by.
    pub expr: ExprId,
    /// `DESC` or not. `None` when it does not say.
    pub descending: Option<bool>,
    /// `NULLS FIRST` or `NULLS LAST`.
    pub nulls_first: Option<bool>,
}

/// A query.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// Its common table expressions.
    pub with: Option<With>,
    /// The first of its parts.
    pub first: Core,
    /// The others, each with how it is added to those before.
    pub rest: Vec<(Compound, Core)>,
    /// `ORDER BY`
    pub order_by: Vec<Ordering>,
    /// `LIMIT`
    pub limit: Option<ExprId>,
    /// `OFFSET`
    pub offset: Option<ExprId>,
}

/// How two parts of a query are put together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Compound {
    Union,
    UnionAll,
    Intersect,
    Except,
}

/// One part of a query.
#[derive(Debug, Clone, PartialEq)]
pub enum Core {
    /// `VALUES (…), (…)`
    Values(Vec<Vec<ExprId>>),
    /// `SELECT …`
    Query(Box<Query>),
}

/// `SELECT` up to its `ORDER BY`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Query {
    pub distinct: bool,
    pub columns: Vec<ResultColumn>,
    pub from: Option<FromId>,
    pub filter: Option<ExprId>,
    pub group_by: Vec<ExprId>,
    pub having: Option<ExprId>,
    /// `WINDOW`
    pub windows: Vec<(Name, Window)>,
}

/// One column of a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultColumn {
    /// `*`
    All,
    /// `table.*`
    AllOf(Name),
    /// An expression.
    #[allow(missing_docs)]
    Expr {
        expr: ExprId,
        alias: Option<Name>,
        /// The bytes of its text, which name the column if nothing else does.
        at: Range<u32>,
    },
}

/// `WITH …`
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct With {
    pub recursive: bool,
    pub tables: Vec<CommonTable>,
}

/// One common table expression.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct CommonTable {
    pub name: Name,
    pub columns: Vec<Name>,
    pub materialized: Option<bool>,
    pub select: SelectId,
}

/// One table after `FROM`, and how it is joined to those before it.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Source {
    /// Nothing special for the first.
    pub join: Join,
    pub kind: SourceKind,
    pub alias: Option<Name>,
    pub on: Option<ExprId>,
    /// `USING (…)`
    pub using: Vec<Name>,
}

/// Where the rows come from.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceKind {
    /// A table or view.
    Table(ObjectName, Option<IndexedBy>),
    /// A table function with its arguments.
    Function(ObjectName, Vec<ExprId>),
    /// `(SELECT …)`
    Select(SelectId),
    /// `(a JOIN b)`
    Nested(FromId),
}

/// Which index to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexedBy {
    /// `INDEXED BY name`
    Index(Name),
    /// `NOT INDEXED`
    None,
}

/// How a table is joined to those before it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Join {
    pub natural: bool,
    /// Keep rows of the left side that match nothing.
    pub left: bool,
    /// Keep rows of the right side that match nothing.
    pub right: bool,
    /// Written `CROSS`, which keeps the order of the tables.
    pub cross: bool,
}

/// A statement.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
#[non_exhaustive]
pub enum Statement {
    Select(SelectId),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    CreateTable(CreateTable),
    CreateVirtualTable(CreateVirtualTable),
    CreateIndex(CreateIndex),
    CreateView(CreateView),
    CreateTrigger(CreateTrigger),
    Drop {
        kind: ObjectKind,
        if_exists: bool,
        name: ObjectName,
    },
    AlterTable(ObjectName, Alteration),
    Begin(Begin),
    Commit,
    /// To a savepoint, or everything.
    Rollback(Option<Name>),
    Savepoint(Name),
    Release(Name),
    Pragma(ObjectName, Option<PragmaValue>),
    Reindex(Option<ObjectName>),
    Analyze(Option<ObjectName>),
    Vacuum(Option<Name>),
}

/// How a transaction starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Begin {
    Deferred,
    Immediate,
    Exclusive,
}

/// What `DROP` drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum ObjectKind {
    Table,
    Index,
    View,
    Trigger,
}

/// What a pragma is set to, or asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PragmaValue {
    /// A name or string. `ON`, `DELETE` and `DEFAULT` are names here.
    Name(Name),
    /// A number as written, with its sign.
    Number(Box<str>),
}

/// `INSERT`
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Insert {
    pub with: Option<With>,
    /// `INSERT OR …`. `REPLACE` is `INSERT OR REPLACE`.
    pub or: Option<Conflict>,
    pub table: ObjectName,
    pub alias: Option<Name>,
    pub columns: Vec<Name>,
    /// `None` for `DEFAULT VALUES`.
    pub rows: Option<SelectId>,
    pub upserts: Vec<Upsert>,
    pub returning: Vec<ResultColumn>,
}

/// One `ON CONFLICT` clause of an `INSERT`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Upsert {
    /// The columns of a unique index. Empty for any conflict.
    pub target: Vec<Ordering>,
    /// The condition of a partial index.
    pub target_filter: Option<ExprId>,
    /// `None` for `DO NOTHING`.
    pub update: Option<(Vec<Assignment>, Option<ExprId>)>,
}

/// `a = b`, or `(a, b) = c`, after `SET`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Assignment {
    pub columns: Vec<Name>,
    /// Whether the columns were in brackets.
    pub row: bool,
    pub value: ExprId,
}

/// `UPDATE`
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Update {
    pub with: Option<With>,
    pub or: Option<Conflict>,
    pub table: ObjectName,
    pub alias: Option<Name>,
    pub indexed: Option<IndexedBy>,
    pub set: Vec<Assignment>,
    pub from: Option<FromId>,
    pub filter: Option<ExprId>,
    pub returning: Vec<ResultColumn>,
}

/// `DELETE`
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Delete {
    pub with: Option<With>,
    pub table: ObjectName,
    pub alias: Option<Name>,
    pub indexed: Option<IndexedBy>,
    pub filter: Option<ExprId>,
    pub returning: Vec<ResultColumn>,
}

/// `CREATE TABLE`
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct CreateTable {
    pub temporary: bool,
    pub if_not_exists: bool,
    pub name: ObjectName,
    pub body: TableBody,
}

/// What a new table is made from.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum TableBody {
    /// `AS SELECT …`
    Select {
        select: SelectId,
        /// The byte where the query starts.
        at: u32,
    },
    Columns {
        columns: Vec<Column>,
        constraints: Vec<Constraint<TableConstraint>>,
        /// The byte of the bracket after them all.
        close: u32,
        without_rowid: bool,
        strict: bool,
    },
}

/// The definition of a column.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Column {
    pub name: Name,
    pub type_name: TypeName,
    /// The byte after its name and type, where the constraints start.
    pub end: u32,
    pub constraints: Vec<Constraint<ColumnConstraint>>,
    /// The bytes of its text, from its name on.
    pub at: Range<u32>,
    /// The byte where the comma or the bracket after it is.
    pub next: u32,
}

/// A constraint, with its name if it has one.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Constraint<T> {
    pub name: Option<Name>,
    pub rule: T,
    /// The bytes from the end of what is before it to the start of what follows, so
    /// with the space and the comments around it.
    pub at: Range<u32>,
}

/// An expression whose text matters too.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Written {
    pub expr: ExprId,
    /// The bytes of its text, without the brackets around it.
    pub at: Range<u32>,
}

/// A constraint of one column.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum ColumnConstraint {
    /// Only a name, which SQLite allows.
    Nothing,
    PrimaryKey {
        descending: Option<bool>,
        conflict: Option<Conflict>,
        autoincrement: bool,
    },
    NotNull(Option<Conflict>),
    /// `NULL`, which allows what is allowed anyway.
    Null(Option<Conflict>),
    Unique(Option<Conflict>),
    Check(Written),
    Default(Written),
    Collate(Name),
    References(Reference),
    /// `[NOT] DEFERRABLE`, about the foreign key before it.
    Deferrable(Deferrable),
    Generated {
        value: Written,
        /// `STORED` or `VIRTUAL`, or any other name.
        storage: Option<Name>,
    },
}

/// A constraint of a table.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum TableConstraint {
    /// Only a name, which SQLite allows.
    Nothing,
    PrimaryKey {
        columns: Vec<Ordering>,
        autoincrement: bool,
        conflict: Option<Conflict>,
    },
    Unique {
        columns: Vec<Ordering>,
        conflict: Option<Conflict>,
    },
    Check(Written, Option<Conflict>),
    ForeignKey {
        columns: Vec<Name>,
        references: Reference,
        deferrable: Option<Deferrable>,
    },
}

/// `REFERENCES …`
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Reference {
    pub table: Name,
    pub columns: Vec<Name>,
    /// `MATCH name`. SQLite takes any and does nothing about it.
    pub matching: Option<Name>,
    pub on_delete: Option<Action>,
    pub on_update: Option<Action>,
    /// SQLite takes this and does nothing about it.
    pub on_insert: Option<Action>,
}

/// What a foreign key does when the row it refers to goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Action {
    SetNull,
    SetDefault,
    Cascade,
    Restrict,
    NoAction,
}

/// When a foreign key is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Deferrable {
    /// `false` for `NOT DEFERRABLE`.
    pub deferrable: bool,
    /// `INITIALLY DEFERRED` or `INITIALLY IMMEDIATE`.
    pub initially_deferred: Option<bool>,
}

/// `CREATE VIRTUAL TABLE`
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct CreateVirtualTable {
    pub if_not_exists: bool,
    pub name: ObjectName,
    pub module: Name,
    /// The text of each argument. The module gives them their meaning.
    pub arguments: Vec<Box<str>>,
}

/// `CREATE INDEX`
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct CreateIndex {
    pub unique: bool,
    pub if_not_exists: bool,
    pub name: ObjectName,
    pub table: Name,
    pub columns: Vec<Ordering>,
    pub filter: Option<ExprId>,
}

/// `CREATE VIEW`
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct CreateView {
    pub temporary: bool,
    pub if_not_exists: bool,
    pub name: ObjectName,
    pub columns: Vec<Name>,
    pub select: SelectId,
}

/// `CREATE TRIGGER`
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct CreateTrigger {
    pub temporary: bool,
    pub if_not_exists: bool,
    pub name: ObjectName,
    pub time: Option<TriggerTime>,
    pub event: TriggerEvent,
    pub table: ObjectName,
    pub for_each_row: bool,
    pub when: Option<ExprId>,
    pub steps: Vec<TriggerStep>,
}

/// When a trigger runs. `BEFORE`, if it does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum TriggerTime {
    Before,
    After,
    InsteadOf,
}

/// What sets off a trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum TriggerEvent {
    Insert,
    Delete,
    /// Of some columns, or if empty of any.
    Update(Vec<Name>),
}

/// One statement of a trigger.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum TriggerStep {
    Select(SelectId),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
}

/// What `ALTER TABLE` changes.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum Alteration {
    RenameTo(Name),
    RenameColumn {
        from: Name,
        to: Name,
    },
    AddColumn(Column),
    DropColumn(Name),
    DropConstraint(Name),
    DropNotNull(Name),
    SetNotNull(Name, Option<Conflict>),
    AddCheck {
        name: Option<Name>,
        check: Written,
        conflict: Option<Conflict>,
    },
}

fn orderings(terms: &[Ordering], visit: &mut impl FnMut(Child)) {
    for term in terms {
        visit(Child::Expr(term.expr));
    }
}

impl Window {
    /// Calls `visit` with each node directly below.
    pub fn children(&self, visit: &mut impl FnMut(Child)) {
        for expr in &self.partition_by {
            visit(Child::Expr(*expr));
        }
        orderings(&self.order_by, visit);
        if let Some(frame) = &self.frame {
            for bound in [frame.start, frame.end] {
                if let Bound::Preceding(expr) | Bound::Following(expr) = bound {
                    visit(Child::Expr(expr));
                }
            }
        }
    }
}

impl With {
    /// Calls `visit` with each node directly below.
    pub fn children(&self, visit: &mut impl FnMut(Child)) {
        for table in &self.tables {
            visit(Child::Select(table.select));
        }
    }
}

impl Expr {
    /// Calls `visit` with each node directly below, in the order written.
    pub fn children(&self, visit: &mut impl FnMut(Child)) {
        let mut each = |exprs: &[ExprId]| {
            for expr in exprs {
                visit(Child::Expr(*expr));
            }
        };
        match self {
            Self::Literal(_) | Self::Now(_) | Self::Column { .. } | Self::Parameter(_) => {}
            Self::Unary(_, value)
            | Self::Collate(value, _)
            | Self::IsNull { value, .. }
            | Self::Cast(value, _) => each(&[*value]),
            Self::Binary(_, left, right) => each(&[*left, *right]),
            Self::Matching {
                value,
                pattern,
                escape,
                ..
            } => {
                each(&[*value, *pattern]);
                each(escape.as_slice());
            }
            Self::Between {
                value, low, high, ..
            } => each(&[*value, *low, *high]),
            Self::In { value, among, .. } => {
                each(&[*value]);
                match among {
                    Among::List(list) | Among::Table(_, Some(list)) => each(list),
                    Among::Table(_, None) => {}
                    Among::Select(select) => visit(Child::Select(*select)),
                }
            }
            Self::Exists(select) | Self::Subquery(select) => visit(Child::Select(*select)),
            Self::Row(values) => each(values),
            Self::Case {
                value,
                branches,
                otherwise,
            } => {
                each(value.as_slice());
                for (when, then) in branches {
                    each(&[*when, *then]);
                }
                each(otherwise.as_slice());
            }
            Self::Call(call) => {
                each(call.arguments.as_deref().unwrap_or_default());
                orderings(&call.order_by, visit);
                if let Some(filter) = call.filter {
                    visit(Child::Expr(filter));
                }
                if let Some(Over::Window(window)) = &call.over {
                    window.children(visit);
                }
            }
            Self::Raise(_, message) => each(message.as_slice()),
        }
    }
}

impl Core {
    /// Calls `visit` with each node directly below, in the order written.
    pub fn children(&self, visit: &mut impl FnMut(Child)) {
        match self {
            Self::Values(rows) => {
                for expr in rows.iter().flatten() {
                    visit(Child::Expr(*expr));
                }
            }
            Self::Query(query) => {
                for column in &query.columns {
                    if let ResultColumn::Expr { expr, .. } = column {
                        visit(Child::Expr(*expr));
                    }
                }
                if let Some(from) = query.from {
                    visit(Child::From(from));
                }
                for expr in query.filter.iter().chain(&query.group_by) {
                    visit(Child::Expr(*expr));
                }
                if let Some(having) = query.having {
                    visit(Child::Expr(having));
                }
                for (_, window) in &query.windows {
                    window.children(visit);
                }
            }
        }
    }
}

impl Select {
    /// Calls `visit` with each node directly below, in the order written.
    pub fn children(&self, visit: &mut impl FnMut(Child)) {
        if let Some(with) = &self.with {
            with.children(visit);
        }
        self.first.children(visit);
        for (_, core) in &self.rest {
            core.children(visit);
        }
        orderings(&self.order_by, visit);
        for expr in self.limit.iter().chain(&self.offset) {
            visit(Child::Expr(*expr));
        }
    }
}

impl Source {
    /// Calls `visit` with each node directly below, in the order written.
    pub fn children(&self, visit: &mut impl FnMut(Child)) {
        match &self.kind {
            SourceKind::Table(..) => {}
            SourceKind::Function(_, arguments) => {
                for expr in arguments {
                    visit(Child::Expr(*expr));
                }
            }
            SourceKind::Select(select) => visit(Child::Select(*select)),
            SourceKind::Nested(from) => visit(Child::From(*from)),
        }
        if let Some(on) = self.on {
            visit(Child::Expr(on));
        }
    }
}
