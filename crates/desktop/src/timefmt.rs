//! Human-readable timestamps of the transcript rows (TASK-112): `HH:MM`
//! for today, `DD.MM HH:MM` for older, in the local timezone. The wire
//! carries the record's RFC 3339 timestamp as written (UTC); the client
//! formats it — the hub never does.
//!
//! Each moment gets the offset OF ITS OWN DATE (TASK-112 A3): a July
//! record read in winter is shown with July's DST rules, not today's —
//! `time` only knows the current offset, so the platforms answer:
//! `SystemTimeToTzSpecificLocalTime` on Windows, `localtime_r` on Unix,
//! `Date::getTimezoneOffset` of the record's date in the browser.

use time::OffsetDateTime;

/// The label of a row's `at`; `None` when it is absent or does not parse
/// (a row without a timestamp shows none, never a made-up one).
pub fn human(at: &str) -> Option<String> {
    let at = OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).ok()?;
    let now = OffsetDateTime::now_utc();
    Some(label(
        at.to_offset(local_offset_at(at)),
        now.to_offset(local_offset_at(now)),
    ))
}

/// The generated name of a pasted image (TASK-113), in the local time of
/// the paste: `clipboard-YYYYMMDD-HHMMSS.png`. Pure; the tests drive it
/// with a fixed instant and offset.
pub fn clipboard_name(at: OffsetDateTime, offset: time::UtcOffset) -> String {
    let local = at.to_offset(offset);
    format!(
        "clipboard-{:04}{:02}{:02}-{:02}{:02}{:02}.png",
        local.year(),
        u8::from(local.month()),
        local.day(),
        local.hour(),
        local.minute(),
        local.second(),
    )
}

/// The name for a just-pasted image. The clock is platform-split: the
/// locked `time` has no wasm feature, so its `now_utc` would panic in the
/// browser (std `SystemTime::now` is unimplemented there); the browser
/// answers through `js_sys::Date`.
pub fn clipboard_now() -> String {
    #[cfg(not(target_arch = "wasm32"))]
    let now = OffsetDateTime::now_utc();
    #[cfg(target_arch = "wasm32")]
    let now = match OffsetDateTime::from_unix_timestamp_nanos((js_sys::Date::now() * 1e6) as i128) {
        Ok(now) => now,
        // A browser clock outside the representable range: a fixed name.
        Err(_) => return "clipboard.png".to_owned(),
    };
    clipboard_name(now, local_offset_at(now))
}

/// [`human`]'s pure core: both moments already in their own local time
/// (each with the offset of its own date), the tests drive it directly.
pub fn label(local: OffsetDateTime, now: OffsetDateTime) -> String {
    let hm = format!("{:02}:{:02}", local.hour(), local.minute());
    if (local.year(), local.month(), local.day()) == (now.year(), now.month(), now.day()) {
        hm
    } else {
        format!("{:02}.{:02} {hm}", local.day(), u8::from(local.month()))
    }
}

/// The local offset in effect AT `at` (its date's DST rules), UTC when the
/// platform cannot say.
#[cfg(windows)]
fn local_offset_at(at: OffsetDateTime) -> time::UtcOffset {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
    // SYSTEMTIME takes UTC: an RFC 3339 `at` carrying its own offset must
    // be normalized first, or its offset-local fields are passed as UTC and
    // the zone's offset is applied on top of the record's one (TASK-112).
    let at = at.to_offset(time::UtcOffset::UTC);
    let utc = SYSTEMTIME {
        wYear: at.year() as u16,
        wMonth: u8::from(at.month()) as u16,
        wDay: at.day() as u16,
        wHour: at.hour() as u16,
        wMinute: at.minute() as u16,
        wSecond: at.second() as u16,
        wDayOfWeek: 0,
        wMilliseconds: 0,
    };
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // A null zone is the system's current one, with the DST rules of the
    // GIVEN date applied.
    if unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } == 0 {
        return time::UtcOffset::UTC;
    }
    let Ok(month) = time::Month::try_from(local.wMonth as u8) else {
        return time::UtcOffset::UTC;
    };
    let shifted = time::Date::from_calendar_date(local.wYear as i32, month, local.wDay as u8)
        .and_then(|date| date.with_hms(local.wHour as u8, local.wMinute as u8, local.wSecond as u8))
        .map(|dt| dt.assume_utc().unix_timestamp());
    let Ok(shifted) = shifted else {
        return time::UtcOffset::UTC;
    };
    time::UtcOffset::from_whole_seconds((shifted - at.unix_timestamp()) as i32)
        .unwrap_or(time::UtcOffset::UTC)
}

/// The local offset in effect AT `at`: `localtime_r` applies the zone's
/// DST rules of that date.
#[cfg(all(unix, not(target_arch = "wasm32")))]
fn local_offset_at(at: OffsetDateTime) -> time::UtcOffset {
    let seconds: libc::time_t = at.unix_timestamp() as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&seconds, &mut out) }.is_null() {
        return time::UtcOffset::UTC;
    }
    time::UtcOffset::from_whole_seconds(out.tm_gmtoff as i32).unwrap_or(time::UtcOffset::UTC)
}

/// The browser knows the offset of any date; `time` does not on wasm.
#[cfg(target_arch = "wasm32")]
fn local_offset_at(at: OffsetDateTime) -> time::UtcOffset {
    let millis = (at.unix_timestamp_nanos() / 1_000_000) as f64;
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from(millis));
    // Minutes west of UTC AT THAT DATE: its own DST rules.
    let minutes_west = date.get_timezone_offset();
    time::UtcOffset::from_whole_seconds((-minutes_west * 60.0) as i32)
        .unwrap_or(time::UtcOffset::UTC)
}

#[cfg(not(any(windows, unix, target_arch = "wasm32")))]
fn local_offset_at(_: OffsetDateTime) -> time::UtcOffset {
    time::UtcOffset::UTC
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).unwrap()
    }

    fn shifted(text: &str, seconds: i32) -> OffsetDateTime {
        at(text).to_offset(time::UtcOffset::from_whole_seconds(seconds).unwrap())
    }

    #[test]
    fn today_is_hh_mm_and_older_carries_the_date() {
        let summer = 3 * 3600;
        let now = shifted("2026-12-01T20:00:00Z", summer);
        // 22:30 local, same local day.
        assert_eq!(label(shifted("2026-12-01T19:30:00Z", summer), now), "22:30");
        // 20:15 UTC is 23:15 local on the 30th: an older local day.
        assert_eq!(
            label(shifted("2026-11-30T20:15:00Z", summer), now),
            "30.11 23:15"
        );
        // UTC midnight edge: 22:30 UTC on the 30th is already the 1st local.
        assert_eq!(label(shifted("2026-11-30T22:30:00Z", summer), now), "01:30");
    }

    /// A3 (TASK-112): each moment carries the offset of its OWN date. A
    /// July record near midnight read in winter (Europe/Berlin: +2 then,
    /// +1 now) is `02.07 00:30` — with today's offset applied to it the
    /// date AND the time would both be wrong (`01.07 23:30`).
    #[test]
    fn a_summer_record_keeps_its_summer_offset_in_winter() {
        let july = 2 * 3600;
        let winter = 3600;
        let now = shifted("2026-12-15T10:00:00Z", winter);
        assert_eq!(
            label(shifted("2026-07-01T22:30:00Z", july), now),
            "02.07 00:30"
        );
    }

    /// The same moment spelled with a non-zero RFC 3339 offset labels
    /// exactly like its UTC spelling (TASK-112 QA): the Windows branch
    /// filled the UTC `SYSTEMTIME` from the offset-local fields and
    /// shifted the record twice. Zone-independent: both spellings must
    /// get one offset and one label on any machine.
    #[test]
    fn an_offset_spelling_labels_like_its_utc_spelling() {
        let utc = at("2026-07-01T22:30:00Z");
        let offset = at("2026-07-02T00:30:00+02:00");
        assert_eq!(utc.unix_timestamp(), offset.unix_timestamp());
        assert_eq!(local_offset_at(utc), local_offset_at(offset));
        let now = at("2026-12-15T10:00:00Z");
        let now_local = now.to_offset(local_offset_at(now));
        assert_eq!(
            label(utc.to_offset(local_offset_at(utc)), now_local),
            label(offset.to_offset(local_offset_at(offset)), now_local),
        );
    }

    /// TASK-113: the pasted image's name carries the paste's LOCAL stamp —
    /// 22:30:45 UTC at +03:00 is already the next day's 01:30:45.
    #[test]
    fn a_pasted_image_name_carries_the_local_stamp() {
        let at = at("2026-12-01T22:30:45Z");
        let offset = time::UtcOffset::from_whole_seconds(3 * 3600).unwrap();
        assert_eq!(clipboard_name(at, offset), "clipboard-20261202-013045.png");
        assert_eq!(
            clipboard_name(at, time::UtcOffset::UTC),
            "clipboard-20261201-223045.png"
        );
    }
}
