//! Writes a tree as SQL.
//!
//! What waits to be written is kept in a `Vec`, so this does not recurse either.

use crate::parser::{Explain, Parsed};
use crate::tree::*;

/// The statement as SQL that means the same. Every operator is in brackets, so
/// nothing depends on which binds more tightly. Comments and the names that
/// columns of a result get from their text are lost.
#[must_use]
pub fn print(parsed: &Parsed) -> String {
    let mut first = Line::default();
    match parsed.explain {
        Some(Explain::Program) => first.word("EXPLAIN"),
        Some(Explain::Plan) => first.word("EXPLAIN QUERY PLAN"),
        None => {}
    }
    first.statement(&parsed.statement);
    let mut waiting = first.0;
    waiting.reverse();
    let mut sql = String::new();
    while let Some(piece) = waiting.pop() {
        let mut line = Line::default();
        match piece {
            Piece::Word(word) => push(&mut sql, word),
            Piece::Text(text) => push(&mut sql, &text),
            Piece::Expr(id) => line.expr_node(parsed.tree.expr(id)),
            Piece::Select(id) => line.select_node(parsed.tree.select(id)),
            Piece::From(id) => line.source_list(parsed.tree.from(id)),
            Piece::Parameter(number) => {
                let name = usize::try_from(number)
                    .ok()
                    .and_then(|number| parsed.tree.parameters().get(number.checked_sub(1)?))
                    .and_then(Option::as_deref);
                match name {
                    Some(name) => push(&mut sql, name),
                    None => push(&mut sql, &format!("?{number}")),
                }
            }
        }
        waiting.extend(line.0.into_iter().rev());
    }
    sql
}

fn push(sql: &mut String, word: &str) {
    if !sql.is_empty() {
        sql.push(' ');
    }
    sql.push_str(word);
}

enum Piece<'t> {
    Word(&'static str),
    Text(std::borrow::Cow<'t, str>),
    Parameter(u32),
    Expr(ExprId),
    Select(SelectId),
    From(FromId),
}

/// Pieces to be written, in order.
#[derive(Default)]
struct Line<'t>(Vec<Piece<'t>>);

fn quoted(text: &str, quote: &str) -> String {
    format!("{quote}{}{quote}", text.replace(quote, &quote.repeat(2)))
}

fn binary(operator: Binary) -> &'static str {
    match operator {
        Binary::Or => "OR",
        Binary::And => "AND",
        Binary::Equal => "=",
        Binary::NotEqual => "<>",
        Binary::Is => "IS",
        Binary::IsNot => "IS NOT",
        Binary::Less => "<",
        Binary::LessEqual => "<=",
        Binary::Greater => ">",
        Binary::GreaterEqual => ">=",
        Binary::BitAnd => "&",
        Binary::BitOr => "|",
        Binary::ShiftLeft => "<<",
        Binary::ShiftRight => ">>",
        Binary::Add => "+",
        Binary::Subtract => "-",
        Binary::Multiply => "*",
        Binary::Divide => "/",
        Binary::Remainder => "%",
        Binary::Concat => "||",
        Binary::Arrow => "->",
        Binary::LongArrow => "->>",
    }
}

fn conflict(conflict: Conflict) -> &'static str {
    match conflict {
        Conflict::Rollback => "ROLLBACK",
        Conflict::Abort => "ABORT",
        Conflict::Fail => "FAIL",
        Conflict::Ignore => "IGNORE",
        Conflict::Replace => "REPLACE",
    }
}

fn literal(value: &Literal) -> String {
    match value {
        Literal::Null => "NULL".into(),
        Literal::Integer(i64::MIN) => format!("({})", i64::MIN),
        // Only a hexadecimal number is negative by itself.
        Literal::Integer(value) if *value < 0 => format!("{value:#x}"),
        Literal::Integer(value) => value.to_string(),
        Literal::Real(value) if value.is_finite() => format!("{value:?}"),
        Literal::Real(_) => "9e999".into(),
        Literal::Text(text) => quoted(text, "'"),
        Literal::Blob(bytes) => {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("x'{digits}'")
        }
    }
}

impl<'t> Line<'t> {
    fn word(&mut self, word: &'static str) {
        self.0.push(Piece::Word(word));
    }

    fn word_if(&mut self, condition: bool, word: &'static str) {
        if condition {
            self.word(word);
        }
    }

    fn text(&mut self, text: impl Into<std::borrow::Cow<'t, str>>) {
        self.0.push(Piece::Text(text.into()));
    }

    fn expr(&mut self, id: ExprId) {
        self.0.push(Piece::Expr(id));
    }

    /// A keyword and an expression, if there is one.
    fn clause(&mut self, word: &'static str, expr: Option<ExprId>) {
        if let Some(expr) = expr {
            self.word(word);
            self.expr(expr);
        }
    }

    fn bracketed(&mut self, inner: impl FnOnce(&mut Self)) {
        self.word("(");
        inner(self);
        self.word(")");
    }

    fn select(&mut self, id: SelectId) {
        self.0.push(Piece::Select(id));
    }

    fn list<T>(&mut self, items: &'t [T], mut each: impl FnMut(&mut Self, &'t T)) {
        for (index, item) in items.iter().enumerate() {
            self.word_if(index > 0, ",");
            each(self, item);
        }
    }

    fn exprs(&mut self, exprs: &'t [ExprId]) {
        self.list(exprs, |line, expr| line.expr(*expr));
    }

    fn name(&mut self, name: &'t Name) {
        match name.quote {
            Quote::None => self.text(&*name.text),
            Quote::Double => self.text(quoted(&name.text, "\"")),
            Quote::Other => self.text(quoted(&name.text, "`")),
            Quote::Single => self.text(quoted(&name.text, "'")),
        }
    }

    fn names(&mut self, names: &'t [Name]) {
        if !names.is_empty() {
            self.bracketed(|line| line.list(names, Self::name));
        }
    }

    fn object(&mut self, name: &'t ObjectName) {
        if let Some(schema) = &name.schema {
            self.name(schema);
            self.word(".");
        }
        self.name(&name.name);
    }

    fn alias(&mut self, alias: Option<&'t Name>) {
        if let Some(alias) = alias {
            self.word("AS");
            self.name(alias);
        }
    }

    fn orderings(&mut self, terms: &'t [Ordering]) {
        self.list(terms, |line, term| {
            line.expr(term.expr);
            line.descending(term.descending);
            match term.nulls_first {
                Some(true) => line.word("NULLS FIRST"),
                Some(false) => line.word("NULLS LAST"),
                None => {}
            }
        });
    }

    fn descending(&mut self, descending: Option<bool>) {
        match descending {
            Some(true) => self.word("DESC"),
            Some(false) => self.word("ASC"),
            None => {}
        }
    }

    fn order_by(&mut self, terms: &'t [Ordering]) {
        if !terms.is_empty() {
            self.word("ORDER BY");
            self.orderings(terms);
        }
    }

    fn expr_node(&mut self, expr: &'t Expr) {
        match expr {
            Expr::Literal(value) => self.text(literal(value)),
            Expr::Now(Now::Date) => self.word("CURRENT_DATE"),
            Expr::Now(Now::Time) => self.word("CURRENT_TIME"),
            Expr::Now(Now::Timestamp) => self.word("CURRENT_TIMESTAMP"),
            Expr::Column {
                schema,
                table,
                column,
            } => {
                let mut before = false;
                for name in schema.iter().chain(table).chain([column]) {
                    self.word_if(before, ".");
                    if !before && name.text.eq_ignore_ascii_case("with") {
                        // After a bracket it would start a query.
                        self.text(quoted(&name.text, "`"));
                    } else {
                        self.name(name);
                    }
                    before = true;
                }
            }
            Expr::Parameter(number) => self.0.push(Piece::Parameter(*number)),
            Expr::Subquery(select) => self.bracketed(|line| line.select(*select)),
            Expr::Row(values) => self.bracketed(|line| line.exprs(values)),
            Expr::Cast(value, type_name) => {
                self.word("CAST");
                self.bracketed(|line| {
                    line.expr(*value);
                    line.word("AS");
                    line.text(&*type_name.0);
                });
            }
            Expr::Call(call) => self.call(call),
            Expr::Raise(what, message) => {
                self.word("RAISE");
                self.bracketed(|line| {
                    line.word(conflict(*what));
                    line.clause(",", *message);
                });
            }
            _ => self.bracketed(|line| line.operator(expr)),
        }
    }

    fn operator(&mut self, expr: &'t Expr) {
        match expr {
            Expr::Unary(operator, value) => {
                self.word(match operator {
                    Unary::Not => "NOT",
                    Unary::BitNot => "~",
                    Unary::Minus => "-",
                    Unary::Plus => "+",
                });
                self.expr(*value);
            }
            Expr::Binary(operator, left, right) => {
                self.expr(*left);
                self.word(binary(*operator));
                self.expr(*right);
            }
            Expr::Collate(value, name) => {
                self.expr(*value);
                self.word("COLLATE");
                self.name(name);
            }
            Expr::Matching {
                operator,
                negated,
                value,
                pattern,
                escape,
            } => {
                self.expr(*value);
                self.word_if(*negated, "NOT");
                self.word(match operator {
                    Matching::Like => "LIKE",
                    Matching::Glob => "GLOB",
                    Matching::Regexp => "REGEXP",
                    Matching::Match => "MATCH",
                });
                self.expr(*pattern);
                self.clause("ESCAPE", *escape);
            }
            Expr::IsNull { value, negated } => {
                self.expr(*value);
                self.word(if *negated { "NOTNULL" } else { "ISNULL" });
            }
            Expr::Between {
                negated,
                value,
                low,
                high,
            } => {
                self.expr(*value);
                self.word_if(*negated, "NOT");
                self.word("BETWEEN");
                self.expr(*low);
                self.word("AND");
                self.expr(*high);
            }
            Expr::In {
                negated,
                value,
                among,
            } => {
                self.expr(*value);
                self.word_if(*negated, "NOT");
                self.word("IN");
                match among {
                    Among::List(list) => self.bracketed(|line| line.exprs(list)),
                    Among::Select(select) => self.bracketed(|line| line.select(*select)),
                    Among::Table(table, arguments) => {
                        self.object(table);
                        if let Some(arguments) = arguments {
                            self.bracketed(|line| line.exprs(arguments));
                        }
                    }
                }
            }
            Expr::Exists(select) => {
                self.word("EXISTS");
                self.bracketed(|line| line.select(*select));
            }
            Expr::Case {
                value,
                branches,
                otherwise,
            } => {
                self.clause("CASE", *value);
                self.word_if(value.is_none(), "CASE");
                for (when, then) in branches {
                    self.clause("WHEN", Some(*when));
                    self.clause("THEN", Some(*then));
                }
                self.clause("ELSE", *otherwise);
                self.word("END");
            }
            // Written without brackets around them.
            Expr::Literal(_)
            | Expr::Now(_)
            | Expr::Column { .. }
            | Expr::Parameter(_)
            | Expr::Subquery(_)
            | Expr::Row(_)
            | Expr::Cast(..)
            | Expr::Call(_)
            | Expr::Raise(..) => {}
        }
    }

    fn call(&mut self, call: &'t Call) {
        self.name(&call.name);
        self.bracketed(|line| {
            line.word_if(call.distinct, "DISTINCT");
            match &call.arguments {
                Some(arguments) => line.exprs(arguments),
                None => line.word("*"),
            }
            line.order_by(&call.order_by);
        });
        if let Some(filter) = call.filter {
            self.word("FILTER");
            self.bracketed(|line| line.clause("WHERE", Some(filter)));
        }
        match &call.over {
            Some(Over::Named(name)) => {
                self.word("OVER");
                self.name(name);
            }
            Some(Over::Window(window)) => {
                self.word("OVER");
                self.window(window);
            }
            None => {}
        }
    }

    fn window(&mut self, window: &'t Window) {
        self.bracketed(|line| {
            if let Some(base) = &window.base {
                line.name(base);
            }
            if !window.partition_by.is_empty() {
                line.word("PARTITION BY");
                line.exprs(&window.partition_by);
            }
            line.order_by(&window.order_by);
            if let Some(frame) = &window.frame {
                line.word(match frame.unit {
                    FrameUnit::Range => "RANGE",
                    FrameUnit::Rows => "ROWS",
                    FrameUnit::Groups => "GROUPS",
                });
                line.word("BETWEEN");
                line.bound(frame.start, "UNBOUNDED PRECEDING");
                line.word("AND");
                line.bound(frame.end, "UNBOUNDED FOLLOWING");
                line.word(match frame.exclude {
                    Some(Exclude::NoOthers) => "EXCLUDE NO OTHERS",
                    Some(Exclude::CurrentRow) => "EXCLUDE CURRENT ROW",
                    Some(Exclude::Group) => "EXCLUDE GROUP",
                    Some(Exclude::Ties) => "EXCLUDE TIES",
                    None => return,
                });
            }
        });
    }

    fn bound(&mut self, bound: Bound, unbounded: &'static str) {
        match bound {
            Bound::Unbounded => self.word(unbounded),
            Bound::CurrentRow => self.word("CURRENT ROW"),
            Bound::Preceding(offset) => {
                self.expr(offset);
                self.word("PRECEDING");
            }
            Bound::Following(offset) => {
                self.expr(offset);
                self.word("FOLLOWING");
            }
        }
    }

    fn with(&mut self, with: Option<&'t With>) {
        let Some(with) = with else {
            return;
        };
        self.word("WITH");
        self.word_if(with.recursive, "RECURSIVE");
        self.list(&with.tables, |line, table| {
            line.name(&table.name);
            line.names(&table.columns);
            line.word("AS");
            line.word_if(table.materialized == Some(false), "NOT");
            line.word_if(table.materialized.is_some(), "MATERIALIZED");
            line.bracketed(|line| line.select(table.select));
        });
    }

    fn select_node(&mut self, select: &'t Select) {
        self.with(select.with.as_ref());
        self.core(&select.first);
        for (compound, core) in &select.rest {
            self.word(match compound {
                Compound::Union => "UNION",
                Compound::UnionAll => "UNION ALL",
                Compound::Intersect => "INTERSECT",
                Compound::Except => "EXCEPT",
            });
            self.core(core);
        }
        self.order_by(&select.order_by);
        self.clause("LIMIT", select.limit);
        self.clause("OFFSET", select.offset);
    }

    fn core(&mut self, core: &'t Core) {
        let query = match core {
            Core::Values(rows) => {
                self.word("VALUES");
                self.list(rows, |line, row| line.bracketed(|line| line.exprs(row)));
                return;
            }
            Core::Query(query) => query,
        };
        self.word("SELECT");
        self.word_if(query.distinct, "DISTINCT");
        self.columns(&query.columns);
        self.from(query.from);
        self.clause("WHERE", query.filter);
        if !query.group_by.is_empty() {
            self.word("GROUP BY");
            self.exprs(&query.group_by);
        }
        self.clause("HAVING", query.having);
        if !query.windows.is_empty() {
            self.word("WINDOW");
            self.list(&query.windows, |line, (name, window)| {
                line.name(name);
                line.word("AS");
                line.window(window);
            });
        }
    }

    fn columns(&mut self, columns: &'t [ResultColumn]) {
        self.list(columns, |line, column| match column {
            ResultColumn::All => line.word("*"),
            ResultColumn::AllOf(table) => {
                line.name(table);
                line.word(".");
                line.word("*");
            }
            ResultColumn::Expr { expr, alias, .. } => {
                line.expr(*expr);
                line.alias(alias.as_ref());
            }
        });
    }

    fn from(&mut self, from: Option<FromId>) {
        if let Some(from) = from {
            self.word("FROM");
            self.0.push(Piece::From(from));
        }
    }

    fn source_list(&mut self, sources: &'t [Source]) {
        for (index, source) in sources.iter().enumerate() {
            if index > 0 {
                let join = source.join;
                self.word_if(join.natural, "NATURAL");
                match (join.left, join.right) {
                    (true, true) => self.word("FULL"),
                    (true, false) => self.word("LEFT"),
                    (false, true) => self.word("RIGHT"),
                    (false, false) => {}
                }
                self.word_if(join.cross, "CROSS");
                self.word("JOIN");
            }
            let mut indexed = None;
            match &source.kind {
                SourceKind::Table(name, index) => {
                    self.object(name);
                    indexed = index.as_ref();
                }
                SourceKind::Function(name, arguments) => {
                    self.object(name);
                    self.bracketed(|line| line.exprs(arguments));
                }
                SourceKind::Select(select) => self.bracketed(|line| line.select(*select)),
                SourceKind::Nested(from) => {
                    self.bracketed(|line| line.0.push(Piece::From(*from)));
                }
            }
            self.alias(source.alias.as_ref());
            self.indexed(indexed);
            self.clause("ON", source.on);
            self.word_if(!source.using.is_empty(), "USING");
            self.names(&source.using);
        }
    }

    fn indexed(&mut self, indexed: Option<&'t IndexedBy>) {
        match indexed {
            Some(IndexedBy::Index(name)) => {
                self.word("INDEXED BY");
                self.name(name);
            }
            Some(IndexedBy::None) => self.word("NOT INDEXED"),
            None => {}
        }
    }
}

// Statements.
impl<'t> Line<'t> {
    fn statement(&mut self, statement: &'t Statement) {
        match statement {
            Statement::Select(select) => self.select(*select),
            Statement::Insert(insert) => self.insert(insert),
            Statement::Update(update) => self.update(update),
            Statement::Delete(delete) => self.delete(delete),
            Statement::CreateTable(table) => self.create_table(table),
            Statement::CreateVirtualTable(table) => {
                self.word("CREATE VIRTUAL TABLE");
                self.word_if(table.if_not_exists, "IF NOT EXISTS");
                self.object(&table.name);
                self.word("USING");
                self.name(&table.module);
                if !table.arguments.is_empty() {
                    self.bracketed(|line| {
                        line.list(&table.arguments, |line, argument| line.text(&**argument));
                    });
                }
            }
            Statement::CreateIndex(index) => {
                self.word("CREATE");
                self.word_if(index.unique, "UNIQUE");
                self.word("INDEX");
                self.word_if(index.if_not_exists, "IF NOT EXISTS");
                self.object(&index.name);
                self.word("ON");
                self.name(&index.table);
                self.bracketed(|line| line.orderings(&index.columns));
                self.clause("WHERE", index.filter);
            }
            Statement::CreateView(view) => {
                self.word("CREATE");
                self.word_if(view.temporary, "TEMP");
                self.word("VIEW");
                self.word_if(view.if_not_exists, "IF NOT EXISTS");
                self.object(&view.name);
                self.names(&view.columns);
                self.word("AS");
                self.select(view.select);
            }
            Statement::CreateTrigger(trigger) => self.create_trigger(trigger),
            Statement::Drop {
                kind,
                if_exists,
                name,
            } => {
                self.word(match kind {
                    ObjectKind::Table => "DROP TABLE",
                    ObjectKind::Index => "DROP INDEX",
                    ObjectKind::View => "DROP VIEW",
                    ObjectKind::Trigger => "DROP TRIGGER",
                });
                self.word_if(*if_exists, "IF EXISTS");
                self.object(name);
            }
            Statement::AlterTable(table, change) => {
                self.word("ALTER TABLE");
                self.object(table);
                self.alteration(change);
            }
            Statement::Begin(begin) => self.word(match begin {
                Begin::Deferred => "BEGIN",
                Begin::Immediate => "BEGIN IMMEDIATE",
                Begin::Exclusive => "BEGIN EXCLUSIVE",
            }),
            Statement::Commit => self.word("COMMIT"),
            Statement::Rollback(savepoint) => {
                self.word("ROLLBACK");
                if let Some(savepoint) = savepoint {
                    self.word("TO SAVEPOINT");
                    self.name(savepoint);
                }
            }
            Statement::Savepoint(name) => {
                self.word("SAVEPOINT");
                self.name(name);
            }
            Statement::Release(name) => {
                self.word("RELEASE SAVEPOINT");
                self.name(name);
            }
            Statement::Pragma(name, value) => {
                self.word("PRAGMA");
                self.object(name);
                if let Some(value) = value {
                    self.word("=");
                    match value {
                        PragmaValue::Name(name) => self.name(name),
                        PragmaValue::Number(number) => self.text(&**number),
                    }
                }
            }
            Statement::Reindex(name) => self.word_and_object("REINDEX", name.as_ref()),
            Statement::Analyze(name) => self.word_and_object("ANALYZE", name.as_ref()),
            Statement::Vacuum(schema) => {
                self.word("VACUUM");
                if let Some(schema) = schema {
                    self.name(schema);
                }
            }
        }
    }

    fn word_and_object(&mut self, word: &'static str, name: Option<&'t ObjectName>) {
        self.word(word);
        if let Some(name) = name {
            self.object(name);
        }
    }

    fn or(&mut self, or: Option<Conflict>) {
        if let Some(or) = or {
            self.word("OR");
            self.word(conflict(or));
        }
    }

    fn on_conflict(&mut self, on_conflict: Option<Conflict>) {
        if let Some(on_conflict) = on_conflict {
            self.word("ON CONFLICT");
            self.word(conflict(on_conflict));
        }
    }

    fn returning(&mut self, columns: &'t [ResultColumn]) {
        if !columns.is_empty() {
            self.word("RETURNING");
            self.columns(columns);
        }
    }

    fn insert(&mut self, insert: &'t Insert) {
        self.with(insert.with.as_ref());
        self.word("INSERT");
        self.or(insert.or);
        self.word("INTO");
        self.object(&insert.table);
        self.alias(insert.alias.as_ref());
        self.names(&insert.columns);
        match insert.rows {
            Some(rows) => self.select(rows),
            None => self.word("DEFAULT VALUES"),
        }
        for upsert in &insert.upserts {
            self.word("ON CONFLICT");
            if !upsert.target.is_empty() {
                self.bracketed(|line| line.orderings(&upsert.target));
                self.clause("WHERE", upsert.target_filter);
            }
            match &upsert.update {
                None => self.word("DO NOTHING"),
                Some((set, filter)) => {
                    self.word("DO UPDATE SET");
                    self.assignments(set);
                    self.clause("WHERE", *filter);
                }
            }
        }
        self.returning(&insert.returning);
    }

    fn assignments(&mut self, set: &'t [Assignment]) {
        self.list(set, |line, assignment| {
            if assignment.row {
                line.names(&assignment.columns);
            } else {
                line.list(&assignment.columns, Self::name);
            }
            line.clause("=", Some(assignment.value));
        });
    }

    fn update(&mut self, update: &'t Update) {
        self.with(update.with.as_ref());
        self.word("UPDATE");
        self.or(update.or);
        self.object(&update.table);
        self.alias(update.alias.as_ref());
        self.indexed(update.indexed.as_ref());
        self.word("SET");
        self.assignments(&update.set);
        self.from(update.from);
        self.clause("WHERE", update.filter);
        self.returning(&update.returning);
    }

    fn delete(&mut self, delete: &'t Delete) {
        self.with(delete.with.as_ref());
        self.word("DELETE FROM");
        self.object(&delete.table);
        self.alias(delete.alias.as_ref());
        self.indexed(delete.indexed.as_ref());
        self.clause("WHERE", delete.filter);
        self.returning(&delete.returning);
    }

    fn create_table(&mut self, table: &'t CreateTable) {
        self.word("CREATE");
        self.word_if(table.temporary, "TEMP");
        self.word("TABLE");
        self.word_if(table.if_not_exists, "IF NOT EXISTS");
        self.object(&table.name);
        match &table.body {
            TableBody::Select { select, .. } => {
                self.word("AS");
                self.select(*select);
            }
            TableBody::Columns {
                columns,
                constraints,
                without_rowid,
                strict,
                close: _,
            } => {
                self.bracketed(|line| {
                    line.list(columns, Self::column);
                    for constraint in constraints {
                        line.word(",");
                        line.table_constraint(constraint);
                    }
                });
                self.word_if(*without_rowid, "WITHOUT ROWID");
                self.word_if(*without_rowid && *strict, ",");
                self.word_if(*strict, "STRICT");
            }
        }
    }

    fn constraint_name(&mut self, name: Option<&'t Name>) {
        if let Some(name) = name {
            self.word("CONSTRAINT");
            self.name(name);
        }
    }

    fn check(&mut self, check: &Written) {
        self.word("CHECK");
        self.bracketed(|line| line.expr(check.expr));
    }

    fn column(&mut self, column: &'t Column) {
        self.name(&column.name);
        if !column.type_name.0.is_empty() {
            self.text(&*column.type_name.0);
        }
        let mut after_generated = false;
        for constraint in &column.constraints {
            self.constraint_name(constraint.name.as_ref());
            match &constraint.rule {
                ColumnConstraint::Nothing => {}
                ColumnConstraint::PrimaryKey {
                    descending,
                    conflict,
                    autoincrement,
                } => {
                    self.word("PRIMARY KEY");
                    self.descending(*descending);
                    self.on_conflict(*conflict);
                    self.word_if(*autoincrement, "AUTOINCREMENT");
                }
                ColumnConstraint::NotNull(conflict) => {
                    self.word("NOT NULL");
                    self.on_conflict(*conflict);
                }
                ColumnConstraint::Null(conflict) => {
                    self.word("NULL");
                    self.on_conflict(*conflict);
                }
                ColumnConstraint::Unique(conflict) => {
                    self.word("UNIQUE");
                    self.on_conflict(*conflict);
                }
                ColumnConstraint::Check(check) => self.check(check),
                ColumnConstraint::Default(value) => {
                    self.word("DEFAULT");
                    self.bracketed(|line| line.expr(value.expr));
                }
                ColumnConstraint::Collate(name) => {
                    self.word("COLLATE");
                    self.name(name);
                }
                ColumnConstraint::References(reference) => self.reference(reference),
                ColumnConstraint::Deferrable(deferrable) => self.deferrable(*deferrable),
                ColumnConstraint::Generated { value, storage } => {
                    // In full, or some words of the type would mean something else.
                    // But after another, `GENERATED` would say how that is stored.
                    self.word_if(!after_generated, "GENERATED ALWAYS");
                    self.word("AS");
                    self.bracketed(|line| line.expr(value.expr));
                    if let Some(storage) = storage {
                        self.name(storage);
                    }
                }
            }
            after_generated = matches!(constraint.rule, ColumnConstraint::Generated { .. });
        }
    }

    fn table_constraint(&mut self, constraint: &'t Constraint<TableConstraint>) {
        self.constraint_name(constraint.name.as_ref());
        match &constraint.rule {
            TableConstraint::Nothing => {}
            TableConstraint::PrimaryKey {
                columns,
                autoincrement,
                conflict,
            } => {
                self.word("PRIMARY KEY");
                self.bracketed(|line| {
                    line.orderings(columns);
                    line.word_if(*autoincrement, "AUTOINCREMENT");
                });
                self.on_conflict(*conflict);
            }
            TableConstraint::Unique { columns, conflict } => {
                self.word("UNIQUE");
                self.bracketed(|line| line.orderings(columns));
                self.on_conflict(*conflict);
            }
            TableConstraint::Check(check, conflict) => {
                self.check(check);
                self.on_conflict(*conflict);
            }
            TableConstraint::ForeignKey {
                columns,
                references,
                deferrable,
            } => {
                self.word("FOREIGN KEY");
                self.names(columns);
                self.reference(references);
                if let Some(deferrable) = deferrable {
                    self.deferrable(*deferrable);
                }
            }
        }
    }

    fn reference(&mut self, reference: &'t Reference) {
        self.word("REFERENCES");
        self.name(&reference.table);
        self.names(&reference.columns);
        if let Some(matching) = &reference.matching {
            self.word("MATCH");
            self.name(matching);
        }
        for (word, action) in [
            ("ON DELETE", reference.on_delete),
            ("ON UPDATE", reference.on_update),
            ("ON INSERT", reference.on_insert),
        ] {
            if let Some(action) = action {
                self.word(word);
                self.word(match action {
                    Action::SetNull => "SET NULL",
                    Action::SetDefault => "SET DEFAULT",
                    Action::Cascade => "CASCADE",
                    Action::Restrict => "RESTRICT",
                    Action::NoAction => "NO ACTION",
                });
            }
        }
    }

    fn deferrable(&mut self, deferrable: Deferrable) {
        self.word_if(!deferrable.deferrable, "NOT");
        self.word("DEFERRABLE");
        match deferrable.initially_deferred {
            Some(true) => self.word("INITIALLY DEFERRED"),
            Some(false) => self.word("INITIALLY IMMEDIATE"),
            None => {}
        }
    }

    fn create_trigger(&mut self, trigger: &'t CreateTrigger) {
        self.word("CREATE");
        self.word_if(trigger.temporary, "TEMP");
        self.word("TRIGGER");
        self.word_if(trigger.if_not_exists, "IF NOT EXISTS");
        self.object(&trigger.name);
        match trigger.time {
            Some(TriggerTime::Before) => self.word("BEFORE"),
            Some(TriggerTime::After) => self.word("AFTER"),
            Some(TriggerTime::InsteadOf) => self.word("INSTEAD OF"),
            None => {}
        }
        match &trigger.event {
            TriggerEvent::Insert => self.word("INSERT"),
            TriggerEvent::Delete => self.word("DELETE"),
            TriggerEvent::Update(columns) => {
                self.word("UPDATE");
                self.word_if(!columns.is_empty(), "OF");
                self.list(columns, Self::name);
            }
        }
        self.word("ON");
        self.object(&trigger.table);
        self.word_if(trigger.for_each_row, "FOR EACH ROW");
        self.clause("WHEN", trigger.when);
        self.word("BEGIN");
        for step in &trigger.steps {
            match step {
                TriggerStep::Select(select) => self.select(*select),
                TriggerStep::Insert(insert) => self.insert(insert),
                TriggerStep::Update(update) => self.update(update),
                TriggerStep::Delete(delete) => self.delete(delete),
            }
            self.word(";");
        }
        self.word("END");
    }

    fn alteration(&mut self, change: &'t Alteration) {
        match change {
            Alteration::RenameTo(name) => {
                self.word("RENAME TO");
                self.name(name);
            }
            Alteration::RenameColumn { from, to } => {
                self.word("RENAME COLUMN");
                self.name(from);
                self.word("TO");
                self.name(to);
            }
            Alteration::AddColumn(column) => {
                self.word("ADD COLUMN");
                self.column(column);
            }
            Alteration::DropColumn(name) => {
                self.word("DROP COLUMN");
                self.name(name);
            }
            Alteration::DropConstraint(name) => {
                self.word("DROP CONSTRAINT");
                self.name(name);
            }
            Alteration::DropNotNull(name) => {
                self.word("ALTER COLUMN");
                self.name(name);
                self.word("DROP NOT NULL");
            }
            Alteration::SetNotNull(name, conflict) => {
                self.word("ALTER COLUMN");
                self.name(name);
                self.word("SET NOT NULL");
                self.on_conflict(*conflict);
            }
            Alteration::AddCheck {
                name,
                check,
                conflict,
            } => {
                self.word("ADD");
                self.constraint_name(name.as_ref());
                self.check(check);
                self.on_conflict(*conflict);
            }
        }
    }
}
