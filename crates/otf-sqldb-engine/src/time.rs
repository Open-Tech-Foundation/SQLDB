//! `date()`, `strftime()` and the like, by SQLite's rules: the calendar of today for
//! all time, from the year -4713 to 9999, with milliseconds.

use std::num::Saturating;

use otf_sqldb_syntax::Scanned;

use crate::error::{ErrorKind, Result, invalid};
use crate::format::{Spec, Writer};
use crate::host::Host;
use crate::pattern::before_nul;
use crate::program::Builtin;
use crate::resolved::Fixed;
use crate::value::{OwnedValue, real_of, truncated};

/// It stops at the ends of its range, so that no text can make it overflow.
type N = Saturating<i64>;

const fn n(value: i64) -> N {
    Saturating(value)
}

/// The integer below a real, toward zero.
fn whole(real: f64) -> N {
    n(truncated(real))
}

/// Division, which rounds toward zero. By 0 it gives 0, and there is none by 0 here.
trait Parts {
    fn over(self, part: Self) -> Self;
    /// What is left.
    fn past(self, part: Self) -> Self;
}

impl Parts for N {
    fn over(self, part: Self) -> Self {
        n(self.0.checked_div(part.0).unwrap_or(0))
    }

    fn past(self, part: Self) -> Self {
        n(self.0.checked_rem(part.0).unwrap_or(0))
    }
}

/// A stamp as whole seconds since 1970.
fn epoch(stamp: N) -> N {
    stamp.over(SECOND) - EPOCH.over(SECOND)
}

const SECOND: N = n(1000);
const MINUTE: N = n(60_000);
const HOUR: N = n(3_600_000);
const DAY: N = n(86_400_000);
/// 1970, in milliseconds since noon of day 0.
const EPOCH: N = n(210_866_760_000_000);
/// The end of 9999.
const LAST: N = n(464_269_060_799_999);

/// Where the time and the time zone come from.
pub(crate) struct Clock<'a> {
    pub host: Option<&'a dyn Host>,
    /// The time, once it was asked for: a statement has just one.
    pub now: &'a mut Option<i64>,
    /// The function that asks.
    pub name: &'static str,
    /// Where the result must always be the same.
    pub fixed: Fixed,
}

impl Clock<'_> {
    /// Refuses what differs from time to time or place to place, where that must not be.
    fn may_vary(&self) -> Result<()> {
        let place = match self.fixed {
            Fixed::No => return Ok(()),
            Fixed::Check => "a CHECK constraint",
            Fixed::Generated => "a generated column",
            Fixed::Index => "an index",
        };
        let why = format!("non-deterministic use of {}() in {place}", self.name);
        Err(invalid(&why))
    }

    fn now(&mut self) -> Result<N> {
        self.may_vary()?;
        if self.now.is_none() {
            *self.now = self.host.and_then(Host::now);
        }
        let now = self.now.ok_or_else(|| {
            let why = "the current time: the program gives SQLDB no clock";
            ErrorKind::Unsupported(why.into())
        })?;
        Ok(n(now) + EPOCH)
    }

    /// How many seconds local time is ahead.
    fn offset(&self, at: N) -> Result<N> {
        let offset = self.host.and_then(|host| host.local_offset(at.0));
        offset.map(n).ok_or_else(|| {
            let why = "local time: the program gives SQLDB no time zone";
            ErrorKind::Unsupported(why.into()).into()
        })
    }
}

/// A time, as a day and time, as a number, or as both.
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
struct Moment {
    /// Milliseconds since noon of day 0, a Monday in -4713.
    stamp: N,
    year: N,
    month: N,
    day: N,
    hour: N,
    minute: N,
    /// How many minutes the time is ahead of UTC.
    zone: N,
    seconds: f64,
    /// How many days it is behind the end of its month.
    over: N,
    has_stamp: bool,
    has_day: bool,
    has_time: bool,
    /// `seconds` is a number that was given, of days or of seconds.
    raw: bool,
    failed: bool,
    /// Whether to show milliseconds.
    fine: bool,
    utc: bool,
    local: bool,
}

/// So many digits at the start, as a number between two, and what follows them.
fn number(text: &[u8], count: usize, least: i64, most: i64) -> Option<(N, &[u8])> {
    let (digits, rest) = text.split_at_checked(count)?;
    let mut value = n(0);
    for digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        value = value * n(10) + n(i64::from(digit.wrapping_sub(b'0')));
    }
    (least..=most).contains(&value.0).then_some((value, rest))
}

fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t'..=b'\r')
}

fn without_spaces(text: &[u8]) -> &[u8] {
    let count = text.iter().take_while(|byte| space(**byte)).count();
    text.get(count..).unwrap_or_default()
}

/// `HH:MM`
fn hour_minute(text: &[u8], last: i64) -> Option<(N, N, &[u8])> {
    let (hour, rest) = number(text, 2, 0, last)?;
    let (minute, rest) = number(rest.strip_prefix(b":")?, 2, 0, 59)?;
    Some((hour, minute, rest))
}

/// `-MM-DD`
fn month_day(text: &[u8], least: i64) -> Option<(N, N, &[u8])> {
    let (month, rest) = number(text.strip_prefix(b"-")?, 2, least, 12)?;
    let (day, rest) = number(rest.strip_prefix(b"-")?, 2, least, 31)?;
    Some((month, day, rest))
}

/// A text that is a number, as a whole.
fn real(text: &[u8]) -> Option<f64> {
    let scanned = Scanned::of(text);
    (scanned.number && scanned.whole).then_some(scanned.value)
}

fn days_in(year: N, month: N) -> N {
    match month.0 {
        2 => {
            let by = |every: i64| year.past(n(every)) == n(0);
            let leap = by(4) && (!by(100) || by(400));
            n(if leap { 29 } else { 28 })
        }
        1 | 3 | 5 | 7 | 8 | 10 | 12 => n(31),
        _ => n(30),
    }
}

/// The units of `NNN days`: a name, how many may be added, and how many seconds one has.
const UNITS: [(&str, f32, f64); 6] = [
    ("second", 4.6427e14, 1.0),
    ("minute", 7.7379e12, 60.0),
    ("hour", 1.2897e11, 3600.0),
    ("day", 5_373_485.0, 86_400.0),
    ("month", 176_546.0, 2_592_000.0),
    ("year", 14_713.0, 31_536_000.0),
];

impl Moment {
    fn fail(&mut self) {
        *self = Self {
            failed: true,
            ..Self::default()
        };
    }

    /// `HH:MM`, `HH:MM:SS` or `HH:MM:SS.FFF`, and perhaps a time zone. Says whether that
    /// is all.
    fn read_time(&mut self, text: &[u8], zone: bool) -> bool {
        let Some((hour, minute, mut rest)) = hour_minute(text, 24) else {
            return false;
        };
        let (mut second, mut fraction) = (n(0), 0.0);
        if let Some(after) = rest.strip_prefix(b":") {
            let Some((value, after)) = number(after, 2, 0, 59) else {
                return false;
            };
            (second, rest) = (value, after);
            if let Some(digits) = rest.strip_prefix(b".")
                && digits.first().is_some_and(u8::is_ascii_digit)
            {
                let mut scale = 1.0;
                let count = digits.iter().take_while(|byte| byte.is_ascii_digit());
                let (digits, after) = digits.split_at_checked(count.count()).unwrap_or_default();
                for digit in digits {
                    fraction = fraction * 10.0 + f64::from(digit.wrapping_sub(b'0'));
                    scale *= 10.0;
                }
                // More would round to the next second.
                fraction = f64::min(fraction / scale, 0.999);
                rest = after;
            }
        }
        if hour == n(24) && (minute != n(0) || second != n(0) || fraction != 0.0) {
            return false;
        }
        self.has_stamp = false;
        self.raw = false;
        self.has_time = true;
        self.hour = hour;
        self.minute = minute;
        self.seconds = real_of(second.0) + fraction;
        if !zone && !without_spaces(rest).is_empty() {
            return false;
        }
        self.read_zone(rest)
    }

    /// `+HH:MM`, `-HH:MM`, `Z` or nothing.
    fn read_zone(&mut self, text: &[u8]) -> bool {
        self.zone = n(0);
        let rest = match without_spaces(text) {
            [] => return true,
            [b'z' | b'Z', rest @ ..] => {
                (self.utc, self.local) = (true, false);
                rest
            }
            [sign @ (b'+' | b'-'), rest @ ..] => {
                let Some((hour, minute, rest)) = hour_minute(rest, 14) else {
                    return false;
                };
                let zone = hour * n(60) + minute;
                self.zone = if *sign == b'-' { -zone } else { zone };
                if zone == n(0) {
                    (self.utc, self.local) = (true, false);
                }
                rest
            }
            _ => return false,
        };
        without_spaces(rest).is_empty()
    }

    /// `YYYY-MM-DD`, and perhaps a time.
    fn read_date(&mut self, text: &[u8]) -> bool {
        let (negative, text) = match text.strip_prefix(b"-") {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let date = number(text, 4, 0, 14712).and_then(|(year, rest)| {
            let (month, day, rest) = month_day(rest, 1)?;
            Some((year, month, day, rest))
        });
        let Some((year, mut month, mut day, rest)) = date else {
            return false;
        };
        let mut year = if negative { -year } else { year };
        let between = rest
            .iter()
            .take_while(|byte| space(**byte) || **byte == b'T');
        let rest = rest.get(between.count()..).unwrap_or_default();
        if self.read_time(rest, true) {
            if self.hour == n(24) {
                self.hour = n(0);
                day += n(1);
                let last = days_in(year, month);
                if day > last {
                    day -= last;
                    month += n(1);
                    if month > n(12) {
                        month = n(1);
                        year += n(1);
                    }
                }
            }
        } else if rest.is_empty() {
            self.has_time = false;
        } else {
            return false;
        }
        self.has_stamp = false;
        self.has_day = true;
        (self.year, self.month, self.day) = (year, month, day);
        self.find_over();
        if self.zone != n(0) {
            self.stamp();
        }
        true
    }

    /// Days since noon of day 0, or if it is more, seconds since 1970 for `unixepoch`.
    fn take(&mut self, number: f64) {
        self.seconds = number;
        self.raw = true;
        if (0.0..5_373_484.5).contains(&number) {
            self.stamp = whole(number * 86_400_000.0 + 0.5);
            self.has_stamp = true;
        }
    }

    fn take_now(&mut self, clock: &mut Clock<'_>) -> Result<bool> {
        self.stamp = clock.now()?;
        if self.stamp <= n(0) {
            return Ok(false);
        }
        self.has_stamp = true;
        (self.utc, self.local) = (true, false);
        self.only_stamp();
        Ok(true)
    }

    /// Any text that says a time.
    fn read(&mut self, text: &[u8], clock: &mut Clock<'_>) -> Result<bool> {
        if self.read_date(text) || self.read_time(text, true) {
            return Ok(true);
        }
        if text.eq_ignore_ascii_case(b"now") {
            return self.take_now(clock);
        }
        if let Some(number) = real(text) {
            self.take(number);
            return Ok(true);
        }
        if text.eq_ignore_ascii_case(b"subsec") || text.eq_ignore_ascii_case(b"subsecond") {
            self.fine = true;
            return self.take_now(clock);
        }
        Ok(false)
    }

    /// Finds the number.
    fn stamp(&mut self) {
        if self.has_stamp {
            return;
        }
        let (mut year, mut month, mut day) = (n(2000), n(1), n(1));
        if self.has_day {
            (year, month, day) = (self.year, self.month, self.day);
        } else if self.has_time && self.hour == n(24) {
            self.hour = n(0);
            day = n(2);
        }
        if year < n(-4713) || year > n(9999) || self.raw {
            self.fail();
            return;
        }
        if month <= n(2) {
            year -= n(1);
            month += n(12);
        }
        let century = (year + n(4800)).over(n(100));
        let leaps = n(38) - century + century.over(n(4));
        let years = (n(36525) * (year + n(4716))).over(n(100));
        let months = (n(306_001) * (month + n(1))).over(n(10000));
        let days = real_of((years + months + day + leaps).0) - 1524.5;
        self.stamp = whole(days * 86_400_000.0);
        self.has_stamp = true;
        if self.has_time {
            let seconds = whole(self.seconds * 1000.0 + 0.5);
            self.stamp += self.hour * HOUR + self.minute * MINUTE + seconds;
            if self.zone != n(0) {
                self.stamp -= self.zone * MINUTE;
                self.only_stamp();
                (self.utc, self.local) = (true, false);
            }
        }
    }

    /// Finds how many days it is behind the end of its month.
    fn find_over(&mut self) {
        let last = days_in(self.year, self.month);
        self.over = (self.day - last).max(n(0));
    }

    fn in_range(&self) -> bool {
        (n(0)..=LAST).contains(&self.stamp)
    }

    fn only_stamp(&mut self) {
        self.has_day = false;
        self.has_time = false;
        self.zone = n(0);
    }

    /// Finds the day from the number.
    fn find_day(&mut self) {
        if self.has_day {
            return;
        }
        if !self.has_stamp {
            (self.year, self.month, self.day) = (n(2000), n(1), n(1));
        } else if !self.in_range() {
            self.fail();
            return;
        } else {
            let day = (self.stamp + n(43_200_000)).over(DAY);
            let century = whole((real_of(day.0) + 32044.75) / 36524.25) - n(52);
            let a = day + n(1) + century - (century + n(100)).over(n(4)) + n(25);
            let b = a + n(1524);
            let c = whole((real_of(b.0) - 122.1) / 365.25);
            let d = (n(36525) * (c & n(32767))).over(n(100));
            let e = whole(real_of((b - d).0) / 30.6001);
            let x = whole(30.6001 * real_of(e.0));
            self.day = b - d - x;
            self.month = if e < n(14) { e - n(1) } else { e - n(13) };
            self.year = c - n(if self.month > n(2) { 4716 } else { 4715 });
        }
        self.has_day = true;
    }

    /// Finds the time from the number.
    fn find_time(&mut self) {
        if self.has_time {
            return;
        }
        self.stamp();
        let part = (self.stamp + n(43_200_000)).past(DAY);
        self.seconds = real_of(part.past(MINUTE).0) / 1000.0;
        let minutes = part.over(MINUTE);
        self.minute = minutes.past(n(60));
        self.hour = minutes.over(n(60));
        self.raw = false;
        self.has_time = true;
    }

    fn find_both(&mut self) {
        self.find_day();
        self.find_time();
    }

    /// Moves it from UTC to local time.
    fn make_local(&mut self, clock: &Clock<'_>) -> Result<()> {
        self.stamp();
        if !self.in_range() {
            self.fail();
            return Ok(());
        }
        // Time zones are known from 1970 to 2037. For others SQLite takes a year like
        // it from there.
        let (mut at, mut years) = (self.stamp, n(0));
        if self.stamp < EPOCH || self.stamp > n(213_014_145_600_000) {
            let mut like = *self;
            like.find_both();
            years = n(2000) + like.year.past(n(4)) - like.year;
            like.year += years;
            like.has_stamp = false;
            like.stamp();
            at = like.stamp;
        }
        let seconds = epoch(at);
        let local = seconds + clock.offset(seconds)?;
        let mut there = Self {
            stamp: (local + EPOCH.over(SECOND)) * SECOND,
            has_stamp: true,
            ..Self::default()
        };
        there.find_both();
        let part = real_of(self.stamp.past(SECOND).0) * 0.001;
        *self = Self {
            year: there.year - years,
            seconds: there.seconds + part,
            stamp: self.stamp,
            has_stamp: false,
            over: self.over,
            fine: self.fine,
            utc: self.utc,
            local: self.local,
            ..there
        };
        Ok(())
    }

    /// Moves it from local time to UTC.
    fn make_utc(&mut self, clock: &Clock<'_>) -> Result<()> {
        self.stamp();
        let (wanted, mut guess, mut off) = (self.stamp, self.stamp, n(0));
        // A time that a change of the clock skips is never met. Then the last guess
        // stands, as in SQLite.
        for _ in 0..4 {
            guess -= off;
            let mut there = Self {
                stamp: guess,
                has_stamp: true,
                ..Self::default()
            };
            there.make_local(clock)?;
            if there.failed {
                self.fail();
                return Ok(());
            }
            there.stamp();
            off = there.stamp - wanted;
            if off == n(0) {
                break;
            }
        }
        *self = Self {
            stamp: guess,
            has_stamp: true,
            utc: true,
            fine: self.fine,
            ..Self::default()
        };
        Ok(())
    }

    /// Changes it as a modifier says, the one at `place`. `false` if that is none, or
    /// may not stand there.
    fn modify(&mut self, text: &[u8], place: usize, clock: &Clock<'_>) -> Result<bool> {
        let is = |word: &[u8]| text.eq_ignore_ascii_case(word);
        let after = |start: &[u8]| {
            let (first, rest) = text.split_at_checked(start.len())?;
            first.eq_ignore_ascii_case(start).then_some(rest)
        };
        if text
            .first()
            .is_some_and(|byte| matches!(byte, b'+' | b'-' | b'0'..=b'9'))
        {
            return Ok(self.shift(text));
        }
        if is(b"auto") {
            if place > 1 {
                return Ok(false);
            }
            if !self.raw || self.has_stamp {
                self.raw = false;
            } else if (-210_866_760_000.0..=253_402_300_799.0).contains(&self.seconds) {
                self.take_epoch();
            }
        } else if is(b"unixepoch") {
            let stamp = self.seconds * 1000.0 + real_of(EPOCH.0);
            if place > 1 || !self.raw || !(0.0..464_269_060_800_000.0).contains(&stamp) {
                return Ok(false);
            }
            self.take_epoch();
        } else if is(b"julianday") {
            if place > 1 || !self.has_stamp || !self.raw {
                return Ok(false);
            }
            self.raw = false;
        } else if is(b"ceiling") || is(b"floor") {
            self.stamp();
            if is(b"floor") {
                self.stamp -= self.over * DAY;
            }
            self.over = n(0);
            self.only_stamp();
        } else if is(b"localtime") {
            clock.may_vary()?;
            if !self.local {
                self.make_local(clock)?;
            }
            (self.utc, self.local) = (false, true);
        } else if is(b"utc") {
            clock.may_vary()?;
            if !self.utc {
                self.make_utc(clock)?;
            }
        } else if is(b"subsec") || is(b"subsecond") {
            self.fine = true;
        } else if let Some(unit) = after(b"start of ") {
            return Ok(self.move_to_edge(unit, true));
        } else if let Some(unit) = after(b"end of ") {
            return Ok(self.move_to_edge(unit, false));
        } else if let Some(day) = after(b"weekday ") {
            return Ok(self.move_to_weekday(day));
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// The number was one of seconds since 1970.
    fn take_epoch(&mut self) {
        self.only_stamp();
        self.stamp = whole(self.seconds * 1000.0 + real_of(EPOCH.0) + 0.5);
        self.has_stamp = true;
        self.raw = false;
    }

    /// `start of month` and the like.
    fn move_to_edge(&mut self, unit: &[u8], start: bool) -> bool {
        if !self.has_stamp && !self.has_day && !self.has_time {
            return false;
        }
        self.find_day();
        self.has_time = true;
        (self.hour, self.minute, self.seconds) = if start {
            (n(0), n(0), 0.0)
        } else {
            (n(23), n(59), 59.999)
        };
        self.raw = false;
        self.zone = n(0);
        self.has_stamp = false;
        if unit.eq_ignore_ascii_case(b"month") {
            self.day = if start {
                n(1)
            } else {
                days_in(self.year, self.month)
            };
        } else if unit.eq_ignore_ascii_case(b"year") {
            (self.month, self.day) = if start { (n(1), n(1)) } else { (n(12), n(31)) };
        } else {
            return unit.eq_ignore_ascii_case(b"day");
        }
        self.over = n(0);
        true
    }

    /// To the next day of the week with a number, from 0 for Sunday. With a minus sign to
    /// the last.
    fn move_to_weekday(&mut self, text: &[u8]) -> bool {
        let Some(day) = real(text).filter(|day| day.fract() == 0.0 && day.abs() <= 6.0) else {
            return false;
        };
        self.find_both();
        self.zone = n(0);
        self.has_stamp = false;
        self.stamp();
        let day = whole(day.abs());
        let mut now = (self.stamp + n(129_600_000)).over(DAY).past(n(7));
        if now != day {
            if now > day {
                now -= n(7);
            }
            self.stamp += (day - now) * DAY;
            if text.contains(&b'-') {
                self.stamp -= n(7) * DAY;
            }
        }
        self.only_stamp();
        self.over = n(0);
        true
    }

    /// `±YYYY-MM-DD HH:MM`, `±HH:MM:SS.FFF` or `NNN days`.
    fn shift(&mut self, text: &[u8]) -> bool {
        let back = text.first() == Some(&b'-');
        let signed = matches!(text.first(), Some(b'-' | b'+'));
        let after_sign = text.get(1..).unwrap_or_default();
        let mut end = 1_usize;
        while let Some(byte) = text.get(end) {
            let year = |digits| number(after_sign, digits, 0, 14712).is_some();
            if *byte == b':'
                || space(*byte)
                || *byte == b'-' && (end == 5 && year(4) || end == 6 && year(5))
            {
                break;
            }
            end = end.saturating_add(1);
        }
        let (first, rest) = text.split_at_checked(end).unwrap_or_default();
        let Some(mut amount) = real(first) else {
            return false;
        };
        if rest.first() == Some(&b'-') {
            let years = number(after_sign, end.saturating_sub(1), 0, 14712);
            let date = years.and_then(|(years, rest)| {
                let (months, days, rest) = month_day(rest, 0)?;
                Some((years, months, days, rest))
            });
            let Some((years, months, days, rest)) = date else {
                return false;
            };
            if !signed || months >= n(12) || days >= n(31) {
                return false;
            }
            self.find_both();
            self.has_stamp = false;
            let sign = n(if back { -1 } else { 1 });
            self.year += sign * years;
            self.add_months(sign * months);
            self.stamp();
            self.has_time = false;
            self.has_day = false;
            self.stamp += sign * days * DAY;
            return match rest {
                [] => true,
                [first, time @ ..] if space(*first) && hour_minute(time, 24).is_some() => {
                    self.add_time(time, back)
                }
                _ => false,
            };
        }
        if rest.first() == Some(&b':') {
            let time = if signed { after_sign } else { text };
            let done = self.add_time(time, back);
            if done {
                self.over = n(0);
            }
            return done;
        }
        let unit = without_spaces(rest);
        if !(3..=10).contains(&unit.len()) {
            return false;
        }
        let unit = match unit.split_last() {
            Some((b's' | b'S', rest)) => rest,
            _ => unit,
        };
        self.stamp();
        let half = if amount < 0.0 { -0.5 } else { 0.5 };
        self.over = n(0);
        let found = UNITS.iter().find(|(name, most, _)| {
            unit.eq_ignore_ascii_case(name.as_bytes()) && amount.abs() < f64::from(*most)
        });
        if let Some((name, _, seconds)) = found {
            if matches!(*name, "month" | "year") {
                let count = whole(amount);
                self.find_both();
                if *name == "month" {
                    self.add_months(count);
                } else {
                    self.year += count;
                    self.find_over();
                }
                self.has_stamp = false;
                amount -= real_of(count.0);
            }
            self.stamp();
            self.stamp += whole(amount * 1000.0 * seconds + half);
        }
        self.only_stamp();
        found.is_some()
    }

    fn add_months(&mut self, months: N) {
        self.month += months;
        let from = if self.month > n(0) { 1 } else { 12 };
        let years = (self.month - n(from)).over(n(12));
        self.year += years;
        self.month -= years * n(12);
        self.find_over();
    }

    /// Adds `HH:MM:SS.FFF`, or takes it away.
    fn add_time(&mut self, text: &[u8], back: bool) -> bool {
        let mut time = Self::default();
        if !time.read_time(text, false) {
            return false;
        }
        let day = time.hour == n(24);
        time.stamp();
        let mut shift = (time.stamp - n(43_200_000)).past(DAY);
        if day {
            shift += DAY;
        }
        self.stamp();
        self.only_stamp();
        self.stamp += if back { -shift } else { shift };
        true
    }

    /// Days since the start of its year.
    fn day_of_year(&self) -> N {
        let mut first = *self;
        first.has_stamp = false;
        (first.month, first.day) = (n(1), n(1));
        first.stamp();
        (self.stamp - first.stamp + n(43_200_000)).over(DAY)
    }

    /// 0 for Monday.
    fn after_monday(&self) -> N {
        (self.stamp + n(43_200_000)).over(DAY).past(n(7))
    }

    /// 0 for Sunday.
    fn after_sunday(&self) -> N {
        (self.stamp + n(129_600_000)).over(DAY).past(n(7))
    }

    /// The Thursday of its week, which decides the year that the week belongs to.
    fn thursday(&self) -> Self {
        let mut day = *self;
        day.stamp += (n(3) - self.after_monday()) * DAY;
        day.has_day = false;
        day.find_day();
        day
    }

    fn date(&self) -> String {
        format!("{}-{:02}-{:02}", year(self.year), self.month, self.day)
    }

    fn time(&self) -> String {
        let (hour, minute) = (self.hour, self.minute);
        if self.fine {
            let part = whole(1000.0 * self.seconds + 0.5);
            let (second, part) = (part.over(SECOND), part.past(SECOND));
            return format!("{hour:02}:{minute:02}:{second:02}.{part:03}");
        }
        format!("{hour:02}:{minute:02}:{:02}", whole(self.seconds))
    }

    /// Seconds since 1970.
    fn epoch(&self) -> f64 {
        real_of((self.stamp - EPOCH).0) / 1000.0
    }

    /// Writes it as the letters of a format say. `None` if it has one that means nothing.
    fn write(&self, format: &[u8], most: usize) -> Result<Option<Vec<u8>>> {
        let mut out = Writer::new(most);
        let mut parts = format.split(|byte| *byte == b'%');
        out.push(parts.next().unwrap_or_default())?;
        // `%%` splits into an empty part and one that is not.
        while let Some(part) = parts.next() {
            let Some((letter, rest)) = part.split_first() else {
                let Some(rest) = parts.next() else {
                    return Ok(None);
                };
                out.push(b"%")?;
                out.push(rest)?;
                continue;
            };
            let twelve = match self.hour.0 {
                0 => 12,
                hour @ 13.. => hour.saturating_sub(12),
                hour => hour,
            };
            let second = whole(self.seconds);
            let week = |after: N| (self.day_of_year() - after + n(7)).over(n(7));
            let text = match letter {
                b'd' => format!("{:02}", self.day),
                b'e' => format!("{:2}", self.day),
                b'f' => fixed(self.seconds.min(59.999), 3, 6)?,
                b'F' => self.date(),
                b'G' => year(self.thursday().year),
                b'g' => format!("{:02}", self.thursday().year.0.unsigned_abs() % 100),
                b'H' => format!("{:02}", self.hour),
                b'k' => format!("{:2}", self.hour),
                b'I' => format!("{twelve:02}"),
                b'l' => format!("{twelve:2}"),
                b'j' => format!("{:03}", self.day_of_year() + n(1)),
                b'J' => {
                    let spec = Spec {
                        precision: Some(16),
                        ..Spec::default()
                    };
                    written(b'g', real_of(self.stamp.0) / 86_400_000.0, spec)?
                }
                b'm' => format!("{:02}", self.month),
                b'M' => format!("{:02}", self.minute),
                b'p' => if self.hour >= n(12) { "PM" } else { "AM" }.to_owned(),
                b'P' => if self.hour >= n(12) { "pm" } else { "am" }.to_owned(),
                b'R' => format!("{:02}:{:02}", self.hour, self.minute),
                b's' if self.fine => fixed(self.epoch(), 3, 0)?,
                b's' => epoch(self.stamp).to_string(),
                b'S' => format!("{second:02}"),
                b'T' => format!("{:02}:{:02}:{second:02}", self.hour, self.minute),
                b'u' => match self.after_sunday().0 {
                    0 => "7".to_owned(),
                    day => day.to_string(),
                },
                b'w' => self.after_sunday().to_string(),
                b'U' => format!("{:02}", week(self.after_sunday())),
                b'W' => format!("{:02}", week(self.after_monday())),
                b'V' => {
                    let day = self.thursday().day_of_year();
                    format!("{:02}", day.over(n(7)) + n(1))
                }
                b'Y' => year(self.year),
                _ => return Ok(None),
            };
            out.push(text.as_bytes())?;
            out.push(rest)?;
        }
        Ok(Some(out.finish()))
    }
}

/// A year with four digits, and a sign if it is negative.
fn year(year: N) -> String {
    let sign = if year < n(0) { "-" } else { "" };
    format!("{sign}{:04}", year.0.unsigned_abs())
}

fn written(letter: u8, value: f64, spec: Spec) -> Result<String> {
    let mut out = Writer::new(1000);
    out.real(letter, value, spec)?;
    Ok(String::from_utf8_lossy(&out.finish()).into_owned())
}

/// A real with so many digits behind the point, and zeros in front up to a width.
fn fixed(value: f64, digits: i64, width: i64) -> Result<String> {
    let spec = Spec {
        zeros: true,
        precision: Some(digits),
        width,
        ..Spec::default()
    };
    written(b'f', value, spec)
}

/// The time that a function's arguments say: one, and what to change about it. `None` if
/// they say none.
fn moment(arguments: &[OwnedValue], clock: &mut Clock<'_>) -> Result<Option<Moment>> {
    let mut own = Moment::default();
    let Some((first, modifiers)) = arguments.split_first() else {
        return Ok(own.take_now(clock)?.then_some(own));
    };
    match first {
        OwnedValue::Null => return Ok(None),
        OwnedValue::Integer(_) | OwnedValue::Real(_) => own.take(first.as_real()),
        OwnedValue::Text(text) | OwnedValue::Blob(text) => {
            if !own.read(before_nul(text), clock)? {
                return Ok(None);
            }
        }
    }
    for (modifier, place) in modifiers.iter().zip(1..) {
        if *modifier == OwnedValue::Null {
            return Ok(None);
        }
        let text = modifier.clone().into_bytes();
        if !own.modify(before_nul(&text), place, clock)? || own.failed {
            return Ok(None);
        }
    }
    own.stamp();
    if own.failed || !own.in_range() {
        return Ok(None);
    }
    if own.has_day && own.day > n(28) {
        // It may be a day that the month does not have.
        own.has_day = false;
    }
    Ok(Some(own))
}

/// `timediff()`: what to add to the second time to get the first.
fn difference(mut one: Moment, mut two: Moment) -> String {
    one.find_both();
    two.find_both();
    let ahead = one.stamp >= two.stamp;
    let sign = n(if ahead { 1 } else { -1 });
    let mut years = sign * (one.year - two.year);
    if years != n(0) {
        two.year = one.year;
        two.has_stamp = false;
        two.stamp();
    }
    let mut months = sign * (one.month - two.month);
    if months < n(0) {
        years -= n(1);
        months += n(12);
    }
    if months != n(0) {
        two.month = one.month;
        two.has_stamp = false;
        two.stamp();
    }
    while if ahead {
        one.stamp < two.stamp
    } else {
        one.stamp > two.stamp
    } {
        months -= n(1);
        if months < n(0) {
            months = n(11);
            years -= n(1);
        }
        two.month -= sign;
        if two.month < n(1) {
            two.month = n(12);
            two.year -= n(1);
        } else if two.month > n(12) {
            two.month = n(1);
            two.year += n(1);
        }
        two.has_stamp = false;
        two.stamp();
    }
    // The days and the time, as those of a month that starts the calendar.
    one.stamp = sign * (one.stamp - two.stamp) + n(148_699_540_800_000);
    one.only_stamp();
    one.find_both();
    one.fine = true;
    let sign = if ahead { '+' } else { '-' };
    let days = one.day - n(1);
    format!("{sign}{years:04}-{months:02}-{days:02} {}", one.time())
}

/// Calls a function of times.
pub(crate) fn call(
    function: Builtin,
    arguments: &[OwnedValue],
    most: usize,
    clock: &mut Clock<'_>,
) -> Result<OwnedValue> {
    if function == Builtin::TimeDiff {
        let (one, two) = arguments.split_at_checked(1).unwrap_or_default();
        let (Some(one), Some(two)) = (moment(one, clock)?, moment(two, clock)?) else {
            return Ok(OwnedValue::Null);
        };
        return Ok(OwnedValue::text(&difference(one, two)));
    }
    let (format, arguments) = match (function, arguments.split_first()) {
        (Builtin::Strftime, None | Some((OwnedValue::Null, _))) => return Ok(OwnedValue::Null),
        (Builtin::Strftime, Some((format, rest))) => (Some(format.clone().into_bytes()), rest),
        _ => (None, arguments),
    };
    let Some(mut moment) = moment(arguments, clock)? else {
        return Ok(OwnedValue::Null);
    };
    moment.stamp();
    if function == Builtin::JulianDay {
        return Ok(OwnedValue::real(real_of(moment.stamp.0) / 86_400_000.0));
    }
    if function == Builtin::UnixEpoch {
        if moment.fine {
            return Ok(OwnedValue::real(moment.epoch()));
        }
        let seconds = epoch(moment.stamp);
        return Ok(OwnedValue::Integer(seconds.0));
    }
    moment.find_both();
    Ok(match (function, format) {
        (Builtin::Date, _) => OwnedValue::text(&moment.date()),
        (Builtin::Time, _) => OwnedValue::text(&moment.time()),
        (Builtin::Strftime, Some(format)) => {
            let text = moment.write(before_nul(&format), most)?;
            text.map_or(OwnedValue::Null, |text| OwnedValue::Text(text.into()))
        }
        _ => OwnedValue::text(&format!("{} {}", moment.date(), moment.time())),
    })
}
