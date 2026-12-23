//! Between reals and decimal digits, bit for bit as SQLite does it.
//!
//! SQLite rounds a little less exactly than Rust, and what it makes of a number is
//! stored: a real as text in an index, or a text as a real. So this follows its
//! `sqlite3Fp2Convert10`, `sqlite3Fp10Convert2` and `powerOfTen`, whose tables these
//! are.

/// The first 64 bits of 10⁰ to 10²⁶.
const BASE: [u64; 27] = [
    0x8000_0000_0000_0000,
    0xa000_0000_0000_0000,
    0xc800_0000_0000_0000,
    0xfa00_0000_0000_0000,
    0x9c40_0000_0000_0000,
    0xc350_0000_0000_0000,
    0xf424_0000_0000_0000,
    0x9896_8000_0000_0000,
    0xbebc_2000_0000_0000,
    0xee6b_2800_0000_0000,
    0x9502_f900_0000_0000,
    0xba43_b740_0000_0000,
    0xe8d4_a510_0000_0000,
    0x9184_e72a_0000_0000,
    0xb5e6_20f4_8000_0000,
    0xe35f_a931_a000_0000,
    0x8e1b_c9bf_0400_0000,
    0xb1a2_bc2e_c500_0000,
    0xde0b_6b3a_7640_0000,
    0x8ac7_2304_89e8_0000,
    0xad78_ebc5_ac62_0000,
    0xd8d7_26b7_177a_8000,
    0x8786_7832_6eac_9000,
    0xa968_163f_0a57_b400,
    0xd3c2_1bce_cced_a100,
    0x8459_5161_4014_84a0,
    0xa56f_a5b9_9019_a5c8,
];

/// The first 96 bits of 10⁻³⁵¹, and on by 10²⁷ at a time. In place of 1 is 10⁻¹.
const SCALE: [(u64, u32); 26] = [
    (0x8049_a4ac_0c58_11ae, 0x205b_896d),
    (0xcf42_894a_5dce_35ea, 0x5206_4cad),
    (0xa76c_5823_38ed_2621, 0xaf2a_f2b8),
    (0x873e_4f75_e222_4e68, 0x5a77_44a7),
    (0xda7f_5bf5_9096_6848, 0xaf39_a475),
    (0xb080_392c_c434_9dec, 0xbd8d_794e),
    (0x8e93_8662_882a_f53e, 0x547e_b47b),
    (0xe658_29b3_046b_0afa, 0x0cb4_a5a3),
    (0xba12_1a46_50e4_ddeb, 0x92f3_4d62),
    (0x964e_858c_91ba_2655, 0x3a6a_07f9),
    (0xf2d5_6790_ab41_c2a2, 0xfae2_7299),
    (0xc428_d05a_a475_1e4c, 0xaa97_e14c),
    (0x9e74_d1b7_91e0_7e48, 0x775e_a265),
    (0xcccc_cccc_cccc_cccc, 0xcccc_cccc),
    (0xcecb_8f27_f420_0f3a, 0x0000_0000),
    (0xa70c_3c40_a64e_6c51, 0x9990_90b6),
    (0x86f0_ac99_b4e8_dafd, 0x69a0_28bb),
    (0xda01_ee64_1a70_8de9, 0xe80e_6f48),
    (0xb01a_e745_b101_e9e4, 0x5ec0_5dd0),
    (0x8e41_ade9_fbeb_c27d, 0x1458_8f14),
    (0xe5d3_ef28_2a24_2e81, 0x8f16_68c9),
    (0xb9a7_4a06_37ce_2ee1, 0x6d95_3e2c),
    (0x95f8_3d0a_1fb6_9cd9, 0x4abd_af10),
    (0xf24a_01a7_3cf2_dccf, 0xbc63_3b39),
    (0xc3b8_3581_09e8_4f07, 0x0a86_2f81),
    (0x9e19_db92_b4e3_1ba9, 0x6c07_a2c2),
];

const fn high(value: u128) -> u64 {
    // The upper half always fits.
    #[allow(clippy::cast_possible_truncation)]
    let high = (value >> 64) as u64;
    high
}

/// The 32 bits after the first 64.
const fn middle(value: u128) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    let middle = (value >> 32) as u32;
    middle
}

fn product(left: u64, right: u64) -> u128 {
    u128::from(left).wrapping_mul(u128::from(right))
}

/// The first 64 bits of 10ᵖ, and the 32 after them.
fn power_of_ten(power: i64) -> (u64, u32) {
    let at = |table: usize| SCALE.get(table).copied().unwrap_or_default();
    if power == -1 {
        return at(13);
    }
    let rest = usize::try_from(power.rem_euclid(27)).unwrap_or(0);
    let base = BASE.get(rest).copied().unwrap_or_default();
    if (0..27).contains(&power) {
        return (base, 0);
    }
    let step = power.div_euclid(27).saturating_add(13);
    let (scale, low) = at(usize::try_from(step).unwrap_or(usize::MAX));
    if rest == 0 {
        return (scale, low);
    }
    let sum = product(scale, base).wrapping_add(product(low.into(), base) >> 32);
    let (first, next) = (high(sum), middle(sum));
    if first >> 63 == 0 {
        (first << 1 | u64::from(next >> 31), next << 1 | 1)
    } else {
        (first, next)
    }
}

/// ⌊log₂ 10ᵖ⌋
fn two_from_ten(power: i64) -> i64 {
    power.wrapping_mul(108_853) >> 15
}

/// ⌊log₁₀ 2ᵖ⌋
fn ten_from_two(power: i64) -> i64 {
    power.wrapping_mul(78_913) >> 18
}

/// `digits` × 10^`exponent`, as a real.
#[must_use]
pub fn scaled(digits: u64, exponent: i64) -> f64 {
    if digits == 0 || exponent < -348 {
        return 0.0;
    }
    if exponent > 347 {
        return f64::INFINITY;
    }
    let zeros = i64::from(digits.leading_zeros());
    let power = two_from_ten(exponent);
    let mut e = zeros.wrapping_sub(11).wrapping_sub(power);
    if e >= 1130 {
        return 0.0;
    }
    e = e.min(1074);
    let shift = zeros.wrapping_sub(e).wrapping_sub(power).wrapping_sub(3);
    let shift = u32::try_from(shift).unwrap_or(0).min(63);
    let (mut first, mut next) = power_of_ten(exponent);
    if next != 0 {
        first = first.wrapping_add(1);
        next = !next;
    }
    let aligned = digits << zeros;
    let whole = product(aligned, first);
    let mut top = high(whole);
    let mut sticky = 1;
    if top & (1_u64 << shift).wrapping_sub(1) == 0 {
        let (one, two) = (
            middle(whole),
            high(product(aligned, u64::from(next) << 32)) >> 32,
        );
        let two = u32::try_from(two).unwrap_or(u32::MAX);
        sticky = u64::from(one.wrapping_sub(two) > 1);
        top = top.wrapping_sub(u64::from(one < two));
    }
    let mut value = top >> shift | sticky;
    if value >= (1 << 55) - 2 {
        value = value >> 1 | value & 1;
        e = e.wrapping_sub(1);
    }
    let mut bits = value.wrapping_add(1).wrapping_add(value >> 2 & 1) >> 2;
    if e <= -972 {
        return f64::INFINITY;
    }
    if bits & 1 << 52 != 0 {
        let exponent = u64::try_from(1075_i64.wrapping_sub(e)).unwrap_or(0);
        bits = bits & !(1 << 52) | exponent << 52;
    }
    f64::from_bits(bits)
}

/// The first digits of a real above 0, and the power of ten they are to be multiplied
/// by. `count` is how many, up to 18. It can be one more, and only the 18 are rounded.
#[must_use]
pub fn digits(real: f64, count: u8) -> (u64, i64) {
    let count = i64::from(count.clamp(1, 18));
    let bits = real.to_bits();
    let fraction = bits & ((1 << 52) - 1);
    let exponent = i64::try_from(bits >> 52 & 0x7ff).unwrap_or(0);
    let (fraction, exponent) = if exponent == 0 {
        let zeros = fraction.leading_zeros().min(63);
        (fraction << zeros, (-1074_i64).wrapping_sub(zeros.into()))
    } else {
        (fraction << 11 | 1 << 63, exponent.wrapping_sub(1086))
    };
    let power = count
        .wrapping_sub(1)
        .wrapping_sub(ten_from_two(exponent.wrapping_add(63)));
    let top = high(product(fraction, power_of_ten(power).0));
    let shift = exponent.wrapping_add(two_from_ten(power)).wrapping_add(1);
    let right = |shift: i64| u32::try_from(shift.wrapping_neg()).unwrap_or(0).min(63);
    let digits = if count == 18 {
        let top = top >> right(shift.wrapping_add(1));
        top.wrapping_add(top << 1 & 2) >> 1
    } else {
        top >> right(shift)
    };
    (digits, power.wrapping_neg())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers without a pattern.
    fn numbers() -> impl Iterator<Item = u64> {
        (1_u64..20_000).scan(7_u64, |state, step| {
            *state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(step);
            Some(*state ^ *state >> 29)
        })
    }

    #[test]
    fn digits_make_the_nearest_real() {
        for number in numbers() {
            let exponent = i64::try_from(number % 700).unwrap() - 360;
            let digits = number >> (number % 50);
            let exact: f64 = format!("{digits}e{exponent}").parse().unwrap();
            assert_eq!(scaled(digits, exponent), exact, "{digits}e{exponent}");
        }
        assert_eq!(scaled(5, -324), 5e-324);
        assert_eq!(scaled(u64::MAX, -350), 0.0);
        assert_eq!(scaled(1, 308), 1e308);
        assert_eq!(scaled(2, 308), f64::INFINITY);
        assert_eq!(scaled(1, i64::MIN), 0.0);
        assert_eq!(scaled(1, i64::MAX), f64::INFINITY);
    }

    #[test]
    fn a_real_is_the_same_after_its_digits() {
        let edges = [
            5e-324,
            f64::MIN_POSITIVE,
            f64::MAX,
            1.0,
            0.1,
            9_007_199_254_740_993.0,
        ];
        let reals = numbers().map(|bits| f64::from_bits(bits).abs());
        for real in reals.filter(|real| real.is_normal()).chain(edges) {
            let (digits, exponent) = digits(real, 18);
            assert!(
                (10_u64.pow(17)..10_u64.pow(19)).contains(&digits),
                "{real:e}"
            );
            assert_eq!(scaled(digits, exponent), real, "{real:e}");
        }
    }
}
