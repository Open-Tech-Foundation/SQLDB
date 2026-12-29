//! Variable-length integers: 1 to 9 bytes, seven bits in each of the first
//! eight and all eight of the ninth.

/// The number at the start of `bytes`, and how many bytes it takes. `None` when
/// the bytes end first.
#[must_use]
#[inline]
pub fn read(bytes: &[u8]) -> Option<(u64, usize)> {
    match bytes {
        // Most are this short.
        [byte @ ..0x80, ..] => Some(((*byte).into(), 1)),
        _ => read_long(bytes),
    }
}

fn read_long(bytes: &[u8]) -> Option<(u64, usize)> {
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

/// Adds a number to `bytes`, in as few bytes as it takes.
pub fn write(value: u64, bytes: &mut Vec<u8>) {
    let low = |shift: u32| u8::try_from(value >> shift & 0x7f).unwrap_or_default();
    if value >> 56 != 0 {
        bytes.extend(
            (0..8_u32)
                .rev()
                .map(|place| low(place.saturating_mul(7).saturating_add(8)) | 0x80),
        );
        bytes.extend(value.to_be_bytes().last());
        return;
    }
    let more = (1..8_u32).rev().map(|place| place.saturating_mul(7));
    bytes.extend(
        more.filter(|shift| value >> shift != 0)
            .map(|shift| low(shift) | 0x80),
    );
    bytes.push(low(0));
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
    fn written_numbers() {
        let edges = (0..64).flat_map(|bit| [(1_u64 << bit) - 1, 1 << bit, (1 << bit) + 1]);
        for value in edges.chain([u64::MAX, 0x0123_4567_89ab_cdef]) {
            let mut bytes = Vec::new();
            write(value, &mut bytes);
            assert_eq!(read(&bytes), Some((value, bytes.len())), "{value}");
            let bits = 64 - value.leading_zeros() as usize;
            let expected = if bits > 56 {
                9
            } else {
                bits.div_ceil(7).max(1)
            };
            assert_eq!(bytes.len(), expected, "{value}");
        }
    }

    #[test]
    fn a_number_cut_short_is_none() {
        assert_eq!(read(&[]), None);
        for length in 1..9 {
            assert_eq!(read(&[0x80; 9][..length]), None, "{length}");
        }
    }
}
