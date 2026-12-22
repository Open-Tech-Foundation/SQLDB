use crate::bytes::{u8_at, u32_at};
use crate::error::{Error, Result};
use crate::page::{PageNumber, lock_byte_page};

/// What refers to a page, as the pointer map of a file with `auto_vacuum` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// It is the root of a tree.
    Root,
    /// It is on the freelist.
    Free,
    /// It is the first overflow page of a cell in this page.
    Cell(PageNumber),
    /// It is the overflow page after this one.
    Overflow(PageNumber),
    /// It is a child of this page.
    Tree(PageNumber),
}

impl Owner {
    /// The page of the pointer map that describes page `number`, which is that
    /// page itself if it belongs to the map. `None` for page 1, which nothing
    /// refers to.
    #[must_use]
    pub fn map_page(number: PageNumber, page_size: u32, usable: u32) -> Option<PageNumber> {
        // A map page, and the pages it has room for.
        let group = usable.checked_div(5)?.checked_add(1)?;
        let before = number.get().checked_sub(2)?;
        let first = before.checked_sub(before.checked_rem(group)?)?;
        let map = PageNumber::new(first.checked_add(2)?)?;
        if lock_byte_page(page_size) == Some(map) {
            return map.checked_add(1);
        }
        Some(map)
    }

    /// Reads what page `map`, whose usable bytes these are, says of a page.
    ///
    /// # Errors
    ///
    /// When it says nothing that can be.
    pub fn read(map: PageNumber, usable: &[u8], number: PageNumber) -> Result<Self> {
        let none = Error::Corrupt("a page missing from the pointer map");
        let index = number.get().checked_sub(map.get()).ok_or(none)?;
        let at = index
            .checked_sub(1)
            .and_then(|index| index.checked_mul(5))
            .and_then(|at| usize::try_from(at).ok())
            .ok_or(none)?;
        let kind = u8_at(usable, at).ok_or(none)?;
        let raw = u32_at(usable, at.saturating_add(1)).ok_or(none)?;
        match (kind, PageNumber::new(raw)) {
            (1, None) => Ok(Self::Root),
            (2, None) => Ok(Self::Free),
            (3, Some(page)) => Ok(Self::Cell(page)),
            (4, Some(page)) => Ok(Self::Overflow(page)),
            (5, Some(page)) => Ok(Self::Tree(page)),
            _ => Err(Error::Corrupt("an impossible entry in the pointer map")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(page: u32) -> PageNumber {
        PageNumber::new(page).unwrap()
    }

    #[test]
    fn where_the_map_pages_are() {
        // 512 usable bytes have room for 102 pages.
        for (page, map) in [(2, 2), (3, 2), (104, 2), (105, 105), (207, 105), (208, 208)] {
            let found = Owner::map_page(number(page), 512, 512);
            assert_eq!(found, Some(number(map)), "{page}");
        }
        assert_eq!(Owner::map_page(number(1), 512, 512), None);
        assert!(Owner::map_page(PageNumber::MAX, 65536, 65536).is_some());
        assert!(Owner::map_page(PageNumber::MAX, 512, 480).is_some());
    }

    #[test]
    fn the_lock_byte_page_is_never_one() {
        // Whichever sizes make them meet, the map moves up by one.
        let mut met = 0;
        for shift in 9..=16 {
            let size = 1_u32 << shift;
            let lock = lock_byte_page(size).unwrap();
            for reserved in 0..32 {
                let next = lock.checked_add(1).unwrap();
                let map = Owner::map_page(lock, size, size.wrapping_sub(reserved)).unwrap();
                assert_ne!(map, lock);
                if map == next {
                    met = u32::wrapping_add(met, 1);
                    let own = Owner::map_page(next, size, size.wrapping_sub(reserved));
                    assert_eq!(own, Some(next));
                }
            }
        }
        assert!(met > 0);
    }

    #[test]
    fn entries() {
        let mut map = vec![0; 512];
        for (index, entry) in [
            [1, 0, 0, 0, 0],
            [2, 0, 0, 0, 0],
            [3, 0, 0, 0, 9],
            [4, 0, 0, 1, 0],
            [5, 0, 0, 0, 7],
            [1, 0, 0, 0, 7],
            [5, 0, 0, 0, 0],
            [6, 0, 0, 0, 1],
        ]
        .iter()
        .enumerate()
        {
            let at = usize::wrapping_mul(index, 5);
            map[at..][..5].copy_from_slice(entry);
        }
        let read = |page| Owner::read(number(105), &map, number(page));
        assert_eq!(read(106), Ok(Owner::Root));
        assert_eq!(read(107), Ok(Owner::Free));
        assert_eq!(read(108), Ok(Owner::Cell(number(9))));
        assert_eq!(read(109), Ok(Owner::Overflow(number(256))));
        assert_eq!(read(110), Ok(Owner::Tree(number(7))));
        for page in [2, 104, 105, 111, 112, 113, 114, 207, 208, u32::MAX] {
            assert!(read(page).is_err(), "{page}");
        }
        assert!(read(110).is_ok() && Owner::read(number(105), &map[..24], number(110)).is_err());
    }
}
