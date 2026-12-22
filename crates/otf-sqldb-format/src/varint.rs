//! Variable-length integers: 1 to 9 bytes, seven bits in each of the first
//! eight and all eight of the ninth.

/// The number at the start of `bytes`, and how many bytes it takes. `None` when
/// the bytes end first.
#[must_use]
pub fn read(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0_u64;
    for (&byte, length) in bytes.iter().zip(1..=9) {
        if length == 9 {
            return Some((value << 8 | u64::from(byte), length));
        }
        value = value << 7 | u64::from(byte & 0x7f);
        if byte < 0x80 {
            return Some((value, length));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        for (bytes, value) in [
            (&[0x00][..], 0),
            (&[0x7f], 0x7f),
            (&[0x81, 0x00], 0x80),
            (&[0xff, 0x7f], 0x3fff),
            (&[0x81, 0x80, 0x00], 0x4000),
            (&[0x80, 0x80, 0x01], 1),
            (&[0xff; 8], u64::MAX),
            (&[0xff; 9], u64::MAX),
        ] {
            let expected = (bytes != [0xff; 8]).then_some((value, bytes.len()));
            assert_eq!(read(bytes), expected, "{bytes:02x?}");
        }
        // Bytes after the number are not its business.
        assert_eq!(read(&[0x05, 0xff]), Some((5, 1)));
        assert_eq!(read(&[0xff; 12]), Some((u64::MAX, 9)));
    }

    #[test]
    fn a_number_cut_short_is_none() {
        assert_eq!(read(&[]), None);
        for length in 1..9 {
            assert_eq!(read(&[0x80; 9][..length]), None, "{length}");
        }
    }
}
