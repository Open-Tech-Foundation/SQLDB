//! Foreign keys: which of them a statement can break, and which rows of other
//! tables it changes through them.

use std::collections::BTreeSet;
use std::sync::Arc;

use otf_sqldb_format::Collation;
use otf_sqldb_syntax::{Action as Do, Binary, Child, Conflict, Expr as Written};

use super::{Purpose, Resolver, Rule};
use crate::affinity::Affinity;
use crate::error::{Error, ErrorKind, Result};
use crate::policy::Action;
use crate::resolved::{Expr, Link, Source, SourceKind, Unique};
use crate::table::{ForeignKey, Indexed, Origin, Table, TableKind, folded, same_name};

/// How far foreign keys are looked after.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForeignKeys {
    /// Not at all.
    Off,
    /// As each of them says.
    #[default]
    On,
    /// All are checked when the transaction ends.
    Deferred,
}

/// What happens to rows of a table.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Change {
    Insert,
    Delete,
    /// Of these columns.
    Update(BTreeSet<usize>),
}

fn collation(name: Option<&str>) -> Box<str> {
    folded(name.unwrap_or("binary"))
}

/// Where the parent has the key: which of its keys, and for each part of that the
/// column of the child and of the parent.
fn key_of(parent: &Table, key: &ForeignKey) -> Option<(Unique, Vec<(usize, usize)>)> {
    let named: Option<Vec<usize>> = key
        .references
        .iter()
        .map(|name| parent.column(name))
        .collect();
    let named = named?;
    if let ([child], Some(rowid)) = (key.columns.as_slice(), parent.rowid_column)
        && (named.is_empty() || named == [rowid])
    {
        return Some((Unique::Rowid, vec![(*child, rowid)]));
    }
    // Newest first, as in SQLite. It matters only if two are alike.
    let indexes = parent.indexes.iter().enumerate().rev();
    let whole = indexes.filter(|(_, index)| {
        index.unique && index.filter.is_none() && index.key == key.columns.len()
    });
    for (place, index) in whole {
        let parts = index.parts.iter().take(index.key);
        let columns: Option<Vec<usize>> = parts
            .clone()
            .map(|part| match part.value {
                Indexed::Column(column) => Some(column),
                _ => None,
            })
            .collect();
        let Some(columns) = columns else { continue };
        if named.is_empty() {
            if index.origin == Origin::PrimaryKey {
                let pairs = key.columns.iter().copied().zip(columns);
                return Some((Unique::Index(place), pairs.collect()));
            }
            continue;
        }
        let pairs: Option<Vec<_>> = columns
            .iter()
            .zip(parts)
            .map(|(column, part)| {
                let own = parent.columns.get(*column)?;
                let same =
                    collation(part.collation.as_deref()) == collation(own.collation.as_deref());
                let at = named.iter().position(|named| named == column)?;
                let child = key.columns.get(at).copied()?;
                same.then_some((child, *column))
            })
            .collect();
        if let Some(pairs) = pairs {
            return Some((Unique::Index(place), pairs));
        }
    }
    None
}

/// Whether a row can make another go, by a conflict.
pub(crate) fn replaces(table: &Table, conflict: Option<Conflict>) -> bool {
    match conflict {
        Some(conflict) => conflict == Conflict::Replace,
        None => {
            table.rowid_conflict == Some(Conflict::Replace)
                || table
                    .indexes
                    .iter()
                    .any(|index| index.conflict == Some(Conflict::Replace))
        }
    }
}

impl<'a> Resolver<'a> {
    /// Notes the foreign keys that matter when rows of a table change, and what
    /// changes with them.
    pub(super) fn keys(&self, table: &'a Arc<Table>, change: Change) -> Result<()> {
        if self.limits.foreign_keys == ForeignKeys::Off || self.purpose == Purpose::Names {
            return Ok(());
        }
        let mut seen = BTreeSet::new();
        let mut waiting = vec![(table, change)];
        while let Some((table, change)) = waiting.pop() {
            self.spend(1)?;
            if !seen.insert((folded(&table.name), change.clone())) {
                continue;
            }
            let change = match change {
                Change::Update(columns) => Change::Update(self.with_generated(table, columns)?),
                change => change,
            };
            for (place, key) in table.foreign_keys.iter().enumerate() {
                let touched = match &change {
                    Change::Insert => true,
                    Change::Delete => false,
                    Change::Update(columns) => key.columns.iter().any(|own| columns.contains(own)),
                };
                if touched {
                    self.link(table, place, |link| link.checked = true)?;
                }
            }
            if change == Change::Insert {
                continue;
            }
            for (child, place) in self.schema.referring(&table.name) {
                self.spend(1)?;
                let Some(key) = child.foreign_keys.get(place) else {
                    continue;
                };
                if let Change::Update(columns) = &change {
                    let named = |column: usize| {
                        let name = table.columns.get(column).map(|column| &column.name);
                        name.is_some_and(|name| {
                            if key.references.is_empty() {
                                table.primary_key().contains(&column)
                            } else {
                                key.references.iter().any(|own| same_name(own, name))
                            }
                        })
                    };
                    if !columns.iter().any(|column| named(*column)) {
                        continue;
                    }
                }
                let deletes = change == Change::Delete;
                let done = self.link(child, place, |link| {
                    link.deletes |= deletes;
                    link.updates |= !deletes;
                });
                match done {
                    Ok(()) => {}
                    // One that makes no sense must not keep a table from being dropped.
                    Err(Error {
                        kind: ErrorKind::Invalid(_),
                        ..
                    }) if self.purpose == Purpose::Drop => continue,
                    Err(error) => return Err(error),
                }
                let act = if deletes {
                    key.on_delete
                } else {
                    key.on_update
                };
                let next = match act {
                    Do::Cascade if deletes => Change::Delete,
                    Do::Cascade | Do::SetNull | Do::SetDefault => {
                        Change::Update(key.columns.iter().copied().collect())
                    }
                    Do::NoAction | Do::Restrict => continue,
                };
                self.allowed(child, &next)?;
                self.writes_to(child, true)?;
                let mut children = None;
                self.link(child, place, |link| children = Some(link.children))?;
                if let Some(children) = children {
                    let fired = self.set_off_by_key(child, children, &next)?;
                    self.link(child, place, |link| {
                        if deletes {
                            link.on_delete = fired;
                        } else {
                            link.on_update = fired;
                        }
                    })?;
                }
                waiting.push((child, next));
            }
        }
        Ok(())
    }

    /// Adds the generated columns that change with others.
    fn with_generated(
        &self,
        table: &Table,
        mut columns: BTreeSet<usize>,
    ) -> Result<BTreeSet<usize>> {
        let tree = table.definition.tree();
        let mut users: Vec<Vec<usize>> = vec![Vec::new(); table.columns.len()];
        for (place, column) in table.columns.iter().enumerate() {
            let Some(generated) = &column.generated else {
                continue;
            };
            let mut left = vec![generated.value.expr];
            while let Some(expr) = left.pop() {
                self.spend(1)?;
                let expr = tree.expr(expr);
                if let Written::Column { column, .. } = expr
                    && let Some(users) = table
                        .column(&column.text)
                        .and_then(|used| users.get_mut(used))
                {
                    users.push(place);
                }
                // There are no queries in them.
                expr.children(&mut |child| {
                    if let Child::Expr(expr) = child {
                        left.push(expr);
                    }
                });
            }
        }
        let mut left: Vec<usize> = columns.iter().copied().collect();
        while let Some(column) = left.pop() {
            for user in users.get(column).into_iter().flatten() {
                if columns.insert(*user) {
                    left.push(*user);
                }
            }
        }
        Ok(columns)
    }

    /// Asks the host whether a foreign key may change rows of its table.
    fn allowed(&self, table: &'a Arc<Table>, change: &Change) -> Result<()> {
        let context = super::Context {
            quiet: false,
            ..self.own(table, None, Rule::Free)
        };
        match change {
            Change::Insert => Ok(()),
            Change::Delete => self.check(context, Action::Delete(&table.name)),
            Change::Update(columns) => columns.iter().try_for_each(|column| {
                let name = table.columns.get(*column).map(|column| &*column.name);
                let action = Action::Update {
                    table: &table.name,
                    column: name.unwrap_or_default(),
                };
                self.check(context, action)
            }),
        }
    }

    /// Notes a foreign key, once.
    pub(super) fn link(
        &self,
        child: &'a Arc<Table>,
        key: usize,
        note: impl FnOnce(&mut Link),
    ) -> Result<()> {
        let same = |link: &Link| link.key == key && link.child.name == child.name;
        let known = self.state.borrow().out.links.iter().position(same);
        let place = match known {
            Some(place) => place,
            None => {
                let link = self.new_link(child, key)?;
                let mut state = self.state.borrow_mut();
                state.out.links.push(link);
                state.out.links.len().saturating_sub(1)
            }
        };
        if let Some(link) = self.state.borrow_mut().out.links.get_mut(place) {
            note(link);
        }
        Ok(())
    }

    /// Notes a foreign key whose parent is gone. Every row that uses it is wrong.
    pub(super) fn link_orphan(&self, child: &'a Arc<Table>, place: usize) -> Result<()> {
        let key = child.foreign_keys.get(place);
        let own = key.map(|key| key.columns.iter().map(|column| (*column, *column)));
        let columns = own.into_iter().flatten().collect();
        let mut link = self.link_between(child, place, child, Unique::Rowid, columns)?;
        link.orphan = true;
        self.state.borrow_mut().out.links.push(link);
        Ok(())
    }

    /// Notes a foreign key whose parent is gone, of rows that referred to it. Their keys
    /// are compared as it did.
    pub(super) fn link_lost(
        &self,
        child: &'a Arc<Table>,
        place: usize,
        parent: &'a Arc<Table>,
    ) -> Result<()> {
        let key = child.foreign_keys.get(place);
        let Some((to, columns)) = key.and_then(|key| key_of(parent, key)) else {
            return self.link_orphan(child, place);
        };
        let mut link = self.link_between(child, place, parent, to, columns)?;
        link.orphan = true;
        self.state.borrow_mut().out.links.push(link);
        Ok(())
    }

    fn new_link(&self, child: &'a Arc<Table>, place: usize) -> Result<Link> {
        let Some(key) = child.foreign_keys.get(place) else {
            return Err(ErrorKind::Internal("a foreign key".to_owned()).into());
        };
        let Some(parent) = self.schema.table(&key.table) else {
            return Err(ErrorKind::NoSuch {
                what: "table",
                name: key.table.as_ref().into(),
            }
            .into());
        };
        let found = match parent.kind {
            TableKind::Stored { .. } => key_of(parent, key),
            TableKind::Virtual { .. } => None,
        };
        let Some((to, columns)) = found else {
            let why = format!(
                "foreign key mismatch - \"{}\" referencing \"{}\"",
                child.name, key.table
            );
            return Err(ErrorKind::Invalid(why).into());
        };
        self.link_between(child, place, parent, to, columns)
    }

    fn link_between(
        &self,
        child: &'a Arc<Table>,
        place: usize,
        parent: &'a Arc<Table>,
        to: Unique,
        columns: Vec<(usize, usize)>,
    ) -> Result<Link> {
        let deferred = child
            .foreign_keys
            .get(place)
            .is_some_and(|key| key.deferred);
        let (of, _) = self.table_scope(parent)?;
        let row = self.row(of, false)?;
        let children = Source {
            kind: SourceKind::Table(Arc::clone(child)),
            indexed: None,
        };
        let names = super::SourceNames::Table(Arc::clone(child));
        let children = self.push_source(children, names)?;
        let mut same = Vec::with_capacity(columns.len());
        for (from, to) in &columns {
            let one = self.push(Expr::Column(row, *to))?;
            let other = self.push(Expr::Column(children, *from))?;
            self.needs(child, *from, true);
            let kinds = (parent.columns.get(*to), child.columns.get(*from));
            let untyped = matches!(kinds, (Some(to), Some(from))
                if to.affinity == Affinity::Text && from.affinity == Affinity::Blob);
            if !untyped {
                same.push(self.push(Expr::Binary(Binary::Equal, one, other))?);
                continue;
            }
            // Between columns of these types nothing is converted, but a 1 refers to a
            // '1' here. So the second is no column, and what an index can find comes in
            // front: the text, or the number that it can be of.
            let binary = kinds.0.and_then(|to| to.collation.as_deref());
            if collation(binary) == collation(None) {
                let value = self.push(Expr::Collate(other, Collation::Binary))?;
                let number = self.push(Expr::Cast(one, Affinity::Numeric))?;
                let list = vec![self.push(Expr::Plus(one))?, self.push(Expr::Plus(number))?];
                same.push(self.push(Expr::InList {
                    negated: false,
                    value,
                    list,
                })?);
            }
            let other = self.push(Expr::Plus(other))?;
            same.push(self.push(Expr::Binary(Binary::Equal, one, other))?);
        }
        Ok(Link {
            child: Arc::clone(child),
            key: place,
            parent: Arc::clone(parent),
            to,
            columns,
            children,
            row,
            of,
            same,
            deferred: deferred || self.limits.foreign_keys == ForeignKeys::Deferred,
            orphan: false,
            checked: false,
            deletes: false,
            updates: false,
            on_delete: Vec::new(),
            on_update: Vec::new(),
        })
    }
}
