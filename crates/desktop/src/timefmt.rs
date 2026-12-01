//! Human-readable timestamps of the transcript rows (TASK-112): `HH:MM`
//! for today, `DD.MM HH:MM` for older, in the local timezone. The wire
//! carries the record's RFC 3339 timestamp as written (UTC); the client
//! formats it — the hub never does.

use time::OffsetDateTime;

/// The label of a row's `at`; `None` when it is absent or does not parse
/// (a row without a timestamp shows none, never a made-up one).
pub fn human(at: &str) -> Option<String> {
    let at = OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).ok()?;
    Some(label(at, OffsetDateTime::now_utc(), local_offset()))
}

/// [`human`] with the clock and the offset given: the pure core the tests
/// drive.
pub fn label(at: OffsetDateTime, now: OffsetDateTime, offset: time::UtcOffset) -> String {
    let local = at.to_offset(offset);
    let now = now.to_offset(offset);
    let hm = format!("{:02}:{:02}", local.hour(), local.minute());
    if (local.year(), local.month(), local.day()) == (now.year(), now.month(), now.day()) {
        hm
    } else {
        format!("{:02}.{:02} {hm}", local.day(), u8::from(local.month()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn local_offset() -> time::UtcOffset {
    time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC)
}

/// The browser knows the offset; `time` does not on wasm.
#[cfg(target_arch = "wasm32")]
fn local_offset() -> time::UtcOffset {
    let minutes_west = js_sys::Date::new_0().get_timezone_offset();
    time::UtcOffset::from_whole_seconds((-minutes_west * 60.0) as i32)
        .unwrap_or(time::UtcOffset::UTC)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).unwrap()
    }

    #[test]
    fn today_is_hh_mm_and_older_carries_the_date() {
        let offset = time::UtcOffset::from_whole_seconds(3 * 3600).unwrap();
        let now = at("2026-12-01T20:00:00Z");
        // 22:30 local, same local day.
        assert_eq!(label(at("2026-12-01T19:30:00Z"), now, offset), "22:30");
        // 20:15 UTC is 23:15 local on the 30th: an older local day.
        assert_eq!(
            label(at("2026-11-30T20:15:00Z"), now, offset),
            "30.11 23:15"
        );
        // UTC midnight edge: 22:30 UTC on the 30th is already the 1st local.
        assert_eq!(label(at("2026-11-30T22:30:00Z"), now, offset), "01:30");
    }
}
