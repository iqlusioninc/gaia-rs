//! Arithmetic with Go's `time.Time` and `time.Duration` (nanoseconds).

use ctypes::Time;

const SECOND: i128 = 1_000_000_000;
pub(crate) const MILLISECOND: i64 = 1_000_000;

/// `t.Add(duration)`.
pub(crate) fn add(t: Time, duration: i64) -> Time {
    let nanos = t.unix_nanos() + i128::from(duration);
    // Both fit: a time that is `i64::MAX` nanoseconds later has seconds that
    // are about 2^33 more, and years are far from the end of `i64`.
    Time::from_unix(
        i64::try_from(nanos.div_euclid(SECOND)).unwrap_or(i64::MAX),
        i32::try_from(nanos.rem_euclid(SECOND)).unwrap_or(0),
    )
}

/// `a.Sub(b)`, which stops at the ends of `i64`.
pub(crate) fn sub(a: Time, b: Time) -> i64 {
    let nanos = a.unix_nanos() - b.unix_nanos();
    i64::try_from(nanos).unwrap_or(if nanos < 0 { i64::MIN } else { i64::MAX })
}
