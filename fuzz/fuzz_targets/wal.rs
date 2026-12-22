//! Any bytes as a WAL. Its checksums are made right first, or no input would
//! get past them.
#![no_main]

use libfuzzer_sys::fuzz_target;
use otf_sqldb_format::{Checksum, Frame, WalHeader};

fn seal(bytes: &mut [u8], at: usize, sum: Checksum) {
    bytes[at..at + 4].copy_from_slice(&sum.0.to_be_bytes());
    bytes[at + 4..at + 8].copy_from_slice(&sum.1.to_be_bytes());
}

fuzz_target!(|bytes: &[u8]| {
    let _ = WalHeader::parse(bytes);
    let mut bytes = bytes.to_vec();
    if bytes.len() < WalHeader::SIZE {
        return;
    }
    let sum = Checksum::default().over(bytes[3] & 1 == 1, &bytes[..24]);
    seal(&mut bytes, 24, sum);
    let Some(wal) = WalHeader::parse(&bytes) else {
        return;
    };
    let mut previous = wal.checksum;
    let size = wal.page_size as usize + Frame::HEADER;
    for frame in bytes[WalHeader::SIZE..].chunks_mut(size) {
        let _ = wal.frame(previous, frame);
        if frame.len() < size {
            return;
        }
        let sum = previous
            .over(wal.big_endian, &frame[..8])
            .over(wal.big_endian, &frame[Frame::HEADER..]);
        seal(frame, 16, sum);
        match wal.frame(previous, frame) {
            Some(frame) => previous = frame.checksum,
            None => return,
        }
    }
});
