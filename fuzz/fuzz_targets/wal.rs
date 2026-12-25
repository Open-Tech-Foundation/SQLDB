//! Any bytes as a WAL. Its checksums are made right first, or no input would
//! get past them.
//!
//! An input reaches this if a frame is accepted.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::{Checksum, Frame, WalHeader};
use otf_sqldb_fuzz::count;

mod seal;
use seal::seal;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let _ = WalHeader::parse(bytes);
    let mut bytes = bytes.to_vec();
    if bytes.len() < WalHeader::SIZE {
        return false;
    }
    let sum = Checksum::default().over(bytes[3] & 1 == 1, &bytes[..24]);
    seal(&mut bytes, 24, sum);
    let Ok(Some(wal)) = WalHeader::parse(&bytes) else {
        return false;
    };
    let mut previous = wal.checksum;
    let mut reached = false;
    let size = wal.page_size as usize + Frame::HEADER;
    for frame in bytes[WalHeader::SIZE..].chunks_mut(size) {
        let _ = wal.frame(previous, frame);
        if frame.len() < size {
            return reached;
        }
        let sum = previous
            .over(wal.big_endian, &frame[..8])
            .over(wal.big_endian, &frame[Frame::HEADER..]);
        seal(frame, 16, sum);
        match wal.frame(previous, frame) {
            Some(frame) => previous = frame.checksum,
            None => return reached,
        }
        reached = true;
    }
    reached
}
