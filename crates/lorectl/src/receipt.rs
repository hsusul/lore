//! Convert a Unix timestamp in milliseconds to a UTC calendar date.

use time::OffsetDateTime;

pub(crate) fn date(ms: i64) -> Option<String> {
    let at = OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok()?;
    Some(at.date().to_string())
}
