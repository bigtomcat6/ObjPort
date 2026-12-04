// SPDX-License-Identifier: Apache-2.0
//! String helpers for the shell.
//!
//! The shell never embeds translated text. Dotted keys are looked up through
//! [`crate::i18n::tr`], with a small set of runtime values (counts, byte sizes,
//! paths) formatted by the shell.

use crate::{browser_state::InspectorRestoreState, tr, Locale};

/// Human byte size in the compact shell style. Every visible size, speed and
/// fragment byte count uses this one IEC family (B, KiB, MiB, GiB, TiB) so the
/// object table, transfer panel and dialogs never mix decimal and binary units.
pub fn bytes(size: u64) -> String {
    crate::estimate::format_bytes(size)
}

/// Exact byte display used by the inspector.
pub fn exact_bytes(size: u64) -> String {
    let digits = size.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(character);
    }
    format!("{grouped} B")
}

/// Unsigned `oss://bucket/key` reference used by copy actions.
///
/// Never a signed URL or public share link: it is only a stable display/copy
/// form for the currently selected location.
pub fn object_reference(bucket: &str, key: &str) -> String {
    format!("oss://{bucket}/{}", key.trim_start_matches('/'))
}

/// Parse the provider restore expiry into Unix seconds.
///
/// OSS returns an HTTP-date (`Fri, 21 Dec 2012 00:00:00 GMT`) and the demo
/// fixtures use ISO-8601 (`2026-12-09T18:00:00Z`). Both forms describe the same
/// UTC instant, so the readable form and the day countdown stay consistent.
pub fn parse_utc_seconds(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.contains(',') {
        return parse_rfc1123(value);
    }
    let (date, time) = value
        .split_once('T')
        .or_else(|| value.split_once(' ').filter(|(left, _)| left.contains('-')))?;
    let mut date = date.split('-');
    let year = date.next()?.parse::<i64>().ok()?;
    let month = date.next()?.parse::<i64>().ok()?;
    let day = date.next()?.parse::<i64>().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset_seconds) = parse_time_with_offset(time)?;
    let seconds = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(clock)?;
    seconds.checked_sub(offset_seconds)
}

fn parse_rfc1123(value: &str) -> Option<i64> {
    let rest = value.split_once(", ").map_or(value, |(_, rest)| rest);
    let mut parts = rest.split_whitespace();
    let day = parts.next()?.parse::<i64>().ok()?;
    let month = month_number(parts.next()?)?;
    let year = parts.next()?.parse::<i64>().ok()?;
    let (clock, _) = parse_time_with_offset(parts.next()?)?;
    let offset = parts.next().and_then(parse_numeric_offset).unwrap_or(0);
    let seconds = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(clock)?;
    seconds.checked_sub(offset)
}

fn month_number(name: &str) -> Option<i64> {
    let name = name.get(..3)?.to_ascii_lowercase();
    Some(match name.as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    })
}

fn parse_numeric_offset(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("gmt") || value.eq_ignore_ascii_case("utc") {
        return Some(0);
    }
    let (sign, digits) = if let Some(rest) = value.strip_prefix('+') {
        (1, rest)
    } else if let Some(rest) = value.strip_prefix('-') {
        (-1, rest)
    } else {
        return None;
    };
    let digits = digits.replace(':', "");
    if digits.len() != 4 {
        return None;
    }
    let hours = digits.get(..2)?.parse::<i64>().ok()?;
    let minutes = digits.get(2..)?.parse::<i64>().ok()?;
    Some(sign * (hours * 3_600 + minutes * 60))
}

fn parse_time_with_offset(value: &str) -> Option<(i64, i64)> {
    let value = value.trim();
    let (clock, offset_seconds) = if let Some(clock) = value.strip_suffix('Z') {
        (clock, 0)
    } else if let Some(clock) = value.strip_suffix("GMT") {
        (clock.trim_end(), 0)
    } else if let Some((clock, offset)) = value.split_once('+') {
        (clock, parse_numeric_offset(&format!("+{offset}"))?)
    } else {
        (value, 0)
    };
    let clock = clock.split('.').next().unwrap_or(clock);
    let mut parts = clock.split(':');
    let hours = parts.next()?.trim().parse::<i64>().ok()?;
    let minutes = parts.next()?.trim().parse::<i64>().ok()?;
    let seconds = parts.next().unwrap_or("0").trim().parse::<i64>().ok()?;
    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) || !(0..=60).contains(&seconds) {
        return None;
    }
    Some((hours * 3_600 + minutes * 60 + seconds, offset_seconds))
}

/// Format Unix seconds as a compact UTC date/time for the shell.
pub fn format_utc_seconds(seconds: i64) -> String {
    let day = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, date) = civil_from_days(day);
    format!(
        "{year:04}-{month:02}-{date:02} {:02}:{:02} UTC",
        time / 3_600,
        (time % 3_600) / 60
    )
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_adjusted = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_adjusted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Current Unix time in seconds. Used only for the local expiry countdown.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

/// Readable expiry plus whole days left. The count rounds up so a fresh 7-day
/// restore still reads "7 days left"; a non-positive remainder reads "expired".
pub fn restore_expiry_summary(expiry: &str, locale: Locale, now: i64) -> Option<String> {
    let seconds = parse_utc_seconds(expiry)?;
    let readable = format_utc_seconds(seconds);
    let remaining = seconds.checked_sub(now)?;
    let days = if remaining <= 0 {
        0
    } else {
        (remaining + 86_399) / 86_400
    };
    Some(if days <= 0 {
        format!("{readable} · {}", tr(locale, "restore.expired"))
    } else {
        let key = if days == 1 {
            "restore.dayLeft"
        } else {
            "restore.daysLeft"
        };
        format!(
            "{readable} · {}",
            tr(locale, key).replace("{count}", &days.to_string())
        )
    })
}

pub(super) fn restore_label(locale: Locale, state: &InspectorRestoreState) -> &'static str {
    let key = match state {
        InspectorRestoreState::Standard => "restore.standard",
        InspectorRestoreState::Unrestored => "restore.unrestored",
        InspectorRestoreState::InProgress => "restore.inProgress",
        InspectorRestoreState::Restored { .. } => "restore.restored",
    };
    tr(locale, key)
}

/// Format a count compactly.
pub fn count(count: usize) -> String {
    if count < 1000 {
        count.to_string()
    } else if count < 1_000_000 {
        format!("{:.1}k", count as f64 / 1000.0)
    } else {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    }
}

/// The localized storage class label.
pub fn class_label(locale: Locale, class: objport_core::StorageClass) -> &'static str {
    match class {
        objport_core::StorageClass::Standard => tr(locale, "class.standard"),
        objport_core::StorageClass::Ia => tr(locale, "class.ia"),
        objport_core::StorageClass::Archive => tr(locale, "class.archive"),
        objport_core::StorageClass::ColdArchive => tr(locale, "class.coldArchive"),
        objport_core::StorageClass::DeepColdArchive => tr(locale, "class.deepColdArchive"),
    }
}
