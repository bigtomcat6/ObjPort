// SPDX-License-Identifier: Apache-2.0
//! Persistent right-hand property inspector.

use gpui::{div, prelude::*, px, IntoElement, Window};
use gpui_component::{h_flex, v_flex};

use crate::browser_state::{InspectorKind, InspectorRestoreState, InspectorView};
use crate::ui::shell::ObjPortApp;
use crate::ui::strings::{
    bytes, exact_bytes, format_utc_seconds, parse_utc_seconds, restore_expiry_summary,
    restore_label, unix_now,
};
use crate::ui::theme::{hairline, ShellColors, PANEL_HEADER_HEIGHT};
use crate::ui::widgets::{action_button, kv_row, pill};
use crate::{tr, Locale};

impl ObjPortApp {
    pub(crate) fn render_inspector(
        &mut self,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let colors = self.colors(cx);
        let locale = self.locale;
        let inspector = self.browser.inspector();
        v_flex()
            .id("inspector")
            .h_full()
            .bg(colors.sidebar)
            .border_l(hairline())
            .border_color(colors.border)
            .child(
                h_flex()
                    .h(px(PANEL_HEADER_HEIGHT))
                    .px(px(14.0))
                    .items_center()
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(colors.muted)
                    .child(tr(locale, "inspector.title")),
            )
            .child(
                div()
                    .id("inspector-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(14.0))
                    .pb(px(14.0))
                    .child(match inspector.kind {
                        InspectorKind::Empty => self
                            .render_inspector_empty(colors, locale)
                            .into_any_element(),
                        InspectorKind::Folder => self
                            .render_inspector_folder(&inspector, colors, locale, cx)
                            .into_any_element(),
                        InspectorKind::Object => self
                            .render_inspector_object(&inspector, colors, locale, cx)
                            .into_any_element(),
                    }),
            )
    }

    fn render_inspector_empty(&self, colors: ShellColors, locale: Locale) -> impl IntoElement {
        div()
            .pt(px(4.0))
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(tr(locale, "inspector.empty"))
    }

    fn render_inspector_folder(
        &mut self,
        inspector: &InspectorView,
        colors: ShellColors,
        locale: Locale,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let mut fields = Vec::new();
        fields.push(kv_row(
            tr(locale, "inspector.type"),
            tr(locale, "objects.folderEnding"),
            colors,
        ));
        if let Some(path) = &inspector.path {
            fields.push(kv_row(tr(locale, "inspector.path"), path.clone(), colors));
        }
        fields.push(kv_row(
            tr(locale, "inspector.size"),
            tr(locale, "objects.folderSize"),
            colors,
        ));
        let open = self.browser.active_folder().cloned();
        let weak = cx.entity().downgrade();
        v_flex()
            .gap(px(12.0))
            .child(self.inspector_heading(
                inspector.name.clone().unwrap_or_default(),
                true,
                colors,
                locale,
            ))
            .child(v_flex().gap(px(8.0)).children(fields))
            .child(
                div().pt(px(4.0)).flex().gap(px(6.0)).child(
                    action_button(
                        "inspector-open",
                        "icons/folder-open.svg",
                        tr(locale, "inspector.open"),
                        open.is_some(),
                        colors,
                    )
                    .on_click(move |_, _, cx| {
                        if let Some(folder) = open.clone() {
                            if let Some(this) = weak.upgrade() {
                                this.update(cx, |this, cx| {
                                    this.activate_folder(folder.clone(), cx);
                                });
                            }
                        }
                    }),
                ),
            )
    }

    fn inspector_heading(
        &self,
        name: String,
        folder: bool,
        colors: ShellColors,
        locale: Locale,
    ) -> impl IntoElement {
        let _ = (colors, locale);
        h_flex()
            .pt(px(2.0))
            .gap(px(8.0))
            .min_w_0()
            .child(
                gpui::svg()
                    .path(if folder {
                        "icons/folder.svg"
                    } else {
                        "icons/file.svg"
                    })
                    .flex_none()
                    .size(px(20.0))
                    .text_color(colors.folder_stroke),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(14.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(colors.strong)
                    .truncate()
                    .child(name),
            )
    }

    fn render_inspector_object(
        &mut self,
        inspector: &InspectorView,
        colors: ShellColors,
        locale: Locale,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let mut fields = Vec::new();
        // The status row and primary action must agree when a cached copy expires.
        let now = unix_now();
        let effective_restore = inspector
            .restore
            .clone()
            .map(|state| effective_restore_state(state, now));
        if let Some(path) = &inspector.path {
            fields.push(kv_row(tr(locale, "inspector.path"), path.clone(), colors));
        }
        if let Some(size) = inspector.size {
            fields.push(kv_row(
                tr(locale, "inspector.size"),
                format!("{} ({})", bytes(size), exact_bytes(size)),
                colors,
            ));
        }
        if let Some(modified) = &inspector.last_modified {
            fields.push(kv_row(
                tr(locale, "inspector.modified"),
                modified.clone(),
                colors,
            ));
        }
        if let Some((reported, effective)) =
            inspector.restore.as_ref().zip(effective_restore.as_ref())
        {
            fields.extend(
                inspector_restore_fields(reported, effective, locale, now, local_utc_offset)
                    .map(|(label, value)| kv_row(label, value, colors)),
            );
        }
        if let Some(etag) = &inspector.etag {
            fields.push(kv_row(tr(locale, "inspector.etag"), etag.clone(), colors));
        }
        if let Some(crc) = &inspector.crc64_xz {
            fields.push(kv_row(tr(locale, "inspector.crc64"), crc.clone(), colors));
        }
        if let Some(hint) = &inspector.manifest_hint {
            fields.push(kv_row(
                tr(locale, "inspector.localRecords"),
                hint.label.clone(),
                colors,
            ));
        } else {
            fields.push(kv_row(
                tr(locale, "inspector.localRecords"),
                tr(locale, "inspector.noManifest"),
                colors,
            ));
        }
        for (key, value) in &inspector.metadata {
            fields.push(kv_row(key.clone(), value.clone(), colors));
        }

        let selection_count = inspector.selection_count;
        let head_loading = inspector.head_loading;
        let weak = cx.entity().downgrade();
        let primary_weak = weak.clone();
        let copy_path_weak = weak.clone();
        let path = inspector
            .path
            .as_deref()
            .zip(self.browser.active_folder())
            .map(|(key, folder)| super::objects::copy_reference(folder.bucket().name(), key));
        let download = matches!(
            effective_restore.as_ref(),
            Some(InspectorRestoreState::Standard | InspectorRestoreState::Restored { .. })
        );
        let restore = matches!(
            effective_restore.as_ref(),
            Some(InspectorRestoreState::Unrestored)
        );
        let restoring = matches!(
            effective_restore.as_ref(),
            Some(InspectorRestoreState::InProgress)
        );

        v_flex()
            .gap(px(12.0))
            .child(self.inspector_heading(
                inspector.name.clone().unwrap_or_default(),
                false,
                colors,
                locale,
            ))
            .when(selection_count > 1, |this| {
                this.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(colors.muted)
                        .child(format!(
                            "{} {}",
                            selection_count,
                            tr(locale, "inspector.multi")
                        )),
                )
            })
            .when_some(inspector.storage_class, |this, class| {
                this.child(div().flex().child(pill(
                    crate::ui::strings::class_label(locale, class),
                    class_background(class, colors),
                    class_foreground(class, colors),
                )))
            })
            .child(v_flex().gap(px(8.0)).children(fields))
            .when(head_loading, |this| {
                this.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(colors.muted)
                        .child(tr(locale, "inspector.awaitingDetails")),
                )
            })
            .child(
                h_flex()
                    .pt(px(4.0))
                    .gap(px(6.0))
                    .flex_wrap()
                    .child({
                        let label = if restoring {
                            tr(locale, "inspector.restoring")
                        } else if restore {
                            tr(locale, "inspector.restoreAction")
                        } else {
                            tr(locale, "inspector.download")
                        };
                        action_button(
                            "inspector-primary",
                            if restore || restoring {
                                "icons/restore.svg"
                            } else {
                                "icons/download.svg"
                            },
                            label,
                            download || restore,
                            colors,
                        )
                        .on_click(move |_, window, cx| {
                            if let Some(this) = primary_weak.upgrade() {
                                this.update(cx, |this, cx| {
                                    if download {
                                        this.download_selection(window, cx);
                                    } else if restore {
                                        this.begin_restore_selection(cx);
                                    }
                                    window.focus(&this.focus_handle);
                                    cx.notify();
                                });
                            }
                        })
                    })
                    .when_some(inspector.storage_class, |this, _| {
                        this.child(
                            action_button(
                                "inspector-class",
                                "icons/transfer.svg",
                                tr(locale, "objects.changeClass"),
                                true,
                                colors,
                            )
                            .on_click(cx.listener(
                                |this: &mut ObjPortApp, _, window, cx| {
                                    this.begin_change_class(window, cx);
                                },
                            )),
                        )
                    })
                    .child(
                        action_button(
                            "inspector-copy",
                            "icons/copy.svg",
                            tr(locale, "inspector.copyPath"),
                            path.is_some(),
                            colors,
                        )
                        .on_click(move |_, _, cx| {
                            if let Some(this) = copy_path_weak.upgrade() {
                                this.update(cx, |this, cx| {
                                    if let Some(path) = path.clone() {
                                        this.copy_text(cx, path);
                                    }
                                    cx.notify();
                                });
                            }
                        }),
                    ),
            )
    }
}

fn class_background(class: objport_core::StorageClass, colors: ShellColors) -> gpui::Hsla {
    match class {
        objport_core::StorageClass::Standard | objport_core::StorageClass::Ia => colors.std_bg,
        _ => colors.deep_bg,
    }
}

fn class_foreground(class: objport_core::StorageClass, colors: ShellColors) -> gpui::Hsla {
    match class {
        objport_core::StorageClass::Standard | objport_core::StorageClass::Ia => colors.std_text,
        _ => colors.deep_text,
    }
}

fn inspector_restore_fields(
    reported: &InspectorRestoreState,
    effective: &InspectorRestoreState,
    locale: Locale,
    now: i64,
    offset_at: impl FnOnce(i64) -> Option<i64>,
) -> impl Iterator<Item = (&'static str, String)> {
    let expiry = match reported {
        InspectorRestoreState::Restored { expiry } => {
            let value = expiry_parts(expiry, locale, now, offset_at)
                .map(|(date, remaining)| format!("{date}\n{remaining}"))
                .unwrap_or_else(|| expiry.clone());
            Some((tr(locale, "restore.expiry"), value))
        }
        _ => None,
    };
    std::iter::once((
        tr(locale, "inspector.restore"),
        restore_label(locale, effective).to_owned(),
    ))
    .chain(expiry)
}

/// Apply the locally parsed expiry to a provider-reported `Restored` state.
///
/// A parseable expiry at or before `now` means the temporary copy is gone, so
/// the effective state is `Unrestored`: display and action gates then agree
/// that Restore is offered again instead of Download or an active Restored
/// badge. An unknown or malformed expiry stays `Restored` because it cannot
/// prove the copy is gone.
pub(super) fn effective_restore_state(
    state: InspectorRestoreState,
    now: i64,
) -> InspectorRestoreState {
    match state {
        InspectorRestoreState::Restored { expiry } if expiry_has_passed(&expiry, now) => {
            InspectorRestoreState::Unrestored
        }
        other => other,
    }
}

fn expiry_has_passed(expiry: &str, now: i64) -> bool {
    parse_utc_seconds(expiry).is_some_and(|seconds| seconds <= now)
}

pub(super) fn expiry_parts(
    expiry: &str,
    locale: Locale,
    now: i64,
    offset_at: impl FnOnce(i64) -> Option<i64>,
) -> Option<(String, String)> {
    let expiry = expiry.trim();
    let year = if let Some((_, date)) = expiry.split_once(", ") {
        let mut fields = date.split_whitespace();
        let day = fields.next()?.parse::<u8>().ok()?;
        if !(1..=31).contains(&day) {
            return None;
        }
        fields.nth(1)?
    } else {
        expiry.split_once('-')?.0
    };
    if year.len() != 4 || !year.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds = parse_utc_seconds(expiry)?;
    let summary = restore_expiry_summary(expiry, locale, now)?;
    let (utc, remaining) = summary.split_once(" · ")?;
    let date = if let Some(offset) = offset_at(seconds) {
        format_utc_seconds(seconds.checked_add(offset)?)
            .trim_end_matches(" UTC")
            .to_owned()
    } else {
        utc.to_owned()
    };
    Some((date, remaining.to_owned()))
}

#[cfg(target_os = "macos")]
pub(super) fn local_utc_offset(unix_seconds: i64) -> Option<i64> {
    use std::ffi::c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFTimeZoneCopySystem() -> *const c_void;
        fn CFTimeZoneGetSecondsFromGMT(zone: *const c_void, at: f64) -> f64;
        fn CFRelease(object: *const c_void);
    }

    // The non-null copy is retained through the lookup and released once.
    // CFAbsoluteTime uses the 2001 epoch, not the Unix epoch.
    unsafe {
        let zone = CFTimeZoneCopySystem();
        if zone.is_null() {
            return None;
        }
        let offset = CFTimeZoneGetSecondsFromGMT(zone, unix_seconds as f64 - 978_307_200.0);
        CFRelease(zone);
        Some(offset as i64)
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn local_utc_offset(_: i64) -> Option<i64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_restore_fields_show_all_three_states_in_both_locales() {
        let restored = InspectorRestoreState::Restored {
            expiry: "2026-12-09T18:00:00Z".into(),
        };
        let now = 1_796_839_200 - 86_401;
        for (locale, label, unrestored, restoring, ready, expiry_label, expiry_value) in [
            (
                Locale::En,
                "Restore status",
                "Not restored",
                "Restoring",
                "Restored",
                "Restore expiry",
                "2026-12-10 02:00\n2 days left",
            ),
            (
                Locale::Zh,
                "解冻状态",
                "未解冻",
                "解冻中",
                "已解冻",
                "解冻到期时间",
                "2026-12-10 02:00\n剩余 2 天",
            ),
        ] {
            for (state, status, expiry) in [
                (&InspectorRestoreState::Unrestored, unrestored, None),
                (&InspectorRestoreState::InProgress, restoring, None),
                (&restored, ready, Some((expiry_label, expiry_value))),
            ] {
                let mut fields =
                    inspector_restore_fields(state, state, locale, now, |_| Some(8 * 3600));
                assert_eq!(fields.next(), Some((label, status.to_owned())));
                assert_eq!(
                    fields.next(),
                    expiry.map(|(label, value)| (label, value.to_owned()))
                );
                assert_eq!(fields.next(), None);
            }
        }
    }

    #[test]
    fn inspector_restore_fields_distinguish_expired_from_unparseable_expiry() {
        let now = 1_796_839_200;
        for (expiry, status, value) in [
            (
                "2026-12-09T18:00:00Z",
                "Not restored",
                "2026-12-10 02:00\nExpired",
            ),
            ("not a date", "Restored", "not a date"),
        ] {
            let reported = InspectorRestoreState::Restored {
                expiry: expiry.into(),
            };
            let effective = effective_restore_state(reported.clone(), now);
            let fields = inspector_restore_fields(&reported, &effective, Locale::En, now, |_| {
                Some(8 * 3600)
            });
            assert!(fields.eq([
                ("Restore status", status.to_owned()),
                ("Restore expiry", value.to_owned()),
            ]));
        }
    }

    #[test]
    fn restore_expiry_uses_local_clock_and_localized_days() {
        let expiry = "Wed, 09 Dec 2026 18:00:00 GMT";
        let now = 1_797_000_000; // After expiry.
        assert_eq!(
            expiry_parts(expiry, Locale::En, now, |_| Some(8 * 3600)),
            Some(("2026-12-10 02:00".into(), "Expired".into()))
        );
        let now = 1_796_839_200 - 1; // One second before expiry.
        assert_eq!(
            expiry_parts("2026-12-09T18:00:00Z", Locale::En, now, |_| Some(-5 * 3600)),
            Some(("2026-12-09 13:00".into(), "1 day left".into()))
        );
        assert_eq!(
            expiry_parts(expiry, Locale::Zh, now - 86_400, |_| None),
            Some(("2026-12-09 18:00 UTC".into(), "剩余 2 天".into()))
        );
    }

    #[test]
    fn malformed_expiry_does_not_invent_a_countdown() {
        for invalid in [
            "not a date",
            "2026-14-09T18:00:00Z",
            "999999999999999999-12-09T18:00:00Z",
            "Wed, 9223372036854775807 Dec 2026 18:00:00 GMT",
        ] {
            assert_eq!(expiry_parts(invalid, Locale::En, 0, |_| Some(0)), None);
        }
    }

    #[test]
    fn effective_restore_state_demotes_only_a_known_past_expiry() {
        let now = 1_797_000_000; // About 2026-12-11 UTC.
        let expiry = InspectorRestoreState::Restored {
            expiry: "2026-12-09T18:00:00Z".into(),
        };
        assert_eq!(
            effective_restore_state(expiry.clone(), now),
            InspectorRestoreState::Unrestored,
            "a parseable past expiry offers Restore again, not Download"
        );
        assert_eq!(
            effective_restore_state(expiry, 1_796_839_200),
            InspectorRestoreState::Unrestored,
            "the expiry instant itself counts as gone"
        );
        let active = InspectorRestoreState::Restored {
            expiry: "2026-12-20T18:00:00Z".into(),
        };
        assert!(matches!(
            effective_restore_state(active, now),
            InspectorRestoreState::Restored { .. }
        ));
        for unknown in ["not a date", ""] {
            let unknown = InspectorRestoreState::Restored {
                expiry: unknown.into(),
            };
            assert!(
                matches!(
                    effective_restore_state(unknown, now),
                    InspectorRestoreState::Restored { .. }
                ),
                "unknown or malformed expiry keeps the provider state"
            );
        }
        assert_eq!(
            effective_restore_state(InspectorRestoreState::Unrestored, now),
            InspectorRestoreState::Unrestored
        );
    }
}
