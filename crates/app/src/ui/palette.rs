// SPDX-License-Identifier: Apache-2.0
//! ⌘P command palette.

use gpui::{div, prelude::*, px, ClickEvent, Window};
use gpui_component::input::Input;
use gpui_component::{h_flex, v_flex};

use crate::tr;
use crate::ui::shell::{ObjPortApp, PaletteEntry};
use crate::ui::theme::{hairline, ShellColors, RADIUS};

impl ObjPortApp {
    pub(crate) fn render_palette(
        &mut self,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        if self.palette_enter_pending {
            self.palette_enter_pending = false;
            self.run_palette_entry(window, cx);
        }
        let colors = self.colors(cx);
        let locale = self.locale;
        let entries = self.palette_entries(cx);
        let selected = self.palette_selected.min(entries.len().saturating_sub(1));
        let input = self.palette_input.clone();
        let weak = cx.entity().downgrade();
        let query_empty = input.read(cx).value().is_empty();

        div()
            .id("palette-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui::hsla(0.0, 0.0, 0.0, 0.28))
            .flex()
            .items_start()
            .justify_center()
            .pt(px(72.0))
            .child(
                v_flex()
                    .w(px(620.0))
                    .max_h(px(520.0))
                    .rounded(px(RADIUS))
                    .border(hairline())
                    .border_color(colors.border)
                    .bg(colors.menu)
                    .shadow_lg()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .h(px(42.0))
                            .px(px(12.0))
                            .gap(px(8.0))
                            .border_b(hairline())
                            .border_color(colors.border)
                            .child(
                                gpui::svg()
                                    .path("icons/search.svg")
                                    .flex_none()
                                    .size(px(15.0))
                                    .text_color(colors.muted),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&input)
                                        .appearance(false)
                                        .h(px(38.0))
                                        .text_size(px(14.0)),
                                ),
                            )
                            .child(
                                div()
                                    .id("palette-close")
                                    .size(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.crumb_hover))
                                    .child(
                                        gpui::svg()
                                            .path("icons/close.svg")
                                            .flex_none()
                                            .size(px(13.0))
                                            .text_color(colors.text),
                                    )
                                    .on_click(cx.listener(
                                        |this: &mut ObjPortApp, _: &ClickEvent, window, cx| {
                                            this.set_palette_open(false, window, cx);
                                        },
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id("palette-results")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .py(px(4.0))
                            .when(entries.is_empty(), |this| {
                                this.child(
                                    div()
                                        .px(px(14.0))
                                        .py(px(12.0))
                                        .text_size(px(12.0))
                                        .text_color(colors.muted)
                                        .child(tr(locale, "palette.noResults")),
                                )
                            })
                            .children(entries.into_iter().enumerate().map(|(index, entry)| {
                                render_palette_row(
                                    index,
                                    entry,
                                    index == selected,
                                    weak.clone(),
                                    colors,
                                    query_empty,
                                )
                            })),
                    )
                    .child(
                        div()
                            .h(px(26.0))
                            .px(px(12.0))
                            .flex()
                            .items_center()
                            .border_t(hairline())
                            .border_color(colors.border)
                            .text_size(px(11.0))
                            .text_color(colors.muted)
                            .child(tr(locale, "palette.hint")),
                    ),
            )
    }
}

fn render_palette_row(
    index: usize,
    entry: PaletteEntry,
    selected: bool,
    weak: gpui::WeakEntity<ObjPortApp>,
    colors: ShellColors,
    _query_empty: bool,
) -> impl IntoElement {
    div()
        .id(("palette-row", index))
        .h(px(34.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .when(selected, |this| this.bg(colors.selection))
        .hover(|style| style.bg(colors.crumb_hover))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.0))
                .text_color(if selected {
                    colors.selection_text
                } else {
                    colors.text
                })
                .child(entry.label.clone()),
        )
        .when(!entry.detail.is_empty(), |this| {
            this.child(
                div()
                    .min_w_0()
                    .max_w(px(260.0))
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child(entry.detail.clone()),
            )
        })
        .on_click(move |_, window, cx| {
            if let Some(this) = weak.upgrade() {
                this.update(cx, |this, cx| {
                    this.palette_selected = index;
                    this.run_palette_entry(window, cx);
                });
            }
        })
}
