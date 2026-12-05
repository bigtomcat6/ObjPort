// SPDX-License-Identifier: Apache-2.0
//! UI localization.
//!
//! Locale strings live in flat TOML files under `crates/app/locales/<locale>/`.
//! `window.toml` holds the shared application shell and `dialogs.toml` holds
//! dialog chrome. Renderers and dialogs must ask [`tr`] for text instead of
//! embedding Chinese (or any translated) literals in Rust source.
//!
//! The two locale directories must carry exactly the same key set. A unit test
//! enforces that, checks that English values stay untranslated, and scans UI
//! source for CJK text outside test modules.
//!
//! System detection uses the actual preferred-language global
//! ([`sys_locale`]); any Chinese primary language tag selects [`Locale::Zh`],
//! everything else falls back to [`Locale::En`]. `gpui-component` has a matching
//! embedded locale id (`en` / `zh-CN`), so the UI can pass [`set_component_locale`]
//! to localize built-in component labels as well.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The UI locales shipped by the application.
///
/// `En` is the default and fallback. `Zh` is Simplified Chinese (`zh-CN`).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Locale {
    /// English (also the fallback for every unsupported system locale).
    #[default]
    En,
    /// Simplified Chinese.
    Zh,
}

impl Locale {
    /// Compatibility alias for owners that used the explicit `ZhCn` spelling.
    #[allow(non_upper_case_globals)]
    pub const ZhCn: Self = Self::Zh;

    /// The stable locale id understood by `gpui-component` and used for
    /// direction/format switches.
    pub const fn id(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Zh => "zh-CN",
        }
    }

    /// Select a locale from a BCP 47 language tag. Only the primary language
    /// subtag is significant, so `zh`, `zh-CN`, `zh-Hans`, and `zh_CN` all map
    /// to [`Locale::Zh`]; every other tag maps to [`Locale::En`].
    pub fn from_locale_tag(tag: &str) -> Self {
        let primary = tag
            .split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if primary == "zh" {
            Self::Zh
        } else {
            Self::En
        }
    }

    /// Detect the current user's preferred locale. The UI must call this once
    /// on the foreground thread at startup; [`tr`] itself never reads a global.
    pub fn from_system() -> Self {
        sys_locale::get_locale()
            .as_deref()
            .map(Self::from_locale_tag)
            .unwrap_or_default()
    }
}

/// Returned when neither the requested locale nor the English fallback has a
/// key. It is deliberately visible rather than an empty string so a missing key
/// is caught during UI review instead of silently blanking a label.
pub const MISSING_TRANSLATION: &str = "missing translation";

/// Look up a UI string. English is the fallback, so a partially translated
/// Chinese table still shows English rather than a raw key or blank label.
pub fn tr(locale: Locale, key: &str) -> &'static str {
    if let Some(value) = table(locale).get(key) {
        return value;
    }
    if locale != Locale::En {
        if let Some(value) = table(Locale::En).get(key) {
            return value;
        }
    }
    MISSING_TRANSLATION
}

/// Apply the matching locale to `gpui-component`'s own labels (buttons, date
/// pickers and other built-in chrome). Call after `gpui_component::init` in the
/// application startup path.
pub fn set_component_locale(locale: Locale) {
    gpui_component::set_locale(locale.id());
}

type TranslationTable = HashMap<&'static str, &'static str>;

const EN_SOURCES: &[(&str, &str)] = &[
    (
        "locales/en/window.toml",
        include_str!("../locales/en/window.toml"),
    ),
    (
        "locales/en/dialogs.toml",
        include_str!("../locales/en/dialogs.toml"),
    ),
];

const ZH_SOURCES: &[(&str, &str)] = &[
    (
        "locales/zh-CN/window.toml",
        include_str!("../locales/zh-CN/window.toml"),
    ),
    (
        "locales/zh-CN/dialogs.toml",
        include_str!("../locales/zh-CN/dialogs.toml"),
    ),
];

fn table(locale: Locale) -> &'static TranslationTable {
    static EN: OnceLock<TranslationTable> = OnceLock::new();
    static ZH: OnceLock<TranslationTable> = OnceLock::new();
    match locale {
        Locale::En => EN.get_or_init(|| load(EN_SOURCES)),
        Locale::Zh => ZH.get_or_init(|| load(ZH_SOURCES)),
    }
}

fn load(sources: &'static [(&'static str, &'static str)]) -> TranslationTable {
    let mut table = TranslationTable::new();
    for (name, document) in sources {
        let parsed: toml::Table = document
            .parse()
            .unwrap_or_else(|error| panic!("invalid UI locale TOML {name}: {error}"));
        flatten(&mut table, None, &parsed, name);
    }
    table
}

fn flatten(table: &mut TranslationTable, prefix: Option<&str>, values: &toml::Table, source: &str) {
    for (key, value) in values {
        let full_key = match prefix {
            Some(prefix) => format!("{prefix}.{key}"),
            None => key.to_owned(),
        };
        match value {
            toml::Value::String(text) => {
                table.insert(leak(full_key), leak(text.to_owned()));
            }
            toml::Value::Table(nested) => {
                flatten(table, Some(&full_key), nested, source);
            }
            _ => panic!("UI locale TOML {source} must map keys to strings: {full_key}"),
        }
    }
}

fn leak(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;

    fn parse_sources(sources: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut aggregate = BTreeMap::new();
        for (name, document) in sources {
            let parsed: toml::Table = document
                .parse()
                .unwrap_or_else(|error| panic!("invalid UI locale TOML {name}: {error}"));
            let mut one_file = BTreeMap::new();
            flatten_strings(&mut one_file, None, &parsed, name);
            for (key, value) in one_file {
                assert!(
                    aggregate.insert(key.clone(), value).is_none(),
                    "duplicate UI locale key {key} in {name}"
                );
            }
        }
        aggregate
    }

    fn flatten_strings(
        table: &mut BTreeMap<String, String>,
        prefix: Option<&str>,
        values: &toml::Table,
        source: &str,
    ) {
        for (key, value) in values {
            let full_key = match prefix {
                Some(prefix) => format!("{prefix}.{key}"),
                None => key.to_owned(),
            };
            match value {
                toml::Value::String(text) => {
                    table.insert(full_key, text.to_owned());
                }
                toml::Value::Table(nested) => {
                    flatten_strings(table, Some(&full_key), nested, source);
                }
                _ => panic!("UI locale TOML {source} must map keys to strings: {full_key}"),
            }
        }
    }

    fn contains_cjk(text: &str) -> bool {
        text.chars().any(is_cjk)
    }

    fn is_cjk(character: char) -> bool {
        matches!(
            character,
            '\u{3400}'..='\u{4dbf}'
                | '\u{4e00}'..='\u{9fff}'
                | '\u{f900}'..='\u{faff}'
                | '\u{20000}'..='\u{2fa1f}'
        )
    }

    fn rust_files(directory: &Path, output: &mut Vec<PathBuf>) {
        let entries = fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", directory.display()));
        for entry in entries {
            let entry = entry.expect("UI source directory entry");
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, output);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                output.push(path);
            }
        }
    }

    fn ui_rust_files() -> Vec<PathBuf> {
        let app_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let ui_root = app_root.join("src/ui");
        let mut files = Vec::new();
        rust_files(&ui_root, &mut files);
        files.sort();
        assert!(!files.is_empty(), "expected UI Rust sources under src/ui");

        let main = app_root.join("src/main.rs");
        if main.is_file() {
            files.push(main);
        }
        files
    }

    fn production_source(source: &str) -> &str {
        // Test-only fixtures are allowed to spell translated expectations.
        source
            .split_once("#[cfg(test)]")
            .map_or(source, |(production, _)| production)
    }

    fn literal_tr_keys(source: &str) -> Vec<&str> {
        fn skip_whitespace(bytes: &[u8], mut index: usize) -> usize {
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            index
        }

        let bytes = source.as_bytes();
        let mut keys = Vec::new();
        let mut search_from = 0;
        while let Some(relative) = source[search_from..].find("tr(") {
            let call = search_from + relative;
            search_from = call + 3;

            // Skip identifiers such as `attr(` that merely end in `tr(`.
            let before = source[..call].chars().next_back();
            if before.is_some_and(|character| character.is_alphanumeric() || character == '_') {
                continue;
            }

            let mut index = call + 3;
            let mut depth = 0_u32;
            let mut in_string = false;
            let mut escaped = false;
            let mut comma = None;
            while index < bytes.len() {
                let byte = bytes[index];
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        in_string = false;
                    }
                } else {
                    match byte {
                        b'"' => in_string = true,
                        b'(' | b'[' | b'{' => depth += 1,
                        b')' | b']' | b'}' => {
                            if depth == 0 {
                                break;
                            }
                            depth -= 1;
                        }
                        b',' if depth == 0 => {
                            comma = Some(index);
                            break;
                        }
                        _ => {}
                    }
                }
                index += 1;
            }

            let Some(comma) = comma else {
                continue;
            };
            let mut index = skip_whitespace(bytes, comma + 1);
            if bytes.get(index) == Some(&b'&') {
                index = skip_whitespace(bytes, index + 1);
            }
            if bytes.get(index) != Some(&b'"') {
                continue;
            }

            let value_start = index + 1;
            index = value_start;
            let mut value_end = None;
            while index < bytes.len() {
                match bytes[index] {
                    b'\\' => index = (index + 2).min(bytes.len()),
                    b'"' => {
                        value_end = Some(index);
                        break;
                    }
                    _ => index += 1,
                }
            }
            if let Some(value_end) = value_end {
                let key = &source[value_start..value_end];
                if key.contains('.') {
                    keys.push(key);
                }
                search_from = value_end + 1;
            }
        }
        keys
    }

    #[test]
    fn locale_key_sets_match_exactly() {
        let english = parse_sources(EN_SOURCES);
        let chinese = parse_sources(ZH_SOURCES);
        let english_keys: BTreeSet<_> = english.keys().cloned().collect();
        let chinese_keys: BTreeSet<_> = chinese.keys().cloned().collect();
        assert_eq!(
            english_keys, chinese_keys,
            "en and zh-CN locale files must carry exactly the same keys"
        );
    }

    #[test]
    fn locale_keys_and_values_are_nonempty() {
        for sources in [EN_SOURCES, ZH_SOURCES] {
            for (key, value) in parse_sources(sources) {
                assert!(!key.trim().is_empty(), "locale key must not be empty");
                assert!(
                    !value.trim().is_empty(),
                    "locale value for {key} must not be empty"
                );
            }
        }
    }

    #[test]
    fn english_source_has_no_translated_cjk_text() {
        for (name, document) in EN_SOURCES {
            let parsed: toml::Table = document
                .parse()
                .unwrap_or_else(|error| panic!("invalid UI locale TOML {name}: {error}"));
            let mut values = BTreeMap::new();
            flatten_strings(&mut values, None, &parsed, name);
            for (key, value) in values {
                assert!(
                    !contains_cjk(&key),
                    "English locale keys must stay untranslated: {key}"
                );
                assert!(
                    !contains_cjk(&value),
                    "English locale value for {key} contains CJK text"
                );
            }
        }
    }

    #[test]
    fn chinese_source_is_actually_translated() {
        let chinese = parse_sources(ZH_SOURCES);
        assert!(
            chinese.values().any(|value| contains_cjk(value)),
            "the zh-CN locale must contain translated text"
        );
    }

    #[test]
    fn known_shell_and_dialog_keys_translate() {
        assert_eq!(tr(Locale::En, "app.title"), "ObjPort");
        assert_eq!(tr(Locale::ZhCn, "app.title"), "ObjPort");
        assert_eq!(tr(Locale::En, "dialog.cancel"), "Cancel");
        assert!(contains_cjk(tr(Locale::Zh, "dialog.cancel")));
        assert!(contains_cjk(tr(Locale::Zh, "nav.settings")));
    }

    #[test]
    fn upload_skip_review_keys_translate_in_both_locales() {
        for key in [
            "panel.jobSkippedRemoteExisting",
            "panel.pendingSkipReview",
            "panel.skipReviewKey",
            "panel.skipReviewLocalPath",
            "panel.skipReviewLocalSize",
            "panel.skipReviewRemoteSize",
            "panel.skipReviewClass",
            "panel.skipReviewLastModified",
            "panel.skipReviewUnknown",
            "panel.skipReviewConfirm",
            "panel.skipReviewSelectAll",
            "panel.skipReviewConfirmSelected",
            "panel.uploadBatchRemoteSkips",
            "panel.skipReviewIntro",
            "upload.duplicateScopeNote",
        ] {
            for locale in [Locale::En, Locale::Zh] {
                assert_ne!(
                    tr(locale, key),
                    MISSING_TRANSLATION,
                    "{key} must exist for {locale:?}"
                );
            }
        }
        assert!(contains_cjk(tr(Locale::Zh, "panel.skipReviewConfirm")));
    }

    #[test]
    fn missing_key_is_visible_and_not_empty() {
        assert_eq!(tr(Locale::En, "no.such.key"), MISSING_TRANSLATION);
        assert_eq!(tr(Locale::Zh, "no.such.key"), MISSING_TRANSLATION);
    }

    #[test]
    fn locale_tags_select_chinese_for_any_zh_variant() {
        for tag in ["zh", "zh-CN", "zh-Hans", "zh-Hans-CN", "zh_CN", "ZH-TW"] {
            assert_eq!(Locale::from_locale_tag(tag), Locale::Zh, "tag {tag}");
        }
        for tag in ["en", "en-US", "fr", "ja-JP", ""] {
            assert_eq!(Locale::from_locale_tag(tag), Locale::En, "tag {tag}");
        }
    }

    #[test]
    fn component_locale_ids_are_the_shipped_component_ids() {
        assert_eq!(Locale::En.id(), "en");
        assert_eq!(Locale::Zh.id(), "zh-CN");
        assert_eq!(Locale::ZhCn, Locale::Zh);

        // Owners that spell the variant `ZhCn` must also be able to match it.
        let matched = match Locale::Zh {
            Locale::ZhCn => true,
            Locale::En => false,
        };
        assert!(matched);
    }

    #[test]
    fn ui_sources_have_no_cjk_literals_outside_tests() {
        fn production_cjk(source: &str) -> Option<(usize, char)> {
            for (line_number, line) in production_source(source).lines().enumerate() {
                // Comments may describe the UI in any language; only executable
                // code must reach translated text through `i18n::tr`.
                let code = line.split("//").next().unwrap_or_default();
                if let Some(character) = code.chars().find(|character| is_cjk(*character)) {
                    return Some((line_number + 1, character));
                }
            }
            None
        }

        for path in ui_rust_files() {
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            if let Some((line, character)) = production_cjk(&source) {
                panic!(
                    "{}:{line} contains CJK character {character:?} outside a test module; use i18n::tr",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn every_literal_ui_translation_key_exists_in_both_locales() {
        let english = parse_sources(EN_SOURCES);
        let chinese = parse_sources(ZH_SOURCES);
        for path in ui_rust_files() {
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            for key in literal_tr_keys(production_source(&source)) {
                assert!(
                    english.contains_key(key),
                    "{} uses translation key {key:?} missing from the en locale",
                    path.display()
                );
                assert!(
                    chinese.contains_key(key),
                    "{} uses translation key {key:?} missing from the zh-CN locale",
                    path.display()
                );
            }
        }
    }
}
