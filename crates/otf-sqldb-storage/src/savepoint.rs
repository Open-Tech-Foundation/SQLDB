use std::collections::BTreeMap;

use otf_sqldb_format::PageNumber;

use crate::cache::PageRef;
use crate::changes::Changes;
use crate::database::Tail;
use crate::{Error, Result, Storage};

/// A state of a transaction that it can go back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Savepoint(usize);

/// What a page was at a savepoint.
#[derive(Debug)]
pub(crate) enum Old {
    /// Not changed by the transaction.
    Base,
    /// Changed, and in memory.
    Page(PageRef),
    /// Changed, and here in the WAL.
    Written(u64),
}

/// What it takes to go back to a savepoint.
#[derive(Debug)]
pub(crate) struct Layer {
    /// The pages that changed since, or were moved to the WAL. Not those that
    /// a later savepoint knows of.
    pub(crate) old: BTreeMap<PageNumber, Old>,
    /// Frames before this are needed, so they cannot be written over.
    pub(crate) tail: Option<Tail>,
    start: Option<Tail>,
    overwritten: bool,
    pages: u32,
    first_trunk: Option<PageNumber>,
    free_pages: u32,
}

impl<S: Storage> Changes<S> {
    /// Remembers this state, to go back to if what follows fails.
    ///
    /// # Errors
    ///
    /// When a change was left half done, or changes had to be moved to the WAL
    /// and could not.
    pub fn savepoint(&mut self) -> Result<Savepoint> {
        self.sound()?;
        // Now, as after this it could not write over frames it wrote before.
        self.spill_over(1)?;
        let spill = self.spill.as_ref();
        self.layers.push(Layer {
            old: BTreeMap::new(),
            tail: spill.and_then(|spill| spill.tail.clone()),
            start: spill.and_then(|spill| spill.start.clone()),
            overwritten: spill.is_some_and(|spill| spill.overwritten),
            pages: self.pages,
            first_trunk: self.first_trunk,
            free_pages: self.free_pages,
        });
        Ok(Savepoint(self.layers.len()))
    }

    /// Undoes everything since a savepoint, which stays. Later ones are gone.
    /// Also after a change that was left half done.
    ///
    /// # Errors
    ///
    /// When there is no such savepoint, or changes could not be moved to the WAL:
    /// then the transaction cannot go on.
    pub fn roll_back(&mut self, to: Savepoint) -> Result<()> {
        if self.lost {
            return Err(Error::Broken);
        }
        self.known(to)?;
        while self.layers.len() >= to.0
            && let Some(layer) = self.layers.pop()
        {
            for (number, old) in layer.old {
                self.changed.remove(&number);
                let written = self.spill.as_mut().map(|spill| &mut spill.written);
                match (old, written) {
                    (Old::Written(at), Some(written)) => {
                        written.insert(number, at);
                    }
                    (Old::Page(page), written) => {
                        self.changed.insert(number, page);
                        // If it was in the WAL too, that is told by the layer
                        // in which it was changed there, or no longer matters.
                        if let Some(written) = written {
                            let floor = layer.tail.as_ref().map_or(0, |tail| tail.at);
                            if written.get(&number).is_some_and(|at| *at >= floor) {
                                written.remove(&number);
                            }
                        }
                    }
                    (Old::Base, Some(written)) => {
                        written.remove(&number);
                    }
                    (Old::Base | Old::Written(_), None) => {}
                }
            }
            if let Some(spill) = &mut self.spill {
                spill.tail.clone_from(&layer.tail);
                spill.start.clone_from(&layer.start);
                spill.overwritten = layer.overwritten;
            }
            self.pages = layer.pages;
            self.first_trunk = layer.first_trunk;
            self.free_pages = layer.free_pages;
            if self.layers.len() < to.0 {
                self.layers.push(Layer {
                    old: BTreeMap::new(),
                    ..layer
                });
                break;
            }
        }
        self.broken = false;
        Ok(())
    }

    /// Forgets a savepoint and all later ones. What changed since stays.
    ///
    /// # Errors
    ///
    /// When there is no such savepoint.
    pub fn release(&mut self, savepoint: Savepoint) -> Result<()> {
        self.known(savepoint)?;
        while self.layers.len() >= savepoint.0
            && let Some(layer) = self.layers.pop()
        {
            if let Some(before) = self.layers.last_mut() {
                for (number, old) in layer.old {
                    before.old.entry(number).or_insert(old);
                }
            }
        }
        Ok(())
    }

    fn known(&self, savepoint: Savepoint) -> Result<()> {
        if savepoint.0 == 0 || savepoint.0 > self.layers.len() {
            return Err(Error::Unsupported("a savepoint that is gone"));
        }
        Ok(())
    }

    /// Notes what a page is, before it changes.
    pub(crate) fn remember(&mut self, number: PageNumber) {
        let Some(layer) = self.layers.last_mut() else {
            return;
        };
        let (changed, spill) = (&self.changed, &self.spill);
        layer.old.entry(number).or_insert_with(|| {
            let at = || spill.as_ref()?.written.get(&number).copied();
            match changed.get(&number) {
                Some(page) => Old::Page(page.clone()),
                None => at().map_or(Old::Base, Old::Written),
            }
        });
    }
}
