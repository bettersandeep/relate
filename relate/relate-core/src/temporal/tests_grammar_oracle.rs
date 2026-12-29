//! Temporal literal grammar against an independent recognizer (verification
//! gate P6, the bug-corpus gap behind B339).
//!
//! The literal parser (`parse_iso`) is checked here against a second reader
//! of the same text, written from the grammar the manual and ISO 8601 state
//! and sharing no code with the engine's parser: a hand-rolled byte scanner
//! per kind that answers accept or reject and, on accept, the field values.
//! A round trip (render, parse, compare) cannot catch a parser that accepts
//! too much: B339 widened the unsigned year field past four digits, and
//! every string it newly accepted still round-tripped. Only a second reader
//! with its own idea of the grammar disagrees on it.
//!
//! Strings come from a fixed-seed proptest: each field is rendered in one of
//! the spellings below from a generated value that is usually in the grammar
//! and sometimes just outside it (a month 00 or 13, a day past the month, a
//! year one digit short or long, a fraction of ten digits, an hour 24, an
//! offset past 18:00). Every string is judged by both readers, which must
//! agree on accept or reject and, on accept, on every field the recognizer
//! reads.
//!
//! The recognizer's grammar (what it accepts; anything else it rejects):
//!
//! * year: four digits, or a sign and one to nine digits (ISO 8601's
//!   expanded year);
//! * date: `Y-MM-DD`, `YYYYMMDD`, `Y-MM`, `YYYYMM`, `YYYY`, week `Y-Www[-D]` and
//!   `YYYYWww[D]`, ordinal `Y-DDD` and `YYYYDDD`; every field in its calendar
//!   range (the day within the month, week 53 only in a 53-week year, the
//!   ordinal within the year's length);
//! * time: `HH[:MM[:SS[.f]]]` and `HH[MM[SS[.f]]]`, one to nine fraction
//!   digits, `HH` 00-23, `MM` and `SS` 00-59;
//! * offset: `Z`, `+HH`, `+HH:MM`, `+HHMM` (and `-`), within +/-18:00;
//! * date-time: a date, `T`, a time, and an offset for `datetime`;
//! * duration: `P` then `nY nM nW nD` and, after `T`, `nH nM nS` (each `n` an
//!   unsigned integer, the seconds with an optional fraction), at least one
//!   component and one after a `T`; and the alternative `PYYYY-MM-DDTHH:MM:SS`.
//!
//! Not covered (the generators draw none): named zones, the pattern grammar,
//! the engine's lenient spellings (single-digit month, day, hour and offset
//! fields, a signed bare year, a signed basic date), leap seconds, and signed
//! durations. An hour of 24 or 25 is drawn: both readers reject it in a time
//! and accept `24` (not `25`) in the alternative duration form, where ISO 8601
//! allows the end-of-day hour; minutes and seconds up to `60` carry over in
//! the alternative duration form (matching live Neo4j 2026.11.0).

use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, RngSeed, TestRng, TestRunner};

use super::*;

/// The recorded case count; the run asserts it executed exactly this many.
const CASES: u32 = 12_000;
/// The fixed seed of the run.
const SEED: u64 = 0x5eed_0339;

// ---- the independent recognizer ------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Date,
    LocalTime,
    Time,
    LocalDateTime,
    DateTime,
    Duration,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Date => "date",
            Kind::LocalTime => "localtime",
            Kind::Time => "time",
            Kind::LocalDateTime => "localdatetime",
            Kind::DateTime => "datetime",
            Kind::Duration => "duration",
        }
    }
}

/// What the recognizer reads out of an accepted string.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Fields {
    date: Option<(i64, u32, u32)>,
    time: Option<(u32, u32, u32, u32)>,
    offset_seconds: Option<i32>,
    duration: Option<(i64, i64, i128)>,
}

/// A cursor over the text's bytes.
struct Scan<'a> {
    s: &'a [u8],
    at: usize,
}

impl<'a> Scan<'a> {
    fn new(s: &'a str) -> Self {
        Scan {
            s: s.as_bytes(),
            at: 0,
        }
    }
    fn peek(&self) -> Option<u8> {
        self.s.get(self.at).copied()
    }
    fn done(&self) -> bool {
        self.at == self.s.len()
    }
    fn eat(&mut self, b: u8) -> bool {
        if self.peek() == Some(b) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    /// Exactly `n` ASCII digits as a number.
    fn digits(&mut self, n: usize) -> Option<u32> {
        let end = self.at.checked_add(n)?;
        let run = self.s.get(self.at..end)?;
        if !run.iter().all(u8::is_ascii_digit) {
            return None;
        }
        self.at = end;
        Some(
            run.iter()
                .fold(0u32, |acc, d| acc * 10 + u32::from(d - b'0')),
        )
    }
    /// A maximal run of ASCII digits.
    fn digit_run(&mut self) -> &'a [u8] {
        let start = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        &self.s[start..self.at]
    }
    fn lookahead_digits(&self, n: usize) -> bool {
        self.s
            .get(self.at..self.at + n)
            .is_some_and(|run| run.iter().all(u8::is_ascii_digit))
    }
}

fn leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn month_len(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if leap(y) {
                29
            } else {
                28
            }
        }
    }
}

/// Days from 0000-03-01-based civil algorithm (Hinnant), the recognizer's
/// own calendar arithmetic: a date as a day number.
fn day_number(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day number (the inverse of [`day_number`]).
fn civil_from_day(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// ISO weekday (Monday = 1) of a day number.
fn iso_weekday(z: i64) -> i64 {
    (z + 3).rem_euclid(7) + 1
}

/// The day number of week 1, day 1 of an ISO week-year: the Monday of the
/// week holding January 4th.
fn week_one_monday(y: i64) -> i64 {
    let jan4 = day_number(y, 1, 4);
    jan4 - (iso_weekday(jan4) - 1)
}

fn weeks_in_year(y: i64) -> u32 {
    ((week_one_monday(y + 1) - week_one_monday(y)) / 7) as u32
}

/// The year field: four digits, or a sign and one to nine digits.
fn year_field(sc: &mut Scan<'_>) -> Option<i64> {
    let sign = match sc.peek() {
        Some(b'+') => Some(1),
        Some(b'-') => Some(-1),
        _ => None,
    };
    if let Some(sign) = sign {
        sc.at += 1;
        let run = sc.digit_run();
        if run.is_empty() || run.len() > 9 {
            return None;
        }
        let n = run.iter().fold(0i64, |a, d| a * 10 + i64::from(d - b'0'));
        Some(sign * n)
    } else {
        sc.digits(4).map(i64::from)
    }
}

/// A date at the cursor; leaves the cursor after it.
fn date_at(sc: &mut Scan<'_>) -> Option<(i64, u32, u32)> {
    let y = year_field(sc)?;
    let signed = sc.s.get(..1).is_some_and(|b| b == b"+" || b == b"-");
    if sc.eat(b'-') {
        if sc.eat(b'W') {
            let w = sc.digits(2)?;
            let d = if sc.eat(b'-') { sc.digits(1)? } else { 1 };
            return week_date(y, w, d);
        }
        // `-MM[-DD]` or the ordinal `-DDD`.
        if sc.lookahead_digits(3) && !sc.s.get(sc.at + 3).is_some_and(|b| *b == b'-') {
            let o = sc.digits(3)?;
            return ordinal_date(y, o);
        }
        let m = sc.digits(2)?;
        if !(1..=12).contains(&m) {
            return None;
        }
        let d = if sc.eat(b'-') { sc.digits(2)? } else { 1 };
        return (1..=month_len(y, m)).contains(&d).then_some((y, m, d));
    }
    // Basic forms and the bare year only exist for the four-digit year.
    if signed {
        return None;
    }
    if sc.eat(b'W') {
        let w = sc.digits(2)?;
        let d = if sc.lookahead_digits(1) {
            sc.digits(1)?
        } else {
            1
        };
        return week_date(y, w, d);
    }
    if sc.lookahead_digits(4) {
        let m = sc.digits(2)?;
        let d = sc.digits(2)?;
        return ((1..=12).contains(&m) && (1..=month_len(y, m)).contains(&d)).then_some((y, m, d));
    }
    if sc.lookahead_digits(3) {
        let o = sc.digits(3)?;
        return ordinal_date(y, o);
    }
    if sc.lookahead_digits(2) {
        // `YYYYMM`: the reference engine reads the compact year-month.
        let m = sc.digits(2)?;
        return (1..=12).contains(&m).then_some((y, m, 1));
    }
    Some((y, 1, 1))
}

fn ordinal_date(y: i64, o: u32) -> Option<(i64, u32, u32)> {
    let len = if leap(y) { 366 } else { 365 };
    (1..=len)
        .contains(&o)
        .then(|| civil_from_day(day_number(y, 1, 1) + i64::from(o) - 1))
}

fn week_date(y: i64, w: u32, d: u32) -> Option<(i64, u32, u32)> {
    ((1..=weeks_in_year(y)).contains(&w) && (1..=7).contains(&d))
        .then(|| civil_from_day(week_one_monday(y) + i64::from(w - 1) * 7 + i64::from(d - 1)))
}

/// A time at the cursor: `(h, m, s, nanos)`.
fn time_at(sc: &mut Scan<'_>) -> Option<(u32, u32, u32, u32)> {
    let h = sc.digits(2)?;
    let mut parts = (h, 0, 0, 0);
    let extended = sc.peek() == Some(b':');
    if extended {
        sc.eat(b':');
        parts.1 = sc.digits(2)?;
        if sc.eat(b':') {
            parts.2 = sc.digits(2)?;
            parts.3 = fraction(sc)?;
        }
    } else if sc.lookahead_digits(2) {
        parts.1 = sc.digits(2)?;
        if sc.lookahead_digits(2) {
            parts.2 = sc.digits(2)?;
            parts.3 = fraction(sc)?;
        }
    }
    (parts.0 < 24 && parts.1 < 60 && parts.2 < 60).then_some(parts)
}

/// An optional `.f` with one to nine digits, as nanoseconds.
fn fraction(sc: &mut Scan<'_>) -> Option<u32> {
    if !sc.eat(b'.') {
        return Some(0);
    }
    let run = sc.digit_run();
    if run.is_empty() || run.len() > 9 {
        return None;
    }
    let mut n = run.iter().fold(0u32, |a, d| a * 10 + u32::from(d - b'0'));
    for _ in run.len()..9 {
        n *= 10;
    }
    Some(n)
}

/// An offset at the cursor, in seconds.
fn offset_at(sc: &mut Scan<'_>) -> Option<i32> {
    if sc.eat(b'Z') {
        return Some(0);
    }
    let sign = match sc.peek() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return None,
    };
    sc.at += 1;
    let h = sc.digits(2)?;
    // `+HH:MM`, `+HHMM` or `+HH`: a colon is followed by its two minute
    // digits; without one the minutes may follow bare.
    let m = if sc.eat(b':') || sc.lookahead_digits(2) {
        sc.digits(2)?
    } else {
        0
    };
    let total = h * 3600 + m * 60;
    (m < 60 && total <= 18 * 3600).then_some(sign * total as i32)
}

/// The alternative `PYYYY-MM-DDTHH:MM:SS` duration spelling (hours 0..=24,
/// minutes and seconds 0..=60, matching Neo4j 2026.11.0).
fn datetime_style_duration_text(sc: &mut Scan<'_>) -> Option<(i64, i64, i128)> {
    let y = i64::from(sc.digits(4)?);
    sc.eat(b'-').then_some(())?;
    let mo = i64::from(sc.digits(2)?);
    sc.eat(b'-').then_some(())?;
    let d = i64::from(sc.digits(2)?);
    if !sc.eat(b'T') {
        return None;
    }
    let h = i128::from(sc.digits(2)?);
    sc.eat(b':').then_some(())?;
    let mi = i128::from(sc.digits(2)?);
    sc.eat(b':').then_some(())?;
    let se = i128::from(sc.digits(2)?);
    let nanos = i128::from(fraction(sc)?);
    let ok = sc.done() && mo <= 12 && d <= 31 && h <= 24 && mi <= 60 && se <= 60;
    ok.then_some((
        y * 12 + mo,
        d,
        ((h * 60 + mi) * 60 + se) * 1_000_000_000 + nanos,
    ))
}

fn duration_text(s: &str) -> Option<(i64, i64, i128)> {
    let mut sc = Scan::new(s);
    if !sc.eat(b'P') {
        return None;
    }
    // The alternative `PYYYY-MM-DDTHH:MM:SS` spelling.
    if sc.lookahead_digits(4) && sc.s.get(sc.at + 4) == Some(&b'-') {
        return datetime_style_duration_text(&mut sc);
    }
    let (mut months, mut days, mut nanos) = (0i64, 0i64, 0i128);
    let mut any = false;
    let mut in_time = false;
    let mut time_any = false;
    let mut last_rank = 0u8;
    while !sc.done() {
        if !in_time && sc.eat(b'T') {
            in_time = true;
            last_rank = 0;
            continue;
        }
        let run = sc.digit_run();
        if run.is_empty() || run.len() > 15 {
            return None;
        }
        let whole = run.iter().fold(0i128, |a, d| a * 10 + i128::from(d - b'0'));
        let frac_nanos = if in_time && sc.peek() == Some(b'.') {
            i128::from(fraction(&mut sc)?)
        } else {
            0
        };
        let designator = sc.peek()?;
        sc.at += 1;
        let rank = match (in_time, designator) {
            (false, b'Y') => 1,
            (false, b'M') => 2,
            (false, b'W') => 3,
            (false, b'D') => 4,
            (true, b'H') => 1,
            (true, b'M') => 2,
            (true, b'S') => 3,
            _ => return None,
        };
        if rank <= last_rank || (frac_nanos != 0 && !(in_time && designator == b'S')) {
            return None;
        }
        last_rank = rank;
        any = true;
        match (in_time, designator) {
            (false, b'Y') => months += 12 * i64::try_from(whole).ok()?,
            (false, b'M') => months += i64::try_from(whole).ok()?,
            (false, b'W') => days += 7 * i64::try_from(whole).ok()?,
            (false, b'D') => days += i64::try_from(whole).ok()?,
            (true, b'H') => nanos += whole * 3_600_000_000_000,
            (true, b'M') => nanos += whole * 60_000_000_000,
            (true, b'S') => nanos += whole * 1_000_000_000 + frac_nanos,
            _ => return None,
        }
        if in_time {
            time_any = true;
        }
    }
    (any && (!in_time || time_any)).then_some((months, days, nanos))
}

/// The recognizer's verdict on `text` read as `kind`.
fn recognize(kind: Kind, text: &str) -> Option<Fields> {
    let mut f = Fields::default();
    if kind == Kind::Duration {
        f.duration = Some(duration_text(text)?);
        return Some(f);
    }
    let mut sc = Scan::new(text);
    match kind {
        Kind::Date => f.date = Some(date_at(&mut sc)?),
        Kind::LocalTime => f.time = Some(time_at(&mut sc)?),
        Kind::Time => {
            f.time = Some(time_at(&mut sc)?);
            f.offset_seconds = Some(offset_at(&mut sc)?);
        }
        Kind::LocalDateTime | Kind::DateTime => {
            f.date = Some(date_at(&mut sc)?);
            sc.eat(b'T').then_some(())?;
            f.time = Some(time_at(&mut sc)?);
            if kind == Kind::DateTime {
                f.offset_seconds = Some(offset_at(&mut sc)?);
            }
        }
        Kind::Duration => unreachable!("handled above"),
    }
    sc.done().then_some(f)
}

// ---- the engine's reading, as the same fields ------------------------------

/// One engine component as the recognizer's field type, never narrowed
/// silently: a value the type cannot hold is an unreadable component.
fn field<T: TryFrom<i64>>(t: &Temporal, key: &str) -> Result<T, String> {
    T::try_from(int(t, key)?).map_err(|_| format!("component {key} out of range"))
}

fn int(t: &Temporal, key: &str) -> Result<i64, String> {
    match t.component(key) {
        Ok(Value::Int(i)) => Ok(i),
        other => Err(format!("component {key}: {other:?}")),
    }
}

fn engine_fields(kind: Kind, text: &str) -> Option<Result<Fields, String>> {
    let t = match parse_iso(kind.name(), text) {
        Ok(t) => t,
        Err(_) => return None,
    };
    Some((|| {
        let mut f = Fields::default();
        if let Temporal::Duration {
            months,
            days,
            nanos,
        } = t
        {
            f.duration = Some((months, days, nanos));
            return Ok(f);
        }
        if !matches!(kind, Kind::LocalTime | Kind::Time) {
            f.date = Some((int(&t, "year")?, field(&t, "month")?, field(&t, "day")?));
        }
        if !matches!(kind, Kind::Date) {
            f.time = Some((
                field(&t, "hour")?,
                field(&t, "minute")?,
                field(&t, "second")?,
                field(&t, "nanosecond")?,
            ));
        }
        if matches!(kind, Kind::Time | Kind::DateTime) {
            f.offset_seconds = Some(field(&t, "offsetseconds")?);
        }
        Ok(f)
    })())
}

// ---- the generated population ---------------------------------------------

/// A year field: mostly in the grammar (four digits, or a sign and one to
/// nine), sometimes one digit short or long (the width faults the grammar
/// forbids: B339 widened the unsigned width).
fn year_text(signed_ok: bool) -> BoxedStrategy<String> {
    let unsigned = prop_oneof![
        8 => (0u32..10_000).prop_map(|y| format!("{y:04}")),
        1 => (0u32..1000).prop_map(|y| format!("{y}")),
        3 => (10_000u64..1_000_000_000).prop_map(|y| format!("{y}")),
        1 => (0u64..1_000_000).prop_map(|y| format!("{y:06}")),
    ];
    if !signed_ok {
        return unsigned.boxed();
    }
    let signed = (any::<bool>(), 1usize..=11, 0u64..10_000_000_000).prop_map(|(plus, width, n)| {
        let digits = format!("{n:011}");
        format!("{}{}", if plus { '+' } else { '-' }, &digits[11 - width..])
    });
    prop_oneof![3 => unsigned, 2 => signed].boxed()
}

fn date_text() -> impl Strategy<Value = String> {
    (
        year_text(true),
        year_text(false),
        year_text(true),
        0u32..=14,
        0u32..=33,
        0u32..=54,
        0u32..=8,
        0u32..=367,
        0u8..8,
    )
        .prop_map(|(ys, yu, yw, m, d, w, wd, o, form)| match form {
            0 => format!("{ys}-{m:02}-{d:02}"),
            1 => format!("{yu}{m:02}{d:02}"),
            2 => format!("{ys}-{m:02}"),
            3 => yu.clone(),
            4 => format!("{yw}-W{w:02}-{wd}"),
            5 => format!("{yu}W{w:02}{wd}"),
            6 => format!("{ys}-{o:03}"),
            _ => format!("{yu}{o:03}"),
        })
}

fn time_text() -> impl Strategy<Value = String> {
    (
        0u32..=25,
        0u32..=61,
        0u32..=61,
        0u32..=999_999_999,
        0u8..7,
        1usize..=11,
    )
        .prop_map(|(h, m, s, f, form, fd)| {
            let frac = format!("{f:09}");
            let frac = format!("{frac}{frac}");
            let frac = &frac[..fd];
            match form {
                0 => format!("{h:02}:{m:02}:{s:02}.{frac}"),
                1 => format!("{h:02}:{m:02}:{s:02}"),
                2 => format!("{h:02}:{m:02}"),
                3 => format!("{h:02}{m:02}{s:02}.{frac}"),
                4 => format!("{h:02}{m:02}{s:02}"),
                5 => format!("{h:02}{m:02}"),
                _ => format!("{h:02}"),
            }
        })
}

fn offset_text() -> impl Strategy<Value = String> {
    (0u32..=19, 0u32..=60, any::<bool>(), 0u8..5).prop_map(|(h, m, plus, form)| {
        let sign = if plus { '+' } else { '-' };
        match form {
            0 => "Z".to_string(),
            1 => format!("{sign}{h:02}:{m:02}"),
            2 => format!("{sign}{h:02}{m:02}"),
            3 => format!("{sign}{h:02}"),
            _ => format!("{sign}{h:02}:{m:02}"),
        }
    })
}

fn duration_text_gen() -> impl Strategy<Value = String> {
    (
        proptest::collection::vec(proptest::option::of(0u32..100), 7),
        0u8..6,
    )
        .prop_map(|(n, form)| {
            let part = |v: Option<u32>, d: &str| v.map(|v| format!("{v}{d}")).unwrap_or_default();
            match form {
                0 => format!(
                    "P{}{}{}{}T{}{}{}",
                    part(n[0], "Y"),
                    part(n[1], "M"),
                    part(n[2], "W"),
                    part(n[3], "D"),
                    part(n[4], "H"),
                    part(n[5], "M"),
                    part(n[6], "S")
                ),
                1 => format!(
                    "P{}{}{}{}",
                    part(n[0], "Y"),
                    part(n[1], "M"),
                    part(n[2], "W"),
                    part(n[3], "D")
                ),
                2 => format!(
                    "PT{}{}{}",
                    part(n[4], "H"),
                    part(n[5], "M"),
                    part(n[6], "S")
                ),
                3 => format!(
                    "P{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                    n[0].unwrap_or(0),
                    n[1].unwrap_or(1),
                    n[2].unwrap_or(1),
                    n[4].unwrap_or(0),
                    n[5].unwrap_or(0),
                    n[6].unwrap_or(0)
                ),
                4 => format!("P{}D", n[3].unwrap_or(1)),
                _ => format!("P{}Y{}M", n[0].unwrap_or(1), n[1].unwrap_or(1)),
            }
        })
}

fn candidate() -> impl Strategy<Value = (Kind, String)> {
    let base = prop_oneof![
        date_text().prop_map(|d| (Kind::Date, d)),
        time_text().prop_map(|t| (Kind::LocalTime, t)),
        (time_text(), offset_text()).prop_map(|(t, o)| (Kind::Time, format!("{t}{o}"))),
        (date_text(), time_text()).prop_map(|(d, t)| (Kind::LocalDateTime, format!("{d}T{t}"))),
        (date_text(), time_text(), offset_text())
            .prop_map(|(d, t, o)| (Kind::DateTime, format!("{d}T{t}{o}"))),
        duration_text_gen().prop_map(|d| (Kind::Duration, d)),
    ];
    base
}

fn judge(recognizer: Recognizer, kind: Kind, text: &str) -> Result<(), TestCaseError> {
    let theirs = recognizer(kind, text);
    let ours = engine_fields(kind, text);
    match (theirs, ours) {
        (None, None) => Ok(()),
        (Some(r), Some(Ok(e))) => {
            prop_assert_eq!(
                r.clone(),
                e,
                "{}('{}'): the engine read other fields than the grammar",
                kind.name(),
                text
            );
            Ok(())
        }
        (Some(_), Some(Err(why))) => {
            prop_assert!(
                false,
                "{}('{}'): fields unreadable: {}",
                kind.name(),
                text,
                why
            );
            Ok(())
        }
        (Some(r), None) => {
            prop_assert!(
                false,
                "{}('{}'): the grammar accepts it ({:?}) and the engine rejects it",
                kind.name(),
                text,
                r
            );
            Ok(())
        }
        (None, Some(_)) => {
            prop_assert!(
                false,
                "{}('{}'): the grammar rejects it and the engine accepts it",
                kind.name(),
                text
            );
            Ok(())
        }
    }
}

/// The recognizer a run judges the engine against; [`recognize`] is the real
/// one, the planted-fault test passes a broken one.
type Recognizer = fn(Kind, &str) -> Option<Fields>;

/// Runs the generated population with `recognizer`: the number of strings run
/// and the number it accepted, or the first disagreement with the engine.
fn run_population(recognizer: Recognizer) -> Result<(u32, u32), String> {
    let config = Config {
        cases: CASES,
        rng_seed: RngSeed::Fixed(SEED),
        failure_persistence: None,
        ..Config::default()
    };
    let mut runner = TestRunner::new_with_rng(
        config,
        TestRng::from_seed(RngAlgorithm::ChaCha, &[SEED as u8; 32]),
    );
    let ran = std::sync::atomic::AtomicU32::new(0);
    let accepted = std::sync::atomic::AtomicU32::new(0);
    let outcome = runner.run(&candidate(), |(kind, text)| {
        ran.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if recognizer(kind, &text).is_some() {
            accepted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        judge(recognizer, kind, &text)
    });
    if let Err(failure) = outcome {
        return Err(format!(
            "the literal parser and the grammar recognizer disagree (seed {SEED:#x}, {CASES} cases): {failure}"
        ));
    }
    Ok((ran.into_inner(), accepted.into_inner()))
}

#[test]
fn the_literal_parser_agrees_with_an_independent_grammar_recognizer() {
    let (ran, accepted) = run_population(recognize).unwrap_or_else(|failure| panic!("{failure}"));
    assert_eq!(ran, CASES, "the run must execute the recorded case count");
    eprintln!("{accepted} of {CASES} strings were accepted by the recognizer");
    assert!(
        (CASES / 5..=CASES * 4 / 5).contains(&accepted),
        "{accepted} of {CASES} strings accepted: the population no longer mixes valid and invalid text"
    );
}

/// The comparison can fail: a recognizer that rejects everything, and one
/// that reads a date's day one too high, each disagree with the engine over
/// the population, and the run says which way.
#[test]
fn a_broken_recognizer_disagrees_with_the_engine() {
    let rejects_all: Recognizer = |_, _| None;
    let failure = run_population(rejects_all)
        .expect_err("a recognizer that rejects every text must disagree with the engine");
    assert!(
        failure.contains("the grammar rejects it and the engine accepts it"),
        "{failure}"
    );

    let day_off_by_one: Recognizer = |kind, text| {
        let mut fields = recognize(kind, text)?;
        if let Some((_, _, day)) = fields.date.as_mut() {
            *day += 1;
        }
        Some(fields)
    };
    let failure = run_population(day_off_by_one)
        .expect_err("a recognizer that misreads the day must disagree with the engine");
    assert!(
        failure.contains("the engine read other fields than the grammar"),
        "{failure}"
    );
}
