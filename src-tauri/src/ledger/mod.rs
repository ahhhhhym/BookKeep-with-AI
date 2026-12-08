#[path = "../achievements.rs"]
pub(crate) mod achievements;
mod canonical;
mod categories;
mod query;
mod service;
#[path = "../statistics.rs"]
pub(crate) mod statistics;
pub(crate) mod store;
pub(crate) mod validation;

#[cfg(test)]
mod tests;

use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn now_millis() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as i64,
        Err(error) => -(error.duration().as_millis() as i64),
    }
}

pub(crate) fn now_iso() -> String {
    iso_utc(now_millis())
}

pub(crate) fn iso_utc(millis: i64) -> String {
    let seconds = millis.div_euclid(1_000);
    let day_seconds = seconds.rem_euclid(86_400);
    let date = civil_date(seconds.div_euclid(86_400));
    let hour = day_seconds / 3_600;
    let minute = day_seconds / 60 % 60;
    let second = day_seconds % 60;
    let millisecond = millis.rem_euclid(1_000);
    format!("{date}T{hour:02}:{minute:02}:{second:02}.{millisecond:03}Z")
}

fn civil_date(days_since_epoch: i64) -> String {
    // Convert days since 1970 using the Gregorian 400-year cycle, starting in March.
    let days = days_since_epoch + 719_468;
    let era = days.div_euclid(146_097);
    let day_in_era = days.rem_euclid(146_097);
    let year_in_era =
        (day_in_era - day_in_era / 1_460 + day_in_era / 36_524 - day_in_era / 146_096) / 365;
    let day_in_year = day_in_era - (365 * year_in_era + year_in_era / 4 - year_in_era / 100);
    let march_month = (5 * day_in_year + 2) / 153;
    let day = day_in_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = era * 400 + year_in_era + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[test]
fn formats_utc_at_epoch_and_leap_day() {
    assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso_utc(-1), "1969-12-31T23:59:59.999Z");
    assert_eq!(iso_utc(1_709_164_800_001), "2024-02-29T00:00:00.001Z");
}
