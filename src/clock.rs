//! The payment clock: server-local time truncated to microseconds, the precision PostgreSQL
//! `timestamp(6)` keeps, so a timestamp in a 201 response equals the stored one every later
//! read returns (the Java service's `ClockConfig.microsecondClock`).

use std::sync::Mutex;

use chrono::{DateTime, Local, NaiveDateTime, TimeDelta, Timelike, Utc};

pub trait Clock: Send + Sync {
    /// The current instant, truncated to microseconds.
    fn instant(&self) -> DateTime<Utc>;

    /// Server-local date and time (`LocalDateTime.now(clock)`), truncated to microseconds.
    fn now(&self) -> NaiveDateTime {
        self.instant().with_timezone(&Local).naive_local()
    }
}

/// The system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn instant(&self) -> DateTime<Utc> {
        truncate_to_micros(Utc::now())
    }
}

/// A clock tests move by hand (the Java tests' `MutableClock`).
#[derive(Debug)]
pub struct MutableClock {
    current: Mutex<DateTime<Utc>>,
}

impl MutableClock {
    #[must_use]
    pub fn new(start: DateTime<Utc>) -> Self {
        Self {
            current: Mutex::new(truncate_to_micros(start)),
        }
    }

    /// Moves the clock forward (or back, with a negative delta).
    ///
    /// # Panics
    /// The clock's mutex was poisoned by a panicking test thread.
    pub fn advance(&self, by: TimeDelta) {
        let mut current = self.current.lock().expect("clock mutex");
        *current += by;
    }

    /// # Panics
    /// The clock's mutex was poisoned by a panicking test thread.
    pub fn set(&self, to: DateTime<Utc>) {
        *self.current.lock().expect("clock mutex") = truncate_to_micros(to);
    }
}

impl Clock for MutableClock {
    fn instant(&self) -> DateTime<Utc> {
        *self.current.lock().expect("clock mutex")
    }
}

fn truncate_to_micros(instant: DateTime<Utc>) -> DateTime<Utc> {
    let nanos = instant.nanosecond();
    instant
        .with_nanosecond(nanos - nanos % 1_000)
        .unwrap_or(instant)
}

/// Jackson's `LocalDateTime` format: ISO-8601 without zone, seconds always present and the
/// fraction without trailing zeros (`2026-11-29T13:42:15.40303`).
#[must_use]
pub fn format_local(value: &NaiveDateTime) -> String {
    let base = value.format("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = value.nanosecond() % 1_000_000_000;
    if nanos == 0 {
        return base;
    }
    let fraction = format!("{nanos:09}");
    format!("{base}.{}", fraction.trim_end_matches('0'))
}

/// Spring Boot's error-body timestamp: UTC with milliseconds (`2026-11-29T13:42:03.232Z`).
#[must_use]
pub fn format_error_timestamp(value: &DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn the_clock_keeps_microseconds_at_most() {
        let instant = SystemClock.instant();
        assert_eq!(instant.nanosecond() % 1_000, 0);
        let clock = MutableClock::new(
            DateTime::parse_from_rfc3339("2026-11-29T10:00:00.123456789Z")
                .unwrap()
                .to_utc(),
        );
        assert_eq!(clock.instant().nanosecond(), 123_456_000);
    }

    #[test]
    fn local_date_times_are_formatted_like_jackson() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        let at = |h, m, s, micro| date.and_hms_micro_opt(h, m, s, micro).unwrap();
        assert_eq!(
            format_local(&at(13, 42, 15, 403_030)),
            "2026-11-29T13:42:15.40303"
        );
        assert_eq!(format_local(&at(13, 42, 0, 0)), "2026-11-29T13:42:00");
        assert_eq!(format_local(&at(1, 2, 3, 100_000)), "2026-11-29T01:02:03.1");
    }

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    #[test]
    fn a_mutable_clock_moves_and_is_set_by_hand() {
        let clock = MutableClock::new(utc("2026-11-29T10:00:00Z"));
        clock.advance(TimeDelta::seconds(90));
        assert_eq!(clock.instant(), utc("2026-11-29T10:01:30Z"));
        clock.advance(TimeDelta::minutes(-2));
        assert_eq!(clock.instant(), utc("2026-11-29T09:59:30Z"));
        clock.set(utc("2030-01-01T00:00:00.999999999Z"));
        assert_eq!(clock.instant(), utc("2030-01-01T00:00:00.999999Z"));
    }

    #[test]
    fn now_is_the_local_time_of_the_instant() {
        let instant = utc("2026-06-15T12:00:00.5Z");
        let clock = MutableClock::new(instant);
        assert_eq!(clock.now(), instant.with_timezone(&Local).naive_local());
    }

    #[test]
    fn local_formatting_keeps_sub_microsecond_digits_and_trims_zeros() {
        let date = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        assert_eq!(
            format_local(&date.and_hms_nano_opt(3, 4, 5, 123_456_789).unwrap()),
            "2026-01-02T03:04:05.123456789"
        );
        assert_eq!(
            format_local(&date.and_hms_nano_opt(3, 4, 5, 10).unwrap()),
            "2026-01-02T03:04:05.00000001"
        );
        assert_eq!(
            format_local(&date.and_hms_micro_opt(23, 59, 59, 999_999).unwrap()),
            "2026-01-02T23:59:59.999999"
        );
    }

    #[test]
    fn error_timestamps_have_exactly_three_fraction_digits() {
        assert_eq!(
            format_error_timestamp(&utc("2026-11-29T13:42:03Z")),
            "2026-11-29T13:42:03.000Z"
        );
        assert_eq!(
            format_error_timestamp(&utc("2026-11-29T13:42:03.232999Z")),
            "2026-11-29T13:42:03.232Z"
        );
    }
}
