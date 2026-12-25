//! Statements. See `parser.rs`.

use crate::parser::{Explain, Parser, is_id, is_name, word};
use crate::token::{Keyword, Token};
use crate::tree::*;
use crate::{ErrorKind, Result};

impl Parser<'_> {
    pub(crate) async fn statement(&self) -> Result<Statement> {
        if self.eat_word(Keyword::Explain) {
            self.explain.set(Some(if self.eat_word(Keyword::Query) {
                self.expect_word(Keyword::Plan)?;
                Explain::Plan
            } else {
                Explain::Program
            }));
        }
        let Token::Word(first) = self.token() else {
            return Err(self.unexpected());
        };
        if self.starts_select() {
            let with = self.with().await?;
            return match self.token() {
                Token::Word(Keyword::Insert | Keyword::Replace) => {
                    self.insert(with).await.map(Statement::Insert)
                }
                Token::Word(Keyword::Update) => self.update(with).await.map(Statement::Update),
                Token::Word(Keyword::Delete) => self.delete(with).await.map(Statement::Delete),
                _ => self.select_after(with).await.map(Statement::Select),
            };
        }
        match first {
            Keyword::Insert | Keyword::Replace => {
                return self.insert(None).await.map(Statement::Insert);
            }
            Keyword::Update => return self.update(None).await.map(Statement::Update),
            Keyword::Delete => return self.delete(None).await.map(Statement::Delete),
            Keyword::Attach => return Err(self.error(ErrorKind::Attach("ATTACH"))),
            Keyword::Detach => return Err(self.error(ErrorKind::Attach("DETACH"))),
            _ => self.advance(),
        }
        match first {
            Keyword::Create => self.create().await,
            Keyword::Drop => self.drop_object(),
            Keyword::Alter => self.alter().await,
            Keyword::Begin => {
                let begin = match self.token() {
                    Token::Word(Keyword::Immediate) => Begin::Immediate,
                    Token::Word(Keyword::Exclusive) => Begin::Exclusive,
                    Token::Word(Keyword::Deferred) => Begin::Deferred,
                    Token::Id if self.text_is("concurrent") => {
                        return Err(self.unsupported("BEGIN CONCURRENT"));
                    }
                    _ => {
                        self.transaction()?;
                        return Ok(Statement::Begin(Begin::Deferred));
                    }
                };
                self.advance();
                self.transaction()?;
                Ok(Statement::Begin(begin))
            }
            Keyword::Commit | Keyword::End => {
                self.transaction()?;
                Ok(Statement::Commit)
            }
            Keyword::Rollback => {
                self.transaction()?;
                if !self.eat_word(Keyword::To) {
                    return Ok(Statement::Rollback(None));
                }
                self.eat_word(Keyword::Savepoint);
                Ok(Statement::Rollback(Some(self.name()?)))
            }
            Keyword::Savepoint => Ok(Statement::Savepoint(self.name()?)),
            Keyword::Release => {
                self.eat_word(Keyword::Savepoint);
                Ok(Statement::Release(self.name()?))
            }
            Keyword::Pragma => self.pragma(),
            Keyword::Reindex => Ok(Statement::Reindex(self.object_name_opt()?)),
            Keyword::Analyze => Ok(Statement::Analyze(self.object_name_opt()?)),
            Keyword::Vacuum => {
                let schema = is_name(self.token()).then(|| self.name()).transpose()?;
                if self.is(word(Keyword::Into)) {
                    return Err(self.unsupported("VACUUM INTO"));
                }
                Ok(Statement::Vacuum(schema))
            }
            _ => Err(self.unexpected_before()),
        }
    }

    fn text_is(&self, text: &str) -> bool {
        self.now_text().eq_ignore_ascii_case(text)
    }

    fn object_name_opt(&self) -> Result<Option<ObjectName>> {
        is_name(self.token())
            .then(|| self.object_name())
            .transpose()
    }

    /// `TRANSACTION name`, which mean nothing.
    fn transaction(&self) -> Result<()> {
        if self.eat_word(Keyword::Transaction) && is_name(self.token()) {
            self.name()?;
        }
        Ok(())
    }

    fn pragma(&self) -> Result<Statement> {
        let name = self.object_name()?;
        let bracket = self.eat(Token::Open);
        if !bracket && !self.eat(Token::Equal) {
            return Ok(Statement::Pragma(name, None));
        }
        let start = self.start();
        let value = match self.token() {
            Token::Plus | Token::Minus | Token::Integer | Token::Float => {
                self.signed()?;
                PragmaValue::Number(self.text(start..self.end()).into())
            }
            Token::Word(Keyword::On | Keyword::Delete | Keyword::Default) => {
                self.advance();
                let at = start..self.end();
                PragmaValue::Name(Name {
                    text: self.text(at.clone()).into(),
                    quote: Quote::None,
                    at,
                })
            }
            _ => PragmaValue::Name(self.name()?),
        };
        if bracket {
            self.expect(Token::Close)?;
        }
        Ok(Statement::Pragma(name, Some(value)))
    }

    /// `ROLLBACK`, `ABORT` and so on.
    fn conflict(&self) -> Result<Conflict> {
        let conflict = match self.token() {
            Token::Word(Keyword::Rollback) => Conflict::Rollback,
            Token::Word(Keyword::Abort) => Conflict::Abort,
            Token::Word(Keyword::Fail) => Conflict::Fail,
            Token::Word(Keyword::Ignore) => Conflict::Ignore,
            Token::Word(Keyword::Replace) => Conflict::Replace,
            _ => return Err(self.unexpected()),
        };
        self.advance();
        Ok(conflict)
    }

    /// `OR …` or nothing.
    fn or_conflict(&self) -> Result<Option<Conflict>> {
        self.eat_word(Keyword::Or)
            .then(|| self.conflict())
            .transpose()
    }

    /// `ON CONFLICT …` or nothing.
    fn on_conflict(&self) -> Result<Option<Conflict>> {
        if !self.eat_word(Keyword::On) {
            return Ok(None);
        }
        self.expect_word(Keyword::Conflict)?;
        self.conflict().map(Some)
    }

    /// The table that a statement writes to.
    fn target(&self) -> Result<(ObjectName, Option<Name>)> {
        let table = self.object_name()?;
        let alias = self
            .eat_word(Keyword::As)
            .then(|| self.name())
            .transpose()?;
        Ok((table, alias))
    }

    async fn returning(&self) -> Result<Vec<ResultColumn>> {
        if !self.is(word(Keyword::Returning)) {
            return Ok(Vec::new());
        }
        if self.in_trigger.get() {
            return Err(self.invalid("RETURNING cannot be used in a trigger"));
        }
        self.advance();
        self.result_columns().await
    }

    async fn insert(&self, with: Option<With>) -> Result<Insert> {
        let or = if self.eat_word(Keyword::Replace) {
            Some(Conflict::Replace)
        } else {
            self.expect_word(Keyword::Insert)?;
            self.or_conflict()?
        };
        self.expect_word(Keyword::Into)?;
        let (table, alias) = self.target()?;
        let mut columns = Vec::new();
        if self.is(Token::Open) {
            columns = self.names()?;
        }
        let mut insert = Insert {
            with,
            or,
            table,
            alias,
            columns,
            rows: None,
            upserts: Vec::new(),
            returning: Vec::new(),
        };
        if !self.in_trigger.get() && self.eat_word(Keyword::Default) {
            self.expect_word(Keyword::Values)?;
        } else {
            insert.rows = Some(self.select().await);
            while self.eat_word(Keyword::On) {
                let upsert = self.upsert().await?;
                let last = upsert.target.is_empty();
                insert.upserts.push(upsert);
                if last {
                    break;
                }
            }
        }
        insert.returning = self.returning().await?;
        Ok(insert)
    }

    /// `CONFLICT … DO …`
    async fn upsert(&self) -> Result<Upsert> {
        self.expect_word(Keyword::Conflict)?;
        let mut upsert = Upsert {
            target: Vec::new(),
            target_filter: None,
            update: None,
        };
        if self.eat(Token::Open) {
            upsert.target = self.orderings().await?;
            self.expect(Token::Close)?;
            upsert.target_filter = self.filter().await?;
        }
        self.expect_word(Keyword::Do)?;
        if self.eat_word(Keyword::Update) {
            self.expect_word(Keyword::Set)?;
            let set = self.assignments().await?;
            upsert.update = Some((set, self.filter().await?));
        } else {
            self.expect_word(Keyword::Nothing)?;
        }
        Ok(upsert)
    }

    async fn assignments(&self) -> Result<Vec<Assignment>> {
        let mut set = Vec::new();
        loop {
            let row = self.is(Token::Open);
            let columns = if row {
                self.names()?
            } else {
                vec![self.name()?]
            };
            self.expect(Token::Equal)?;
            set.push(Assignment {
                columns,
                row,
                value: self.expr().await?,
            });
            if !self.eat(Token::Comma) {
                return Ok(set);
            }
        }
    }

    /// `INDEXED BY`, which triggers do not allow for the table they change.
    fn indexed_target(&self) -> Result<Option<IndexedBy>> {
        let indexed = self.indexed()?;
        if indexed.is_some() && self.in_trigger.get() {
            return Err(self.invalid("INDEXED cannot be used for a table a trigger changes"));
        }
        Ok(indexed)
    }

    async fn update(&self, with: Option<With>) -> Result<Update> {
        self.expect_word(Keyword::Update)?;
        let or = self.or_conflict()?;
        let (table, alias) = self.target()?;
        let indexed = self.indexed_target()?;
        self.expect_word(Keyword::Set)?;
        Ok(Update {
            with,
            or,
            table,
            alias,
            indexed,
            set: self.assignments().await?,
            from: self.after_from().await,
            filter: self.filter().await?,
            returning: self.returning().await?,
        })
    }

    async fn delete(&self, with: Option<With>) -> Result<Delete> {
        self.expect_word(Keyword::Delete)?;
        self.expect_word(Keyword::From)?;
        let (table, alias) = self.target()?;
        Ok(Delete {
            with,
            table,
            alias,
            indexed: self.indexed_target()?,
            filter: self.filter().await?,
            returning: self.returning().await?,
        })
    }

    fn if_not_exists(&self) -> Result<bool> {
        let found = self.eat_word(Keyword::If);
        if found {
            self.expect_word(Keyword::Not)?;
            self.expect_word(Keyword::Exists)?;
        }
        Ok(found)
    }

    fn drop_object(&self) -> Result<Statement> {
        let kind = match self.token() {
            Token::Word(Keyword::Table) => ObjectKind::Table,
            Token::Word(Keyword::Index) => ObjectKind::Index,
            Token::Word(Keyword::View) => ObjectKind::View,
            Token::Word(Keyword::Trigger) => ObjectKind::Trigger,
            _ => return Err(self.unexpected()),
        };
        self.advance();
        let if_exists = self.eat_word(Keyword::If);
        if if_exists {
            self.expect_word(Keyword::Exists)?;
        }
        Ok(Statement::Drop {
            kind,
            if_exists,
            name: self.object_name()?,
        })
    }

    async fn create(&self) -> Result<Statement> {
        let unique = self.eat_word(Keyword::Unique);
        if unique || self.is(word(Keyword::Index)) {
            return self.create_index(unique).await;
        }
        if self.eat_word(Keyword::Virtual) {
            return self.create_virtual_table();
        }
        let temporary = self.eat_word(Keyword::Temp) || self.eat_word(Keyword::Temporary);
        if self.eat_word(Keyword::Table) {
            let if_not_exists = self.if_not_exists()?;
            let name = self.object_name()?;
            let body = if self.eat_word(Keyword::As) {
                TableBody::Select {
                    at: self.start(),
                    select: self.select().await,
                }
            } else {
                self.table_body().await?
            };
            return Ok(Statement::CreateTable(CreateTable {
                temporary,
                if_not_exists,
                name,
                body,
            }));
        }
        if self.eat_word(Keyword::View) {
            let if_not_exists = self.if_not_exists()?;
            let name = self.object_name()?;
            let columns = self.names_opt()?;
            self.expect_word(Keyword::As)?;
            return Ok(Statement::CreateView(CreateView {
                temporary,
                if_not_exists,
                name,
                columns,
                select: self.select().await,
            }));
        }
        self.expect_word(Keyword::Trigger)?;
        self.create_trigger(temporary).await
    }

    async fn create_index(&self, unique: bool) -> Result<Statement> {
        self.expect_word(Keyword::Index)?;
        let if_not_exists = self.if_not_exists()?;
        let name = self.object_name()?;
        self.expect_word(Keyword::On)?;
        let table = self.name()?;
        self.expect(Token::Open)?;
        let columns = self.orderings().await?;
        self.expect(Token::Close)?;
        Ok(Statement::CreateIndex(CreateIndex {
            unique,
            if_not_exists,
            name,
            table,
            columns,
            filter: self.filter().await?,
        }))
    }

    fn create_virtual_table(&self) -> Result<Statement> {
        self.expect_word(Keyword::Table)?;
        let if_not_exists = self.if_not_exists()?;
        let name = self.object_name()?;
        self.expect_word(Keyword::Using)?;
        let module = self.name()?;
        let mut arguments = Vec::new();
        if self.eat(Token::Open) {
            // Anything goes, as long as its brackets match.
            let mut open = 0_usize;
            let mut start = self.start();
            loop {
                let token = self.token();
                if matches!(token, Token::End | Token::Illegal) {
                    return Err(self.unexpected());
                }
                if open == 0 && matches!(token, Token::Comma | Token::Close) {
                    // Without the space around it.
                    let end = self.end().max(start);
                    // SQLite passes on none that is empty.
                    if end > start {
                        arguments.push(self.text(start..end).into());
                    }
                    self.advance();
                    start = self.start();
                    if token == Token::Close {
                        break;
                    }
                    continue;
                }
                match token {
                    Token::Open => open = open.saturating_add(1),
                    Token::Close => open = open.saturating_sub(1),
                    _ => {}
                }
                self.advance();
            }
        }
        Ok(Statement::CreateVirtualTable(CreateVirtualTable {
            if_not_exists,
            name,
            module,
            arguments,
        }))
    }

    async fn create_trigger(&self, temporary: bool) -> Result<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.object_name()?;
        let time = if self.eat_word(Keyword::Before) {
            Some(TriggerTime::Before)
        } else if self.eat_word(Keyword::After) {
            Some(TriggerTime::After)
        } else if self.eat_word(Keyword::Instead) {
            self.expect_word(Keyword::Of)?;
            Some(TriggerTime::InsteadOf)
        } else {
            None
        };
        let event = if self.eat_word(Keyword::Delete) {
            TriggerEvent::Delete
        } else if self.eat_word(Keyword::Insert) {
            TriggerEvent::Insert
        } else {
            self.expect_word(Keyword::Update)?;
            let mut columns = Vec::new();
            if self.eat_word(Keyword::Of) {
                columns.push(self.name()?);
                while self.eat(Token::Comma) {
                    columns.push(self.name()?);
                }
            }
            TriggerEvent::Update(columns)
        };
        self.expect_word(Keyword::On)?;
        let table = self.object_name()?;
        let for_each_row = self.eat_word(Keyword::For);
        if for_each_row {
            self.expect_word(Keyword::Each)?;
            self.expect_word(Keyword::Row)?;
        }
        let mut when = None;
        if self.eat_word(Keyword::When) {
            when = Some(self.expr().await?);
        }
        self.expect_word(Keyword::Begin)?;
        self.in_trigger.set(true);
        let mut steps = Vec::new();
        loop {
            steps.push(match self.token() {
                Token::Word(Keyword::Insert | Keyword::Replace) => {
                    TriggerStep::Insert(self.insert(None).await?)
                }
                Token::Word(Keyword::Update) => TriggerStep::Update(self.update(None).await?),
                Token::Word(Keyword::Delete) => TriggerStep::Delete(self.delete(None).await?),
                _ => TriggerStep::Select(self.select().await),
            });
            self.expect(Token::Semi)?;
            if self.eat_word(Keyword::End) {
                break;
            }
        }
        Ok(Statement::CreateTrigger(CreateTrigger {
            temporary,
            if_not_exists,
            name,
            time,
            event,
            table,
            for_each_row,
            when,
            steps,
        }))
    }

    /// The columns, constraints and options of a table.
    async fn table_body(&self) -> Result<TableBody> {
        self.expect(Token::Open)?;
        let mut columns = vec![self.column().await?];
        let mut constraints = Vec::new();
        while self.eat(Token::Comma) {
            if self.starts_constraint() {
                // Here SQLite does without the commas.
                while !self.is(Token::Close) {
                    constraints.push(self.table_constraint().await?);
                    if self.eat(Token::Comma) && !self.starts_constraint() {
                        return Err(self.unexpected());
                    }
                }
                break;
            }
            columns.push(self.column().await?);
        }
        let close = self.start();
        self.expect(Token::Close)?;
        let (mut without_rowid, mut strict) = (false, false);
        if is_name(self.token()) || self.is(Token::Comma) {
            self.eat(Token::Comma);
            loop {
                let without = self.eat_word(Keyword::Without);
                let known = self.text_is(if without { "rowid" } else { "strict" });
                if !known && is_name(self.token()) {
                    return Err(self.invalid("an unknown option of a table"));
                }
                self.name()?;
                without_rowid |= without;
                strict |= !without;
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        Ok(TableBody::Columns {
            columns,
            constraints,
            close,
            without_rowid,
            strict,
        })
    }

    fn starts_constraint(&self) -> bool {
        use Keyword::{Check, Constraint, Foreign, Primary, Unique};
        matches!(
            self.token(),
            Token::Word(Check | Constraint | Foreign | Primary | Unique)
        )
    }

    async fn column(&self) -> Result<Column> {
        let name = self.name()?;
        let (type_name, end) = self.column_type()?;
        let constraints = self.column_constraints().await?;
        Ok(Column {
            at: name.at.start..self.end(),
            next: self.start(),
            // Without a type it ends where the name does.
            end: end.max(name.at.end),
            name,
            type_name,
            constraints,
        })
    }

    /// The type of a column. `GENERATED ALWAYS` after it is not part of it, though
    /// SQLite's grammar takes both words for more of the type. Also returns where it
    /// ends, or 0 if there is none.
    fn column_type(&self) -> Result<(TypeName, u32)> {
        let start = self.start();
        let mut end = start;
        // Where the last three words of the type end.
        let mut ends = [start; 3];
        let mut words = [None; 2];
        while self.is_id_or_string() {
            words = [words[1], Some(self.token())];
            self.advance();
            end = self.end();
            ends = [ends[1], ends[2], end];
        }
        let generated = [Keyword::Generated, Keyword::Always].map(|keyword| Some(word(keyword)));
        if words == generated && !self.is(Token::Open) {
            let end = if ends[0] > start { ends[0] } else { 0 };
            return Ok((TypeName(self.text(start..ends[0]).into()), end));
        }
        if end > start && self.eat(Token::Open) {
            self.signed()?;
            if self.eat(Token::Comma) {
                self.signed()?;
            }
            self.expect(Token::Close)?;
            end = self.end();
        }
        let after = if end > start { end } else { 0 };
        Ok((TypeName(self.text(start..end).into()), after))
    }

    async fn column_constraints(&self) -> Result<Vec<Constraint<ColumnConstraint>>> {
        let mut constraints = Vec::new();
        let mut name = None;
        let mut start = self.end();
        loop {
            let (before, first) = (self.end(), self.start());
            if self.eat_word(Keyword::Constraint) {
                // Of two names in a row the first belongs to nothing.
                let next = self.name()?;
                if let Some(name) = name.replace(next) {
                    let rule = ColumnConstraint::Nothing;
                    constraints.push(Constraint {
                        name: Some(name),
                        rule,
                        at: start..first,
                    });
                    start = before;
                }
                continue;
            }
            let rule = match self.column_constraint().await? {
                Some(rule) => rule,
                None if name.is_some() => ColumnConstraint::Nothing,
                None => return Ok(constraints),
            };
            constraints.push(Constraint {
                name: name.take(),
                rule,
                at: start..self.start(),
            });
            start = self.end();
        }
    }

    async fn column_constraint(&self) -> Result<Option<ColumnConstraint>> {
        let Token::Word(first) = self.token() else {
            return Ok(None);
        };
        match first {
            Keyword::Default
            | Keyword::Null
            | Keyword::Not
            | Keyword::Primary
            | Keyword::Unique
            | Keyword::Check
            | Keyword::Collate
            | Keyword::Generated
            | Keyword::As => self.advance(),
            Keyword::References => {
                return self
                    .reference()
                    .map(|r| Some(ColumnConstraint::References(r)));
            }
            Keyword::Deferrable => {}
            _ => return Ok(None),
        }
        Ok(Some(match first {
            Keyword::Default => ColumnConstraint::Default(self.default_value().await?),
            Keyword::Null => ColumnConstraint::Null(self.on_conflict()?),
            Keyword::Not if self.eat_word(Keyword::Null) => {
                ColumnConstraint::NotNull(self.on_conflict()?)
            }
            Keyword::Not => ColumnConstraint::Deferrable(self.deferrable(false)?),
            Keyword::Deferrable => ColumnConstraint::Deferrable(self.deferrable(true)?),
            Keyword::Primary => {
                self.expect_word(Keyword::Key)?;
                ColumnConstraint::PrimaryKey {
                    descending: self.descending(),
                    conflict: self.on_conflict()?,
                    autoincrement: self.eat_word(Keyword::Autoincrement),
                }
            }
            Keyword::Unique => ColumnConstraint::Unique(self.on_conflict()?),
            Keyword::Check => ColumnConstraint::Check(self.bracketed().await?),
            Keyword::Collate => ColumnConstraint::Collate(self.id_or_string()?),
            _ => {
                if first == Keyword::Generated {
                    self.expect_word(Keyword::Always)?;
                    self.expect_word(Keyword::As)?;
                }
                let value = self.bracketed().await?;
                let storage = is_id(self.token()).then(|| self.name()).transpose()?;
                ColumnConstraint::Generated { value, storage }
            }
        }))
    }

    async fn default_value(&self) -> Result<Written> {
        if self.is(Token::Open) {
            return self.bracketed().await;
        }
        let start = self.start();
        let minus = self.eat(Token::Minus);
        let signed = minus || self.eat(Token::Plus);
        let expr = if let Some(value) = self.term()? {
            if minus {
                self.negate(start, value)?
            } else if signed {
                self.add(start, Expr::Unary(Unary::Plus, value))?
            } else {
                value
            }
        } else if !signed && (is_id(self.token()) || self.is(word(Keyword::Indexed))) {
            // A word stands for itself, except for two.
            let column = self.name()?;
            let boolean = ["true", "false"]
                .iter()
                .any(|text| column.text.eq_ignore_ascii_case(text));
            self.add(
                start,
                if boolean && column.quote == Quote::None {
                    Expr::Column {
                        schema: None,
                        table: None,
                        column,
                    }
                } else {
                    Expr::Literal(Literal::Text(column.text))
                },
            )?
        } else {
            return Err(self.unexpected());
        };
        let at = start..self.end();
        Ok(Written { expr, at })
    }

    async fn table_constraint(&self) -> Result<Constraint<TableConstraint>> {
        let mut name = None;
        let before = self.end();
        if self.eat_word(Keyword::Constraint) {
            name = Some(self.name()?);
        }
        let rule = match self.token() {
            Token::Word(Keyword::Primary) => {
                self.advance();
                self.expect_word(Keyword::Key)?;
                self.expect(Token::Open)?;
                let columns = self.orderings().await?;
                let autoincrement = self.eat_word(Keyword::Autoincrement);
                self.expect(Token::Close)?;
                TableConstraint::PrimaryKey {
                    columns,
                    autoincrement,
                    conflict: self.on_conflict()?,
                }
            }
            Token::Word(Keyword::Unique) => {
                self.advance();
                self.expect(Token::Open)?;
                let columns = self.orderings().await?;
                self.expect(Token::Close)?;
                TableConstraint::Unique {
                    columns,
                    conflict: self.on_conflict()?,
                }
            }
            Token::Word(Keyword::Check) => {
                self.advance();
                TableConstraint::Check(self.bracketed().await?, self.on_conflict()?)
            }
            Token::Word(Keyword::Foreign) => {
                self.advance();
                self.expect_word(Keyword::Key)?;
                if !self.is(Token::Open) {
                    return Err(self.unexpected());
                }
                let columns = self.names_opt()?;
                let references = self.reference()?;
                let not = self.eat_word(Keyword::Not);
                let deferrable = (not || self.is(word(Keyword::Deferrable)))
                    .then(|| self.deferrable(!not))
                    .transpose()?;
                TableConstraint::ForeignKey {
                    columns,
                    references,
                    deferrable,
                }
            }
            _ if name.is_some() => TableConstraint::Nothing,
            _ => return Err(self.unexpected()),
        };
        Ok(Constraint {
            name,
            rule,
            at: before..self.start(),
        })
    }

    fn reference(&self) -> Result<Reference> {
        self.expect_word(Keyword::References)?;
        let mut reference = Reference {
            table: self.name()?,
            columns: self.names_opt()?,
            matching: None,
            on_delete: None,
            on_update: None,
            on_insert: None,
        };
        loop {
            if self.eat_word(Keyword::Match) {
                reference.matching = Some(self.name()?);
            } else if self.eat_word(Keyword::On) {
                let slot = match self.token() {
                    Token::Word(Keyword::Delete) => &mut reference.on_delete,
                    Token::Word(Keyword::Update) => &mut reference.on_update,
                    Token::Word(Keyword::Insert) => &mut reference.on_insert,
                    _ => return Err(self.unexpected()),
                };
                self.advance();
                *slot = Some(self.action()?);
            } else {
                return Ok(reference);
            }
        }
    }

    fn action(&self) -> Result<Action> {
        if self.eat_word(Keyword::Cascade) {
            return Ok(Action::Cascade);
        }
        if self.eat_word(Keyword::Restrict) {
            return Ok(Action::Restrict);
        }
        if self.eat_word(Keyword::No) {
            self.expect_word(Keyword::Action)?;
            return Ok(Action::NoAction);
        }
        self.expect_word(Keyword::Set)?;
        if self.eat_word(Keyword::Null) {
            return Ok(Action::SetNull);
        }
        self.expect_word(Keyword::Default)?;
        Ok(Action::SetDefault)
    }

    /// `DEFERRABLE …`, after `NOT` if there is one.
    fn deferrable(&self, deferrable: bool) -> Result<Deferrable> {
        self.expect_word(Keyword::Deferrable)?;
        let mut initially_deferred = None;
        if self.eat_word(Keyword::Initially) {
            let deferred = self.eat_word(Keyword::Deferred);
            if !deferred {
                self.expect_word(Keyword::Immediate)?;
            }
            initially_deferred = Some(deferred);
        }
        Ok(Deferrable {
            deferrable,
            initially_deferred,
        })
    }

    async fn alter(&self) -> Result<Statement> {
        self.expect_word(Keyword::Table)?;
        let table = self.object_name()?;
        let Token::Word(first) = self.token() else {
            return Err(self.unexpected());
        };
        self.advance();
        let change = match first {
            Keyword::Rename if self.eat_word(Keyword::To) => Alteration::RenameTo(self.name()?),
            Keyword::Rename => {
                self.eat_word(Keyword::Column);
                let from = self.name()?;
                self.expect_word(Keyword::To)?;
                Alteration::RenameColumn {
                    from,
                    to: self.name()?,
                }
            }
            Keyword::Add if self.is(word(Keyword::Constraint)) || self.is(word(Keyword::Check)) => {
                let name = self
                    .eat_word(Keyword::Constraint)
                    .then(|| self.name())
                    .transpose()?;
                self.expect_word(Keyword::Check)?;
                Alteration::AddCheck {
                    name,
                    check: self.bracketed().await?,
                    conflict: self.on_conflict()?,
                }
            }
            Keyword::Add => {
                self.eat_word(Keyword::Column);
                Alteration::AddColumn(self.column().await?)
            }
            Keyword::Drop if self.eat_word(Keyword::Constraint) => {
                Alteration::DropConstraint(self.name()?)
            }
            Keyword::Drop => {
                self.eat_word(Keyword::Column);
                Alteration::DropColumn(self.name()?)
            }
            Keyword::Alter => {
                self.eat_word(Keyword::Column);
                let column = self.name()?;
                let drop = self.eat_word(Keyword::Drop);
                if !drop {
                    self.expect_word(Keyword::Set)?;
                }
                self.expect_word(Keyword::Not)?;
                self.expect_word(Keyword::Null)?;
                if drop {
                    Alteration::DropNotNull(column)
                } else {
                    Alteration::SetNotNull(column, self.on_conflict()?)
                }
            }
            _ => return Err(self.unexpected_before()),
        };
        Ok(Statement::AlterTable(table, change))
    }
}
