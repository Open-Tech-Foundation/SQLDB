use std::collections::BTreeMap;

use otf_sqldb_format::PageNumber;

/// A set of pages. It takes memory only for those that were added, as a file
/// can claim to have any number.
#[derive(Debug, Default)]
pub(crate) struct PageSet(BTreeMap<u32, [u64; 16]>);

impl PageSet {
    fn place(page: PageNumber) -> (u32, usize, u64) {
        let page = page.get();
        let word = usize::try_from((page >> 6) & 15).unwrap_or_default();
        (page >> 10, word, 1 << (page & 63))
    }

    /// Adds a page. `false` if it was there already.
    pub(crate) fn add(&mut self, page: PageNumber) -> bool {
        let (block, word, bit) = Self::place(page);
        let Some(word) = self.0.entry(block).or_default().get_mut(word) else {
            return false;
        };
        let new = *word & bit == 0;
        *word |= bit;
        new
    }

    pub(crate) fn has(&self, page: PageNumber) -> bool {
        let (block, word, bit) = Self::place(page);
        let word = self.0.get(&block).and_then(|words| words.get(word));
        word.is_some_and(|word| word & bit != 0)
    }

    /// Its pages, in rising order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = PageNumber> {
        self.0.iter().flat_map(|(block, words)| {
            (0..1024_u32).filter_map(move |low| {
                let number = PageNumber::new((block << 10) | low)?;
                let word = words.get(Self::place(number).1)?;
                (word & Self::place(number).2 != 0).then_some(number)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_added() {
        let numbers =
            [1, 63, 64, 1023, 1024, 70_000, u32::MAX].map(|n| PageNumber::new(n).unwrap());
        let mut set = PageSet::default();
        for number in numbers.iter().rev() {
            assert!(!set.has(*number) && set.add(*number) && set.has(*number));
            assert!(!set.add(*number));
        }
        assert_eq!(set.iter().collect::<Vec<_>>(), numbers);
        assert!(!set.has(PageNumber::new(2).unwrap()));
    }
}
