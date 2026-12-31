use std::{
    fmt::{self, Display, Formatter},
    num::{NonZeroU16, NonZeroU64},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

use crate::*;

/// A requested byte range expressed as an offset and non-zero length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    offset: u64,
    length: NonZeroU64,
}

impl ByteRange {
    /// Creates a range and rejects zero lengths or integer overflow.
    pub fn new(offset: u64, length: u64) -> Result<Self, CoreError> {
        let length = NonZeroU64::new(length)
            .ok_or_else(|| CoreError::InvalidByteRange("length must be non-zero".into()))?;
        offset
            .checked_add(length.get())
            .ok_or_else(|| CoreError::InvalidByteRange("offset plus length exceeds u64".into()))?;
        Ok(Self { offset, length })
    }

    /// Returns the first requested byte offset.
    #[must_use]
    pub const fn offset(self) -> u64 {
        self.offset
    }

    /// Returns the requested length.
    #[must_use]
    pub const fn length(self) -> u64 {
        self.length.get()
    }

    /// Resolves the range against an object, truncating its tail at EOF.
    pub fn resolve(self, object_size: u64) -> Result<ResolvedByteRange, CoreError> {
        if self.offset >= object_size {
            return Err(CoreError::InvalidByteRange(
                "range starts at or beyond the end of the object".into(),
            ));
        }
        let available = object_size - self.offset;
        Ok(ResolvedByteRange {
            offset: self.offset,
            length: self.length().min(available),
        })
    }
}

/// A byte range resolved against a concrete object size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedByteRange {
    /// First returned byte offset.
    pub offset: u64,
    /// Number of bytes returned.
    pub length: u64,
}

/// A byte range as a client asked for it, before the object's size is known.
///
/// Two of the three forms only mean something against a size, and that size has
/// to be the one of the version that is opened. Resolving earlier, against a
/// size looked up separately, lets an overwrite in between turn the request into
/// a slice of an object it was never computed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeRequest {
    /// `first-last`: both positions inclusive, the last truncated at EOF.
    Inclusive {
        /// First requested byte offset.
        first: u64,
        /// Last requested byte offset, never before `first`.
        last: u64,
    },
    /// `first-`: everything from an offset to the end of the object.
    From {
        /// First requested byte offset.
        first: u64,
    },
    /// `-length`: the end of the object, or all of it when it is shorter.
    Suffix {
        /// Number of trailing bytes requested.
        length: NonZeroU64,
    },
}

impl RangeRequest {
    /// Parses the value of an HTTP `Range` header naming a single byte range.
    pub fn parse_header(value: &str) -> Result<Self, CoreError> {
        let invalid = |reason: &str| CoreError::InvalidByteRange(reason.into());
        let position = |value: &str| {
            value
                .parse::<u64>()
                .map_err(|_| invalid("a position is not a valid byte offset"))
        };
        let range = value
            .strip_prefix("bytes=")
            .ok_or_else(|| invalid("only byte ranges are supported"))?;
        if range.contains(',') {
            return Err(invalid("only one byte range is supported"));
        }
        let (first, last) = range
            .split_once('-')
            .ok_or_else(|| invalid("a range must use bytes=start-end syntax"))?;
        if first.is_empty() {
            return NonZeroU64::new(position(last)?)
                .map(|length| Self::Suffix { length })
                .ok_or_else(|| invalid("a suffix range must not be empty"));
        }
        let first = position(first)?;
        if last.is_empty() {
            return Ok(Self::From { first });
        }
        let last = position(last)?;
        if last < first {
            return Err(invalid("the range ends before it starts"));
        }
        Ok(Self::Inclusive { first, last })
    }

    /// Resolves the request against the object it is about to be read from.
    ///
    /// The result always lies inside the object. A request that selects no byte
    /// of it is refused rather than answered with an empty or shifted slice.
    pub fn resolve(self, object_size: u64) -> Result<ByteRange, CoreError> {
        let (first, length) = match self {
            Self::Suffix { length } => {
                let length = length.get().min(object_size);
                (object_size - length, length)
            }
            Self::From { first } => (first, object_size.saturating_sub(first)),
            Self::Inclusive { first, last } => {
                let available = object_size.saturating_sub(first);
                (first, (last - first).saturating_add(1).min(available))
            }
        };
        if length == 0 {
            return Err(CoreError::InvalidByteRange(
                "the range selects no byte of the object".into(),
            ));
        }
        ByteRange::new(first, length)
    }
}

impl From<ByteRange> for RangeRequest {
    fn from(range: ByteRange) -> Self {
        Self::Inclusive {
            first: range.offset(),
            // A range is never empty and its end is checked at construction.
            last: range.offset() + (range.length() - 1),
        }
    }
}

/// S3 multipart part numbers are one-based and capped at 10,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct PartNumber(NonZeroU16);

impl PartNumber {
    /// Highest part number accepted by S3 multipart uploads.
    pub const MAX: u16 = 10_000;

    /// Creates a validated part number.
    pub fn new(value: u16) -> Result<Self, CoreError> {
        if value > Self::MAX {
            return Err(CoreError::InvalidPartNumber(format!(
                "part number must be between 1 and {}",
                Self::MAX
            )));
        }
        NonZeroU16::new(value).map(Self).ok_or_else(|| {
            CoreError::InvalidPartNumber(format!("part number must be between 1 and {}", Self::MAX))
        })
    }

    /// Returns the one-based numeric part number.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0.get()
    }
}

impl TryFrom<u16> for PartNumber {
    type Error = CoreError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PartNumber> for u16 {
    fn from(value: PartNumber) -> Self {
        value.get()
    }
}

impl FromStr for PartNumber {
    type Err = CoreError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<u16>()
            .map_err(|_| CoreError::InvalidPartNumber("part number must be an integer".into()))
            .and_then(Self::new)
    }
}

impl Display for PartNumber {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.get(), formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ranges_are_checked_and_clamped() {
        assert!(ByteRange::new(0, 0).is_err());
        assert!(ByteRange::new(u64::MAX, 2).is_err());
        assert!(ByteRange::new(10, 1).expect("range").resolve(10).is_err());
        assert_eq!(
            ByteRange::new(5, 20)
                .expect("range")
                .resolve(10)
                .expect("resolved"),
            ResolvedByteRange {
                offset: 5,
                length: 5
            }
        );
    }

    fn resolved(header: &str, size: u64) -> Option<(u64, u64)> {
        RangeRequest::parse_header(header)
            .and_then(|range| range.resolve(size))
            .ok()
            .map(|range| (range.offset(), range.length()))
    }

    /// The same request selects different bytes of objects of different sizes,
    /// which is why it has to be carried unresolved to the read.
    #[test]
    fn a_range_request_is_resolved_against_the_size_it_is_given() {
        let suffix = RangeRequest::parse_header("bytes=-3").expect("suffix");
        assert_eq!(suffix.resolve(10).expect("ten bytes").offset(), 7);
        assert_eq!(suffix.resolve(20).expect("twenty bytes").offset(), 17);
        assert_eq!(resolved("bytes=-3", 2), Some((0, 2)));

        assert_eq!(resolved("bytes=4-", 10), Some((4, 6)));
        assert_eq!(resolved("bytes=4-", 20), Some((4, 16)));
        assert_eq!(resolved("bytes=2-5", 10), Some((2, 4)));
        assert_eq!(resolved("bytes=2-5", 4), Some((2, 2)));
    }

    #[test]
    fn a_range_that_selects_no_byte_is_refused() {
        for (header, size) in [
            ("bytes=10-", 10),
            ("bytes=10-12", 10),
            ("bytes=0-", 0),
            ("bytes=-1", 0),
        ] {
            assert_eq!(resolved(header, size), None, "{header} of {size} bytes");
        }
    }

    #[test]
    fn a_malformed_range_header_is_refused_before_any_object_is_read() {
        for header in [
            "",
            "bytes",
            "bytes=",
            "bytes=-",
            "bytes=-0",
            "bytes=5",
            "bytes=5-2",
            "bytes=0-1,4-5",
            "items=0-1",
            "bytes=a-b",
            "bytes=0-18446744073709551616",
        ] {
            assert!(RangeRequest::parse_header(header).is_err(), "{header}");
        }
    }

    /// The largest positions a header can name are valid and stop at EOF.
    #[test]
    fn extreme_positions_neither_overflow_nor_reach_past_the_object() {
        assert_eq!(resolved("bytes=0-18446744073709551615", 10), Some((0, 10)));
        assert_eq!(resolved("bytes=5-18446744073709551615", 10), Some((5, 5)));
        assert_eq!(
            resolved("bytes=0-18446744073709551615", u64::MAX),
            Some((0, u64::MAX))
        );
    }

    #[test]
    fn a_resolved_byte_range_converts_back_to_the_same_bytes() {
        let range = ByteRange::new(2, 4).expect("range");
        assert_eq!(
            RangeRequest::from(range).resolve(10).expect("resolve"),
            range
        );
    }
}
