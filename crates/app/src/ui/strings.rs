// SPDX-License-Identifier: Apache-2.0
//! String helpers for the shell.
//!
//! The shell never embeds translated text. Dotted keys are looked up through
//! [`crate::i18n::tr`], with a small set of runtime values (counts, byte sizes,
//! paths) formatted by the shell.

use crate::{tr, Locale};

/// Human byte size in the compact shell style. Decimal units are enough for a
/// browse surface; exact bytes are shown in the inspector.
pub fn bytes(size: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{size} B")
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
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
