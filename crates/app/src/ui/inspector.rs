// SPDX-License-Identifier: Apache-2.0
//! Persistent right-hand property inspector.

use gpui::{div, prelude::*, px, IntoElement, Window};
use gpui_component::{h_flex, v_flex};

use crate::browser_state::{InspectorAction, InspectorKind, InspectorRestoreState, InspectorView};
use crate::ui::shell::ObjPortApp;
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
        if let Some(path) = &inspector.path {
            fields.push(kv_row(tr(locale, "inspector.path"), path.clone(), colors));
        }
        if let Some(size) = inspector.size {
            fields.push(kv_row(
                tr(locale, "inspector.size"),
                format!(
                    "{} ({})",
                    crate::estimate::format_bytes(size),
                    crate::ui::strings::exact_bytes(size)
                ),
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
        if let Some(restore) = &inspector.restore {
            let (label, _tone) = restore_display(restore, locale, colors);
            fields.push(kv_row(tr(locale, "inspector.restore"), label, colors));
        }
        if let Some(etag) = &inspector.etag {
            fields.push(kv_row(tr(locale, "inspector.etag"), etag.clone(), colors));
        }
        if let Some(crc) = &inspector.crc64_xz {
            fields.push(kv_row(tr(locale, "inspector.crc64"), crc.clone(), colors));
        }
        if let Some(hint) = &inspector.manifest_hint {
            fields.push(kv_row(
                tr(locale, "inspector.manifest"),
                hint.label.clone(),
                colors,
            ));
        } else {
            fields.push(kv_row(
                tr(locale, "inspector.manifest"),
                tr(locale, "inspector.noManifest"),
                colors,
            ));
        }
        for (key, value) in &inspector.metadata {
            fields.push(kv_row(key.clone(), value.clone(), colors));
        }

        let action = inspector.action;
        let selection_count = inspector.selection_count;
        let head_loading = inspector.head_loading;
        let weak = cx.entity().downgrade();
        let primary_weak = weak.clone();
        let copy_path_weak = weak.clone();
        let path = inspector.path.clone();
        let download = action == InspectorAction::Download;
        let restore = action == InspectorAction::Restore;
        let restoring = action == InspectorAction::RestoreInProgress;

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
            .when_some(inspector.restore.clone(), |this, restore| {
                let (label, background, foreground) = restore_pill(restore, locale, colors);
                this.child(div().flex().child(pill(label, background, foreground)))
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
                            true,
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

fn restore_display(
    restore: &InspectorRestoreState,
    locale: Locale,
    colors: ShellColors,
) -> (String, gpui::Hsla) {
    match restore {
        InspectorRestoreState::Standard => {
            (tr(locale, "restore.standard").to_owned(), colors.muted)
        }
        InspectorRestoreState::Unrestored => {
            (tr(locale, "restore.unrestored").to_owned(), colors.warn)
        }
        InspectorRestoreState::InProgress => {
            (tr(locale, "restore.inProgress").to_owned(), colors.warn)
        }
        InspectorRestoreState::Restored { expiry } => (
            format!("{} · {expiry}", tr(locale, "restore.restored")),
            colors.ok,
        ),
    }
}

fn restore_pill(
    restore: InspectorRestoreState,
    locale: Locale,
    colors: ShellColors,
) -> (String, gpui::Hsla, gpui::Hsla) {
    match restore {
        InspectorRestoreState::Standard => (
            tr(locale, "restore.standard").to_owned(),
            colors.std_bg,
            colors.std_text,
        ),
        InspectorRestoreState::Unrestored => (
            tr(locale, "restore.unrestored").to_owned(),
            colors.std_bg,
            colors.warn,
        ),
        InspectorRestoreState::InProgress => (
            tr(locale, "restore.inProgress").to_owned(),
            colors.deep_bg,
            colors.warn,
        ),
        InspectorRestoreState::Restored { expiry } => (
            format!("{} · {expiry}", tr(locale, "restore.restored")),
            colors.deep_bg,
            colors.ok,
        ),
    }
}
