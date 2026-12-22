use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use otf_sqldb_format::PageNumber;

/// A page in memory, shared and never changed: whoever holds one keeps seeing
/// what it was. Reads as its usable bytes.
#[derive(Clone)]
pub struct PageRef(Arc<Held>);

struct Held {
    whole: Box<[u8]>,
    usable: usize,
    /// Whether it was found to be a sound B-tree page.
    checked: AtomicBool,
}

impl PageRef {
    /// `usable` is how many of the bytes come before the reserved ones.
    pub(crate) fn new(whole: Vec<u8>, usable: usize) -> Self {
        Self(Arc::new(Held {
            whole: whole.into(),
            usable,
            checked: AtomicBool::new(false),
        }))
    }

    /// The page with its reserved bytes, as it is stored.
    #[must_use]
    pub fn whole(&self) -> &[u8] {
        &self.0.whole
    }

    /// The usable bytes, to be changed. Copies the page if anyone else holds it.
    pub(crate) fn change(&mut self) -> &mut [u8] {
        if Arc::get_mut(&mut self.0).is_none() {
            *self = Self::new(self.0.whole.to_vec(), self.0.usable);
        }
        let Some(held) = Arc::get_mut(&mut self.0) else {
            return &mut [];
        };
        *held.checked.get_mut() = false;
        let usable = held.usable;
        held.whole.get_mut(..usable).unwrap_or_default()
    }

    /// Lets `edit` change the usable bytes of a page, which must stay sound if it
    /// was. Copies the page if anyone else holds it.
    pub(crate) fn edit<E>(
        &mut self,
        edit: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let checked = self.0.checked.load(Ordering::Relaxed);
        edit(self.change())?;
        self.0.checked.store(checked, Ordering::Relaxed);
        Ok(())
    }

    /// Checks the page with `check`, unless it passed before.
    pub(crate) fn check_once<E>(&self, check: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        // It only ever goes from false to true for the same bytes, so a thread
        // that sees it late checks once more.
        if !self.0.checked.load(Ordering::Relaxed) {
            check()?;
            self.0.checked.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Deref for PageRef {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.0.whole.get(..self.0.usable).unwrap_or_default()
    }
}

impl PartialEq for PageRef {
    fn eq(&self, other: &Self) -> bool {
        self.whole() == other.whole()
    }
}

impl Eq for PageRef {}

impl fmt::Debug for PageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a page of {} bytes", self.0.whole.len())
    }
}

/// A page and which version of it: 0 is the one in the database file.
pub(crate) type Key = (PageNumber, u64);

/// The pages read last, up to a limit, by the S3-FIFO rules.
///
/// A new page waits in a short queue. If it is used again there it moves to the
/// main one, and if not it is dropped. So a scan, which uses each page once, only
/// passes through the short queue, and what is used all the time stays. A page
/// that comes back soon after it was dropped goes straight to the main queue.
#[derive(Debug)]
pub(crate) struct Cache {
    limit: usize,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    pages: HashMap<Key, Entry>,
    new: VecDeque<Key>,
    main: VecDeque<Key>,
    /// Dropped from `new` lately: only their keys.
    dropped: VecDeque<Key>,
    remembered: HashSet<Key>,
}

#[derive(Debug)]
struct Entry {
    page: PageRef,
    /// Uses since it was last looked at for removal, up to `MOST_USES`.
    uses: u8,
}

/// So that no page takes more than a few rounds to leave.
const MOST_USES: u8 = 3;

impl Cache {
    /// Holds at most `limit` pages, and at least one.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Losing pages is harmless, and nothing below unwinds.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(&self, key: Key) -> Option<PageRef> {
        let mut state = self.state();
        let entry = state.pages.get_mut(&key)?;
        entry.uses = entry.uses.saturating_add(1).min(MOST_USES);
        Some(entry.page.clone())
    }

    /// Adds a page that was just read. If another thread was faster, gives the
    /// one that is there.
    pub(crate) fn add(&self, key: Key, page: PageRef) -> PageRef {
        let mut state = self.state();
        if let Some(entry) = state.pages.get(&key) {
            return entry.page.clone();
        }
        while state.pages.len() >= self.limit {
            state.remove_one(self.limit);
        }
        if state.remembered.remove(&key) {
            state.main.push_back(key);
        } else {
            state.new.push_back(key);
        }
        let entry = Entry {
            page: page.clone(),
            uses: 0,
        };
        state.pages.insert(key, entry);
        page
    }

    /// Adds a page that was just written, in place of what was there before.
    pub(crate) fn put(&self, key: Key, page: PageRef) {
        if let Some(entry) = self.state().pages.get_mut(&key) {
            entry.page = page;
            return;
        }
        self.add(key, page);
    }

    /// Notes that the database file now holds this version of a page.
    pub(crate) fn moved(&self, (number, version): Key) {
        let mut state = self.state();
        let newest = state.pages.get(&(number, version));
        let newest = newest.map(|entry| entry.page.clone());
        match newest {
            Some(page) => {
                // The other key is never asked for again, and leaves in time.
                if let Some(entry) = state.pages.get_mut(&(number, 0)) {
                    entry.page = page;
                } else {
                    drop(state);
                    self.add((number, 0), page);
                }
            }
            None => state.forget((number, 0)),
        }
    }
}

impl State {
    fn forget(&mut self, key: Key) {
        if self.pages.remove(&key).is_some() {
            self.new.retain(|other| *other != key);
            self.main.retain(|other| *other != key);
        }
    }

    /// Looks at the oldest page of a queue, and removes it or moves it on. After
    /// a few calls one is removed.
    fn remove_one(&mut self, limit: usize) {
        let from_new = self.new.len() > limit / 10 || self.main.is_empty();
        let queue = if from_new {
            &mut self.new
        } else {
            &mut self.main
        };
        let Some(key) = queue.pop_front() else {
            // Never so: every page is in a queue.
            self.pages.clear();
            return;
        };
        if let Some(entry) = self.pages.get_mut(&key)
            && entry.uses > 0
        {
            entry.uses = if from_new {
                0
            } else {
                entry.uses.saturating_sub(1)
            };
            self.main.push_back(key);
            return;
        }
        self.pages.remove(&key);
        if from_new {
            self.dropped.push_back(key);
            self.remembered.insert(key);
            if self.dropped.len() > limit
                && let Some(oldest) = self.dropped.pop_front()
            {
                self.remembered.remove(&oldest);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    fn number(page: u32) -> Key {
        (PageNumber::new(page).unwrap(), 0)
    }

    fn page(mark: u32) -> PageRef {
        PageRef::new(mark.to_be_bytes().to_vec(), 4)
    }

    /// Uses a page as a reader does. Returns whether it was there.
    fn using(cache: &Cache, page_number: u32) -> bool {
        let number = number(page_number);
        if let Some(found) = cache.get(number) {
            assert_eq!(found, page(page_number));
            return true;
        }
        cache.add(number, page(page_number));
        false
    }

    #[test]
    fn an_edited_page_is_as_checked_as_before() {
        let mut page = PageRef::new(vec![0; 8], 8);
        let checks = |page: &PageRef| {
            let mut count = 0;
            let mut check = || {
                count += 1;
                Ok::<_, ()>(())
            };
            page.check_once(&mut check).unwrap();
            count
        };
        let set = |bytes: &mut [u8]| {
            bytes[0] = 1;
            Ok::<_, ()>(())
        };
        page.edit(set).unwrap();
        assert_eq!(checks(&page), 1);
        // Also when it has to be copied.
        let other = page.clone();
        page.edit(set).unwrap();
        assert_eq!(checks(&page), 0);
        // One that failed may be anything.
        assert!(page.edit(|_| Err(())).is_err());
        assert_eq!((checks(&page), checks(&other)), (1, 0));
        page.change();
        assert_eq!(checks(&page), 1);
    }

    #[test]
    fn never_more_than_the_limit() {
        for limit in [0, 1, 2, 9, 10, 100] {
            let cache = Cache::new(limit);
            let mut next = 7_u32;
            for _ in 0..20_000 {
                next = next.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                using(&cache, 1 + (next >> 16) % 300);
                let state = cache.state();
                let held = state.pages.len();
                assert!(held <= limit.max(1));
                assert_eq!(held, state.new.len() + state.main.len());
                assert!(state.dropped.len() <= limit.max(1));
                assert!(state.remembered.len() <= state.dropped.len());
            }
        }
    }

    #[test]
    fn a_scan_does_not_remove_what_is_used() {
        let cache = Cache::new(100);
        for _ in 0..3 {
            for hot in 1..=50 {
                using(&cache, hot);
            }
        }
        for scanned in 1000..11_000 {
            assert!(!using(&cache, scanned));
        }
        let kept = (1..=50).filter(|hot| using(&cache, *hot)).count();
        assert_eq!(kept, 50);
    }

    #[test]
    fn what_is_no_longer_used_leaves() {
        let cache = Cache::new(100);
        for part in 0..5 {
            for _ in 0..8 {
                for hot in 1..=80 {
                    using(&cache, part * 1000 + hot);
                }
            }
            let kept = (1..=80).filter(|hot| using(&cache, part * 1000 + hot));
            assert!(kept.count() >= 75, "{part}");
        }
        assert!(cache.get(number(1)).is_none());
    }

    #[test]
    fn a_page_that_comes_back_soon_stays() {
        let cache = Cache::new(20);
        using(&cache, 1);
        for other in 100..120 {
            using(&cache, other);
        }
        assert!(!using(&cache, 1));
        for other in 200..260 {
            using(&cache, other);
        }
        assert!(using(&cache, 1));
    }

    #[test]
    fn a_change_is_not_seen_by_others() {
        let mut mine = PageRef::new(vec![1, 2, 3, 4], 3);
        let theirs = mine.clone();
        mine.check_once(|| Ok::<_, ()>(())).unwrap();
        mine.change()[0] = 9;
        assert_eq!(
            (mine.whole(), &theirs[..]),
            (&[9, 2, 3, 4][..], &[1, 2, 3][..])
        );
        // Changed, it is to be checked again; theirs is not.
        assert_eq!(mine.check_once(|| Err(5)), Err(5));
        assert_eq!(theirs.check_once(|| Err(5)), Ok(()));
        // Held by no one else, it is changed in place, and checked again too.
        mine.check_once(|| Ok::<_, ()>(())).unwrap();
        let place = mine.whole().as_ptr();
        mine.change()[1] = 8;
        assert_eq!((mine.whole().as_ptr(), &mine[..]), (place, &[9, 8, 3][..]));
        assert_eq!(mine.check_once(|| Err(5)), Err(5));
    }

    #[test]
    fn a_checkpoint_moves_versions() {
        let cache = Cache::new(4);
        let one = number(1);
        let newer = (one.0, 77);
        cache.add(one, page(1));
        cache.add(newer, page(2));
        cache.moved(newer);
        assert_eq!(cache.get(one), Some(page(2)));
        // One that is not here must not leave the old one behind.
        cache.moved((one.0, 99));
        assert_eq!(cache.get(one), None);
        cache.moved(newer);
        assert_eq!(cache.get(one), Some(page(2)));
        let state = cache.state();
        assert_eq!(state.pages.len(), state.new.len() + state.main.len());
    }
}
