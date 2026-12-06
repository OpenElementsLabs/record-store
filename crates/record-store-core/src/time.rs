//! Points in time and the forms Record Store writes them in.
//!
//! Timestamps are stored in metadata, the audit log, the replicated catalog and
//! sharing links, and they appear in the management and S3 APIs. Every one of
//! those encodings is a compatibility promise, so they are produced here and
//! nowhere else. The forms are the ones Record Store has always written:
//!
//! - **Stored and JSON form** ([`Display`](fmt::Display), serde):
//!   `2026-02-25T06:13:20.120Z`. The fraction is left out when it is zero and
//!   otherwise written with 3, 6 or 9 digits, whichever is the shortest that
//!   is exact.
//! - **RFC 3339** ([`Timestamp::to_rfc3339`]): the same, with `+00:00` instead
//!   of `Z`.
//! - **RFC 3339 in milliseconds** ([`Timestamp::to_rfc3339_millis`]): always
//!   three fraction digits and `Z`, as S3 writes dates in XML.
//! - **HTTP date** ([`Timestamp::to_http_date`]): `Wed, 25 Feb 2026 06:13:20 GMT`.
//!
//! All arithmetic is in exact seconds and nanoseconds through
//! [`SignedDuration`]; there are no calendar units, so a "day" is always
//! 86,400 seconds, as it was before.

use std::{
    fmt,
    ops::{Add, AddAssign, Sub},
    str::FromStr,
};

pub use jiff::SignedDuration;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const SECONDS_PER_DAY: i64 = 86_400;

/// A point in time, kept to the nanosecond, always in UTC.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(jiff::Timestamp);

/// A timestamp that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid timestamp {input:?}: {reason}")]
pub struct TimestampParseError {
    input: String,
    reason: String,
}

impl TimestampParseError {
    fn new(input: &str, reason: impl fmt::Display) -> Self {
        Self {
            input: input.to_owned(),
            reason: reason.to_string(),
        }
    }
}

impl Timestamp {
    /// 1970-01-01T00:00:00Z.
    const UNIX_EPOCH: Self = Self(jiff::Timestamp::UNIX_EPOCH);

    /// The earliest supported time, in the year -9999.
    const MIN: Self = Self(jiff::Timestamp::MIN);

    /// The latest supported time, at the end of the year 9999.
    const MAX: Self = Self(jiff::Timestamp::MAX);

    /// The current time from the system clock.
    #[must_use]
    pub fn now() -> Self {
        Self(jiff::Timestamp::now())
    }

    /// The time a number of whole seconds after the Unix epoch, if representable.
    #[must_use]
    pub fn from_unix_seconds(seconds: i64) -> Option<Self> {
        jiff::Timestamp::from_second(seconds).ok().map(Self)
    }

    /// The time a number of microseconds after the Unix epoch, if representable.
    #[must_use]
    pub fn from_unix_micros(micros: i64) -> Option<Self> {
        jiff::Timestamp::from_microsecond(micros).ok().map(Self)
    }

    /// The time a file system or the system clock reports, if representable.
    #[must_use]
    pub fn from_system_time(time: std::time::SystemTime) -> Option<Self> {
        jiff::Timestamp::try_from(time).ok().map(Self)
    }

    /// Whole seconds since the Unix epoch, rounded towards the past.
    #[must_use]
    pub fn unix_seconds(self) -> i64 {
        self.unix_micros().div_euclid(1_000_000)
    }

    /// Whole milliseconds since the Unix epoch, rounded towards the past.
    #[must_use]
    pub fn unix_millis(self) -> i64 {
        self.unix_micros().div_euclid(1_000)
    }

    /// Whole microseconds since the Unix epoch, rounded towards the past.
    #[must_use]
    pub fn unix_micros(self) -> i64 {
        let seconds = self.0.as_second();
        let nanos = i64::from(self.0.subsec_nanosecond());
        // jiff splits a negative time into a negative second and a negative
        // fraction; normalise to a floor so that -0.5 s is -500,000 µs.
        seconds * 1_000_000 + nanos.div_euclid(1_000)
    }

    /// The nanoseconds past the last whole second, from 0 to 999,999,999.
    fn subsec_nanos(self) -> u32 {
        let nanos = self.0.subsec_nanosecond();
        let nanos = if nanos < 0 {
            nanos + 1_000_000_000
        } else {
            nanos
        };
        u32::try_from(nanos).unwrap_or(0)
    }

    /// This time moved forward by `duration`, unless that leaves the supported range.
    #[must_use]
    pub fn checked_add(self, duration: SignedDuration) -> Option<Self> {
        self.0.checked_add(duration).ok().map(Self)
    }

    /// This time moved back by `duration`, unless that leaves the supported range.
    #[must_use]
    pub fn checked_sub(self, duration: SignedDuration) -> Option<Self> {
        self.0.checked_sub(duration).ok().map(Self)
    }

    /// This time moved by `duration`, stopping at the end of the supported range.
    #[must_use]
    pub fn saturating_add(self, duration: SignedDuration) -> Self {
        self.checked_add(duration)
            .unwrap_or(if duration.is_negative() {
                Self::MIN
            } else {
                Self::MAX
            })
    }

    /// How long after `earlier` this time is; negative when it is before it.
    #[must_use]
    pub fn duration_since(self, earlier: Self) -> SignedDuration {
        self.0.duration_since(earlier.0)
    }

    /// RFC 3339 with a `+00:00` offset, e.g. `2026-02-25T06:13:20.120+00:00`.
    #[must_use]
    pub fn to_rfc3339(self) -> String {
        let mut text = String::with_capacity(32);
        self.write_rfc3339(&mut text, "+00:00")
            .expect("writing to a string cannot fail");
        text
    }

    /// RFC 3339 to the millisecond with `Z`, e.g. `2026-02-25T06:13:20.120Z`.
    #[must_use]
    pub fn to_rfc3339_millis(self) -> String {
        format!(
            "{}.{:03}Z",
            self.0.strftime("%Y-%m-%dT%H:%M:%S"),
            self.subsec_nanos() / 1_000_000
        )
    }

    /// An HTTP date (RFC 7231 IMF-fixdate), e.g. `Wed, 25 Feb 2026 06:13:20 GMT`.
    #[must_use]
    pub fn to_http_date(self) -> String {
        self.0.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string()
    }

    /// Formats the time in UTC with a `strftime` pattern, such as `%Y%m%d`.
    #[must_use]
    pub fn format(self, pattern: &str) -> String {
        self.0.strftime(pattern).to_string()
    }

    /// Reads an RFC 3339 time with any UTC offset.
    ///
    /// A `T`, `t` or space may separate date and time, and `Z` may be lower
    /// case. A fraction longer than nanoseconds is cut to nanoseconds, as it
    /// always was. A time without an offset is refused, because it does not
    /// name a point in time.
    pub fn parse_rfc3339(input: &str) -> Result<Self, TimestampParseError> {
        truncate_fraction(input)
            .parse::<jiff::Timestamp>()
            .map(Self)
            .map_err(|error| TimestampParseError::new(input, error))
    }

    /// Reads an RFC 2822 date, which includes the HTTP date form.
    pub fn parse_http_date(input: &str) -> Result<Self, TimestampParseError> {
        jiff::fmt::rfc2822::DateTimeParser::new()
            .parse_timestamp(input)
            .map(Self)
            .map_err(|error| TimestampParseError::new(input, error))
    }

    /// Reads a UTC time in a fixed `strptime` pattern, such as `%Y%m%dT%H%M%SZ`.
    pub fn parse_utc(input: &str, pattern: &str) -> Result<Self, TimestampParseError> {
        // A fixed pattern names an unsigned four-digit year; a signed one is
        // not what the sender meant to write.
        if input.starts_with(['+', '-']) {
            return Err(TimestampParseError::new(
                input,
                "a signed year is not accepted",
            ));
        }
        let civil = jiff::civil::DateTime::strptime(pattern, input)
            .map_err(|error| TimestampParseError::new(input, error))?;
        jiff::tz::Offset::UTC
            .to_timestamp(civil)
            .map(Self)
            .map_err(|error| TimestampParseError::new(input, error))
    }

    fn write_rfc3339(self, out: &mut impl fmt::Write, offset: &str) -> fmt::Result {
        write!(out, "{}", self.0.strftime("%Y-%m-%dT%H:%M:%S"))?;
        let nanos = self.subsec_nanos();
        if nanos == 0 {
        } else if nanos.is_multiple_of(1_000_000) {
            write!(out, ".{:03}", nanos / 1_000_000)?;
        } else if nanos.is_multiple_of(1_000) {
            write!(out, ".{:06}", nanos / 1_000)?;
        } else {
            write!(out, ".{nanos:09}")?;
        }
        out.write_str(offset)
    }
}

/// Cuts a fraction of a second to at most nine digits.
fn truncate_fraction(input: &str) -> std::borrow::Cow<'_, str> {
    let Some(dot) = input.find('.') else {
        return input.into();
    };
    let digits = input[dot + 1..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    if digits <= 9 {
        return input.into();
    }
    format!("{}{}", &input[..=dot + 9], &input[dot + 1 + digits..]).into()
}

/// A whole number of days, as 86,400-second spans.
///
/// # Panics
///
/// Panics if the span does not fit, which takes more than 10^14 days.
#[must_use]
pub const fn days(count: i64) -> SignedDuration {
    SignedDuration::from_secs(count * SECONDS_PER_DAY)
}

/// The whole days in a span, rounded towards zero.
#[must_use]
pub const fn whole_days(duration: SignedDuration) -> i64 {
    duration.as_secs() / SECONDS_PER_DAY
}

/// The Unix epoch, which is what a stored record without the field has always
/// read back as.
impl Default for Timestamp {
    fn default() -> Self {
        Self::UNIX_EPOCH
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_rfc3339(formatter, "Z")
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl FromStr for Timestamp {
    type Err = TimestampParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse_rfc3339(input)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = std::borrow::Cow::<'de, str>::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl Add<SignedDuration> for Timestamp {
    type Output = Self;

    /// # Panics
    ///
    /// Panics when the result leaves the supported range (years -9999 to 9999).
    fn add(self, duration: SignedDuration) -> Self {
        Self(self.0 + duration)
    }
}

impl Sub<SignedDuration> for Timestamp {
    type Output = Self;

    /// # Panics
    ///
    /// Panics when the result leaves the supported range (years -9999 to 9999).
    fn sub(self, duration: SignedDuration) -> Self {
        Self(self.0 - duration)
    }
}

impl AddAssign<SignedDuration> for Timestamp {
    fn add_assign(&mut self, duration: SignedDuration) {
        *self = *self + duration;
    }
}

impl Sub for Timestamp {
    type Output = SignedDuration;

    fn sub(self, earlier: Self) -> SignedDuration {
        self.duration_since(earlier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-02-25T06:13:20Z, with a sub-second part.
    fn at(nanos: i32) -> Timestamp {
        Timestamp(jiff::Timestamp::new(1_772_000_000, nanos).expect("fixture"))
    }

    /// Each row is what Record Store wrote before chrono was replaced: the
    /// stored and JSON form, RFC 3339, RFC 3339 in milliseconds, and the
    /// microseconds the audit chain hashes.
    const WRITTEN_BEFORE: [(i32, &str, &str, &str, i64); 7] = [
        (
            0,
            "2026-02-25T06:13:20Z",
            "2026-02-25T06:13:20+00:00",
            "2026-02-25T06:13:20.000Z",
            1_772_000_000_000_000,
        ),
        (
            1_000_000,
            "2026-02-25T06:13:20.001Z",
            "2026-02-25T06:13:20.001+00:00",
            "2026-02-25T06:13:20.001Z",
            1_772_000_000_001_000,
        ),
        (
            120_000_000,
            "2026-02-25T06:13:20.120Z",
            "2026-02-25T06:13:20.120+00:00",
            "2026-02-25T06:13:20.120Z",
            1_772_000_000_120_000,
        ),
        (
            123_456_000,
            "2026-02-25T06:13:20.123456Z",
            "2026-02-25T06:13:20.123456+00:00",
            "2026-02-25T06:13:20.123Z",
            1_772_000_000_123_456,
        ),
        (
            123_456_789,
            "2026-02-25T06:13:20.123456789Z",
            "2026-02-25T06:13:20.123456789+00:00",
            "2026-02-25T06:13:20.123Z",
            1_772_000_000_123_456,
        ),
        (
            500_000,
            "2026-02-25T06:13:20.000500Z",
            "2026-02-25T06:13:20.000500+00:00",
            "2026-02-25T06:13:20.000Z",
            1_772_000_000_000_500,
        ),
        (
            7,
            "2026-02-25T06:13:20.000000007Z",
            "2026-02-25T06:13:20.000000007+00:00",
            "2026-02-25T06:13:20.000Z",
            1_772_000_000_000_000,
        ),
    ];

    #[test]
    fn every_written_form_is_unchanged() {
        for (nanos, stored, rfc3339, millis, micros) in WRITTEN_BEFORE {
            let time = at(nanos);
            assert_eq!(time.to_string(), stored, "{nanos} ns: stored form");
            assert_eq!(
                serde_json::to_string(&time).expect("encode"),
                format!("\"{stored}\""),
                "{nanos} ns: JSON"
            );
            assert_eq!(time.to_rfc3339(), rfc3339, "{nanos} ns: RFC 3339");
            assert_eq!(time.to_rfc3339_millis(), millis, "{nanos} ns: milliseconds");
            assert_eq!(time.unix_micros(), micros, "{nanos} ns: microseconds");
            assert_eq!(
                time.to_http_date(),
                "Wed, 25 Feb 2026 06:13:20 GMT",
                "{nanos} ns: HTTP date"
            );
        }
    }

    #[test]
    fn stored_values_read_back_exactly() {
        for (nanos, stored, _, _, _) in WRITTEN_BEFORE {
            let json = format!("\"{stored}\"");
            let read: Timestamp = serde_json::from_str(&json).expect("decode");
            assert_eq!(read, at(nanos));
            assert_eq!(serde_json::to_string(&read).expect("encode"), json);
        }
    }

    #[test]
    fn times_before_the_epoch_keep_their_form_and_round_down() {
        let time = Timestamp(jiff::Timestamp::new(-1, 500_000_000).expect("fixture"));
        assert_eq!(time.to_string(), "1969-12-31T23:59:59.500Z");
        assert_eq!(time.unix_micros(), -500_000);
        assert_eq!(time.unix_millis(), -500);
        assert_eq!(time.unix_seconds(), -1);
        assert_eq!(time.subsec_nanos(), 500_000_000);
    }

    #[test]
    fn the_inputs_accepted_before_are_still_accepted() {
        let expected = "2026-03-01T10:00:00Z";
        for input in [
            "2026-03-01T10:00:00Z",
            "2026-03-01T10:00:00+00:00",
            "2026-03-01T12:00:00+02:00",
            "2026-03-01 10:00:00Z",
            "2026-03-01t10:00:00z",
        ] {
            let read: Timestamp = input.parse().expect(input);
            assert_eq!(read.to_string(), expected, "{input}");
        }
        let half: Timestamp = "2026-03-01T10:00:00.5Z".parse().expect("fraction");
        assert_eq!(half.to_string(), "2026-03-01T10:00:00.500Z");
    }

    #[test]
    fn a_fraction_beyond_nanoseconds_is_cut_rather_than_refused() {
        let read: Timestamp = "2026-03-01T10:00:00.123456789123Z"
            .parse()
            .expect("long fraction");
        assert_eq!(read.to_string(), "2026-03-01T10:00:00.123456789Z");
        let offset: Timestamp = "2026-03-01T12:00:00.1234567891+02:00"
            .parse()
            .expect("long fraction with an offset");
        assert_eq!(offset.to_string(), "2026-03-01T10:00:00.123456789Z");
    }

    #[test]
    fn a_time_without_an_offset_is_refused() {
        assert!("2026-03-01T10:00:00".parse::<Timestamp>().is_err());
        assert!(serde_json::from_str::<Timestamp>("\"2026-03-01T10:00:00\"").is_err());
    }

    #[test]
    fn http_dates_are_read_in_every_form_accepted_before() {
        let expected = "2026-03-01T10:00:00Z";
        for input in [
            "Sun, 01 Mar 2026 10:00:00 GMT",
            "Sun, 1 Mar 2026 10:00:00 GMT",
            "Sun, 01 Mar 2026 10:00:00 +0000",
            "01 Mar 2026 10:00:00 GMT",
        ] {
            let read = Timestamp::parse_http_date(input).expect(input);
            assert_eq!(read.to_string(), expected, "{input}");
        }
        assert!(
            Timestamp::parse_http_date("Mon, 01 Mar 2026 10:00:00 GMT").is_err(),
            "a weekday that contradicts the date is refused"
        );
    }

    #[test]
    fn fixed_patterns_read_and_write_in_utc() {
        let read = Timestamp::parse_utc("20260301T100000Z", "%Y%m%dT%H%M%SZ").expect("parse");
        assert_eq!(read.to_string(), "2026-03-01T10:00:00Z");
        assert_eq!(read.format("%Y%m%dT%H%M%SZ"), "20260301T100000Z");
        assert_eq!(read.format("%Y%m%d"), "20260301");
        for signed in ["+20260301T100000Z", "-0010101T000000Z"] {
            assert!(
                Timestamp::parse_utc(signed, "%Y%m%dT%H%M%SZ").is_err(),
                "{signed}"
            );
        }
    }

    #[test]
    fn spans_count_whole_days_towards_zero() {
        assert_eq!(days(2).as_secs(), 172_800);
        assert_eq!(whole_days(SignedDuration::from_secs(-90_000)), -1);
        assert_eq!(whole_days(SignedDuration::from_secs(90_000)), 1);
    }

    #[test]
    fn arithmetic_is_exact_and_reports_the_edge_of_the_range() {
        let start = at(0);
        let later = start + days(3650);
        assert_eq!(later - start, days(3650));
        assert_eq!(start.duration_since(later), -days(3650));
        assert_eq!(start.checked_add(days(10_000_000)), None);
        assert_eq!(start.checked_sub(days(10_000_000)), None);
        assert_eq!(start.saturating_add(days(10_000_000)), Timestamp::MAX);
        assert_eq!(start.saturating_add(-days(10_000_000)), Timestamp::MIN);
        let mut moved = start;
        moved += SignedDuration::from_micros(1);
        assert_eq!(moved.unix_micros(), start.unix_micros() + 1);
        assert_eq!(moved - SignedDuration::from_micros(1), start);
    }
}
