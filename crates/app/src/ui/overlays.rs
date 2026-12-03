// SPDX-License-Identifier: Apache-2.0
//! Shell-owned confirmations and the lightweight settings sheet.
//!
//! Rich connection/upload/restore/class/delete/download forms come from the
//! dialogs owner. These overlays cover the shell's own safe confirmations and
//! the compact preferences surface, so no destructive action happens without
//! a local acknowledgement.

use gpui::{div, prelude::*, px, Window};
use gpui_component::input::Input;
use gpui_component::{h_flex, v_flex};

use crate::ui::shell::{ObjPortApp, PendingModal};
use crate::ui::theme::{hairline, ShellColors, RADIUS, RADIUS_SMALL};
use crate::ui::widgets::action_button;
use crate::{tr, Locale};

impl ObjPortApp {
    pub(crate) fn render_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Option<impl IntoElement> {
        let colors = self.colors(cx);
        if self.pending.is_none() && !self.settings_open {
            return None;
        }
        Some(
            div()
                .id("overlay-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui::hsla(0.0, 0.0, 0.0, 0.36))
                .flex()
                .items_center()
                .justify_center()
                .child(if self.settings_open {
                    self.render_settings_sheet(colors, cx).into_any_element()
                } else {
                    self.render_pending_modal(window, colors, cx)
                        .into_any_element()
                }),
        )
    }

    fn render_pending_modal(
        &mut self,
        window: &mut Window,
        colors: ShellColors,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let locale = self.locale;
        let content = match self.pending.take() {
            Some(PendingModal::NewFolder { error }) => {
                if self.focus_folder_input {
                    self.focus_folder_input = false;
                    let input = self.folder_input.clone();
                    input.update(cx, |state, cx| state.focus(window, cx));
                }
                let input = self.folder_input.clone();
                self.pending = Some(PendingModal::NewFolder {
                    error: error.clone(),
                });
                v_flex()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(tr(locale, "objects.newFolder")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(tr(locale, "dialog.folderName")),
                    )
                    .child(Input::new(&input).h(px(34.0)).text_size(px(13.0)))
                    .when_some(error, |this, error| {
                        this.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(colors.error)
                                .child(error),
                        )
                    })
                    .child(self.modal_actions(
                        colors,
                        "dialog.cancel",
                        "dialog.save",
                        true,
                        false,
                        cx,
                    ))
            }
            Some(PendingModal::ConfirmDelete {
                target,
                description,
            }) => {
                let selected = target.keys.len();
                self.pending = Some(PendingModal::ConfirmDelete {
                    target,
                    description: description.clone(),
                });
                v_flex()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(tr(locale, "dialog.deleteTitle")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(tr(locale, "dialog.deleteBody")),
                    )
                    .child(
                        div()
                            .p(px(10.0))
                            .rounded(px(RADIUS))
                            .bg(colors.head)
                            .text_size(px(12.0))
                            .text_color(colors.text)
                            .child(description.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.warn)
                            .child(format!("{} {}", selected, tr(locale, "objects.selected"))),
                    )
                    .child(self.modal_actions(
                        colors,
                        "dialog.deleteCancel",
                        "dialog.deleteConfirm",
                        true,
                        true,
                        cx,
                    ))
            }
            Some(PendingModal::ConfirmRestore {
                target,
                days,
                description,
            }) => {
                let selected = target.keys.len();
                self.pending = Some(PendingModal::ConfirmRestore {
                    target,
                    days,
                    description: description.clone(),
                });
                v_flex()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(tr(locale, "dialog.restoreTitle")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(format!(
                                "{} · {} {}",
                                tr(locale, "dialog.restoreStandard"),
                                days,
                                tr(locale, "dialog.restoreDays")
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(format!(
                                "{description} · {selected} {}",
                                tr(locale, "objects.selected")
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(tr(locale, "inspector.notRestored")),
                    )
                    .child(self.modal_actions(
                        colors,
                        "dialog.cancel",
                        "dialog.restoreTitle",
                        true,
                        true,
                        cx,
                    ))
            }
            Some(PendingModal::ConfirmClass {
                queue,
                plan,
                description,
                generation,
            }) => {
                use crate::estimate::{format_bytes, format_cny, format_count};
                use crate::ui::dialogs::common::class_label;
                use crate::ui::dialogs::state::fill;
                let can_confirm = !plan.moves().is_empty();
                let bytes = plan
                    .moves()
                    .iter()
                    .fold(0_u64, |sum, entry| sum.saturating_add(entry.size));
                let mut summary = v_flex()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(tr(locale, "class.title")),
                    )
                    .child(div().child(description.clone()))
                    .child(div().child(format!(
                        "{}: {}",
                        tr(locale, "class.target"),
                        class_label(locale, plan.target_class)
                    )))
                    .child(div().child(format!(
                        "{}: {} · {}",
                        tr(locale, "class.moves"),
                        format_count(plan.moves().len() as u64),
                        format_bytes(bytes)
                    )))
                    .child(div().child(format!(
                        "{}: {}",
                        tr(locale, "class.skippedCount"),
                        format_count(plan.skipped().len() as u64)
                    )));
                if can_confirm {
                    // The disclosure stays directly above the key list so it
                    // remains visible before the confirmation click.
                    summary = summary.child(
                        div()
                            .text_color(colors.warn)
                            .text_size(px(12.0))
                            .child(tr(locale, "class.preservedAclDisclosure")),
                    );
                    // The eligible set is exactly the planned moves, including
                    // every key expanded from a selected folder. It is shown
                    // before the confirmation click; the body scrolls under a
                    // pinned action row so a long list cannot hide the buttons.
                    summary = summary
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .child(format!(
                                    "{}: {}",
                                    tr(locale, "class.eligibleKeys"),
                                    format_count(plan.moves().len() as u64)
                                )),
                        )
                        .child(
                            v_flex()
                                .id("class-eligible-keys")
                                .gap_1()
                                .whitespace_normal()
                                .text_size(px(11.0))
                                .children(plan.moves().iter().map(|entry| entry.key.clone())),
                        );
                }
                if !plan.skipped().is_empty() {
                    summary = summary.child(
                        div()
                            .id("class-plan-skips")
                            .max_h(px(130.0))
                            .overflow_y_scroll()
                            .text_size(px(12.0))
                            .children(plan.skipped().iter().map(|skip| {
                                div().child(format!("{:?}: {}", skip.key, skip.reason))
                            })),
                    );
                }
                if let Some(days) = objport_core::early_storage_days(plan.target_class) {
                    summary = summary.child(div().text_color(colors.warn).child(fill(
                        tr(locale, "class.minDurationTarget"),
                        &[
                            ("days", days.to_string()),
                            ("class", class_label(locale, plan.target_class).to_owned()),
                        ],
                    )));
                }
                for source in [
                    objport_core::StorageClass::Ia,
                    objport_core::StorageClass::Archive,
                    objport_core::StorageClass::ColdArchive,
                    objport_core::StorageClass::DeepColdArchive,
                ] {
                    let count = plan
                        .moves()
                        .iter()
                        .filter(|entry| entry.from == source)
                        .count();
                    if let Some(days) =
                        objport_core::early_storage_days(source).filter(|_| count > 0)
                    {
                        summary = summary.child(div().text_color(colors.warn).child(fill(
                            tr(locale, "class.minDurationSourceExact"),
                            &[
                                ("count", count.to_string()),
                                ("days", days.to_string()),
                                ("class", class_label(locale, source).to_owned()),
                            ],
                        )));
                    }
                }
                if can_confirm {
                    let fee = plan.fee().paper_fee_cny.filter(|_| {
                        plan.moves()
                            .iter()
                            .all(|entry| entry.from == objport_core::StorageClass::Standard)
                    });
                    summary = summary.child(div().child(format!(
                            "{}: {}",
                            tr(locale, "class.paperFee"),
                            fee.map(format_cny)
                                .unwrap_or_else(|| tr(locale, "class.notEstimated").to_owned())
                        )));
                }
                self.pending = Some(PendingModal::ConfirmClass {
                    queue,
                    plan,
                    description,
                    generation,
                });
                let actions = self.modal_actions(
                    colors,
                    "dialog.cancel",
                    "class.confirm",
                    can_confirm,
                    false,
                    cx,
                );
                // Reuse the existing bounded body + pinned action row so the
                // exact key list never pushes the buttons off screen.
                v_flex().child(crate::ui::dialogs::common::framed_dialog_body(
                    summary.into_any_element(),
                    actions.into_any_element(),
                ))
            }
            None => {
                self.pending = None;
                self.settings_open = true;
                v_flex()
            }
        };

        div()
            .w(px(430.0))
            .p(px(18.0))
            .rounded(px(12.0))
            .border(hairline())
            .border_color(colors.border)
            .bg(colors.menu)
            .shadow_lg()
            .child(content)
    }

    fn modal_actions(
        &mut self,
        colors: ShellColors,
        cancel: &'static str,
        confirm: &'static str,
        confirm_enabled: bool,
        destructive: bool,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let locale = self.locale;
        h_flex()
            .pt(px(4.0))
            .gap(px(8.0))
            .justify_end()
            .child(
                div()
                    .id("modal-cancel")
                    .h(px(32.0))
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .rounded(px(RADIUS))
                    .border_1()
                    .border_color(colors.button_border)
                    .bg(colors.button)
                    .text_size(px(13.0))
                    .text_color(colors.text)
                    .cursor_pointer()
                    .child(tr(locale, cancel))
                    .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                        this.pending = None;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("modal-confirm")
                    .h(px(32.0))
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .rounded(px(RADIUS))
                    .bg(if destructive {
                        colors.error
                    } else {
                        colors.accent
                    })
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(gpui::white())
                    .when(confirm_enabled, |this| this.cursor_pointer())
                    .when(!confirm_enabled, |this| this.opacity(0.5))
                    .child(tr(locale, confirm))
                    .on_click(cx.listener(move |this: &mut ObjPortApp, _, window, cx| {
                        if !confirm_enabled {
                            return;
                        }
                        match this.pending.as_ref() {
                            Some(PendingModal::NewFolder { .. }) => {
                                this.confirm_new_folder(window, cx);
                            }
                            Some(PendingModal::ConfirmDelete { .. }) => {
                                this.confirm_delete(cx);
                            }
                            Some(PendingModal::ConfirmRestore { .. }) => {
                                this.confirm_restore(7, cx);
                            }
                            Some(PendingModal::ConfirmClass { .. }) => {
                                this.confirm_class_change(cx)
                            }
                            _ => {}
                        }
                    })),
            )
    }

    fn render_settings_sheet(
        &mut self,
        colors: ShellColors,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let locale = self.locale;
        let connections = self.connections.connections().len();
        let favorites = self.connections.favorites().len();
        let kind = self.connections.credential_backend();
        v_flex()
            .w(px(520.0))
            .p(px(20.0))
            .gap(px(14.0))
            .rounded(px(12.0))
            .border(hairline())
            .border_color(colors.border)
            .bg(colors.menu)
            .shadow_lg()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(tr(locale, "nav.settings")),
                    )
                    .child(
                        div()
                            .id("settings-close")
                            .size(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(RADIUS_SMALL))
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.crumb_hover))
                            .child(
                                gpui::svg()
                                    .path("icons/close.svg")
                                    .flex_none()
                                    .size(px(13.0))
                                    .text_color(colors.text),
                            )
                            .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                                this.settings_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(colors.muted)
                    .child(tr(locale, "empty.body")),
            )
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(colors.text)
                            .child(tr(locale, "status.language")),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.0))
                            .child(
                                action_button(
                                    "settings-en",
                                    "icons/command.svg",
                                    tr(locale, "status.localeEn"),
                                    locale != Locale::En,
                                    colors,
                                )
                                .on_click(cx.listener(
                                    |this: &mut ObjPortApp, _, _, cx| {
                                        this.locale = Locale::En;
                                        crate::i18n::set_component_locale(this.locale);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                action_button(
                                    "settings-zh",
                                    "icons/command.svg",
                                    tr(locale, "status.localeZh"),
                                    locale != Locale::Zh,
                                    colors,
                                )
                                .on_click(cx.listener(
                                    |this: &mut ObjPortApp, _, _, cx| {
                                        this.locale = Locale::Zh;
                                        crate::i18n::set_component_locale(this.locale);
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            )
            .child(self.settings_row(
                tr(locale, "status.account"),
                crate::ui::strings::count(connections),
                colors,
            ))
            .child(self.settings_row(
                tr(locale, "nav.favorites"),
                crate::ui::strings::count(favorites),
                colors,
            ))
            .child(self.settings_row(tr(locale, "status.policy"), kind.to_owned(), colors))
            .child(
                h_flex().pt(px(6.0)).justify_end().child(
                    action_button(
                        "settings-new-connection",
                        "icons/connect.svg",
                        tr(locale, "toolbar.connect"),
                        true,
                        colors,
                    )
                    .on_click(cx.listener(
                        |this: &mut ObjPortApp, _, _, cx| {
                            this.settings_open = false;
                            this.connect_first(cx);
                        },
                    )),
                ),
            )
    }

    fn settings_row(&self, label: &str, value: String, colors: ShellColors) -> impl IntoElement {
        h_flex()
            .justify_between()
            .text_size(px(12.0))
            .child(div().text_color(colors.muted).child(label.to_owned()))
            .child(div().text_color(colors.text).child(value))
    }
}
