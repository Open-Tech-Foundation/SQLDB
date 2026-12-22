//! Small databases made by hand.
// Each test file uses its own part of this.
#![allow(dead_code)]

use otf_sqldb_format::PageNumber;
use otf_sqldb_storage::{MemoryStorage, Role, Storage};

pub const SIZE: usize = 512;

pub fn number(page: u32) -> PageNumber {
    PageNumber::new(page).unwrap()
}

/// A B-tree page with these cells. `right` makes it an interior one.
pub fn page(flag: u8, cells: &[Vec<u8>], right: Option<u32>) -> Vec<u8> {
    let mut bytes = vec![0; SIZE];
    bytes[0] = flag;
    bytes[3..5].copy_from_slice(&u16::try_from(cells.len()).unwrap().to_be_bytes());
    let mut pointer = 8;
    if let Some(right) = right {
        bytes[8..12].copy_from_slice(&right.to_be_bytes());
        pointer = 12;
    }
    let mut at = SIZE;
    for cell in cells {
        at -= cell.len().max(4);
        bytes[at..at + cell.len()].copy_from_slice(cell);
        bytes[pointer..pointer + 2].copy_from_slice(&u16::try_from(at).unwrap().to_be_bytes());
        pointer += 2;
    }
    bytes[5..7].copy_from_slice(&u16::try_from(at).unwrap().to_be_bytes());
    bytes
}

/// A table leaf whose rows each hold their own number.
pub fn rows(numbers: &[u8]) -> Vec<u8> {
    let cells: Vec<_> = numbers.iter().map(|n| vec![3, *n, 2, 1, *n]).collect();
    page(13, &cells, None)
}

/// A table page: children with the largest row in each, and the right one.
pub fn tables(children: &[(u8, u8)], right: u32) -> Vec<u8> {
    let cell = |(child, row): &(u8, u8)| vec![0, 0, 0, *child, *row];
    page(
        5,
        &children.iter().map(cell).collect::<Vec<_>>(),
        Some(right),
    )
}

pub fn entries(numbers: &[u8]) -> Vec<u8> {
    let cells: Vec<_> = numbers.iter().map(|n| vec![3, 2, 1, *n]).collect();
    page(10, &cells, None)
}

pub fn indexes(children: &[(u8, u8)], right: u32) -> Vec<u8> {
    let cell = |(child, n): &(u8, u8)| vec![0, 0, 0, *child, 3, 2, 1, *n];
    page(
        2,
        &children.iter().map(cell).collect::<Vec<_>>(),
        Some(right),
    )
}

/// A database of these pages, the first of which is page 2.
pub fn storage(pages: &[Vec<u8>]) -> MemoryStorage {
    let mut first = vec![0; SIZE];
    first[..16].copy_from_slice(b"SQLite format 3\0");
    first[16..24].copy_from_slice(&[2, 0, 1, 1, 0, 64, 32, 32]);
    first[31] = u8::try_from(pages.len() + 1).unwrap();
    first[47] = 4;
    first[59] = 1;
    first[100] = 13;
    first[105] = 2;
    let storage = MemoryStorage::new();
    let bytes = [&[first], pages].concat().concat();
    storage.write(Role::Database, 0, &bytes).unwrap();
    storage
}
