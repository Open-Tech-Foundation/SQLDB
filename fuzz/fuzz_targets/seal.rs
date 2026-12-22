use otf_sqldb_format::Checksum;

/// Writes a checksum where a WAL keeps it.
pub fn seal(bytes: &mut [u8], at: usize, sum: Checksum) {
    bytes[at..at + 4].copy_from_slice(&sum.0.to_be_bytes());
    bytes[at + 4..at + 8].copy_from_slice(&sum.1.to_be_bytes());
}
