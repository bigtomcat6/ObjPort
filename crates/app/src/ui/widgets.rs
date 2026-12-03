// SPDX-License-Identifier: Apache-2.0
//! Small shell widgets shared by more than one Scheme C pane.
//!
//! Everything here is presentation only. It reads [`ShellColors`] and forwards
//! user intent through a closure; no widget owns state or performs I/O.

use gpui::{div, prelude::*, px, Div, Hsla, SharedString};
use gpui_component::v_flex;

use crate::ui::theme::{ShellColors, RADIUS, RADIUS_SMALL};

/// The compact two-line toolbar button used by the Navicat strip.
pub fn toolbar_button(
    id: impl Into<gpui::ElementId>,
    icon_path: &'static str,
    label: SharedString,
    badge: Option<usize>,
    enabled: bool,
    colors: ShellColors,
) -> gpui::Stateful<Div> {
    let id = id.into();
    let mut button = v_flex()
        .id(id)
        .relative()
        .items_center()
        .justify_center()
        .gap(px(3.0))
        .min_w(px(60.0))
        .h(px(54.0))
        .px(px(6.0))
        .rounded(px(RADIUS))
        .text_size(px(12.0))
        .text_color(if enabled { colors.text } else { colors.muted })
        .when(enabled, |this| {
            this.hover(|style| style.bg(colors.crumb_hover))
                .active(|style| style.bg(colors.selection))
        })
        .when(!enabled, |this| this.opacity(0.55))
        .child(
            gpui::svg()
                .path(icon_path)
                .flex_none()
                .size(px(20.0))
                .text_color(if enabled { colors.text } else { colors.muted }),
        )
        .child(div().whitespace_nowrap().child(label));
    if let Some(count) = badge.filter(|count| *count > 0) {
        button = button.child(
            div()
                .absolute()
                .top(px(4.0))
                .right(px(8.0))
                .flex()
                .items_center()
                .justify_center()
                .min_w(px(16.0))
                .h(px(16.0))
                .px(px(4.0))
                .rounded_full()
                .bg(colors.accent)
                .text_size(px(10.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::white())
                .child(count.min(99).to_string()),
        );
    }
    button
}

/// A compact 24 px icon button used in pane headers.
pub fn icon_button(
    id: impl Into<gpui::ElementId>,
    icon_path: &'static str,
    enabled: bool,
    colors: ShellColors,
) -> gpui::Stateful<Div> {
    let id = id.into();
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(RADIUS_SMALL))
        .text_color(if enabled { colors.text } else { colors.muted })
        .when(enabled, |this| {
            this.hover(|style| style.bg(colors.crumb_hover))
        })
        .when(!enabled, |this| this.opacity(0.45))
        .child(
            gpui::svg()
                .path(icon_path)
                .flex_none()
                .size(px(14.0))
                .text_color(if enabled { colors.text } else { colors.muted }),
        )
}

/// A labelled pill used for storage class and restore state.
pub fn pill(label: impl Into<SharedString>, bg: Hsla, fg: Hsla) -> Div {
    div()
        .flex()
        .items_center()
        .h(px(20.0))
        .px(px(8.0))
        .rounded_full()
        .bg(bg)
        .text_size(px(12.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(fg)
        .whitespace_nowrap()
        .child(label.into())
}

/// A one-line, truncating text node.
pub fn truncating(text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(text.into())
}

/// A two-column key/value row for the inspector.
pub fn kv_row(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    colors: ShellColors,
) -> Div {
    let label = label.into();
    div()
        .flex()
        .items_start()
        .gap(px(8.0))
        .text_size(px(12.0))
        .child(
            div()
                .w(px(76.0))
                .flex_none()
                .text_color(colors.muted)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_color(colors.text)
                .child(value.into()),
        )
}

/// A tiny progress bar with the design's 4 px track.
pub fn progress_bar(fraction: f32, color: Hsla, track: Hsla) -> Div {
    let clamped = fraction.clamp(0.0, 1.0);
    div()
        .h(px(4.0))
        .w_full()
        .rounded_full()
        .bg(track)
        .overflow_hidden()
        .child(div().h_full().w(gpui::relative(clamped)).bg(color))
}

/// Compact segmented tab used by the bottom panel.
pub fn panel_tab(label: impl Into<SharedString>, active: bool, colors: ShellColors) -> Div {
    div()
        .h(px(34.0))
        .px(px(10.0))
        .flex()
        .items_center()
        .text_size(px(12.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .border_b(px(2.0))
        .border_color(if active {
            colors.accent
        } else {
            gpui::transparent_white()
        })
        .text_color(if active { colors.strong } else { colors.muted })
        .child(label.into())
}

/// A muted `—` placeholder for an absent value.
pub fn dash(colors: ShellColors) -> Div {
    div().text_color(colors.muted).child("—")
}

/// A compact bordered toolbar action used above the object table.
pub fn action_button(
    id: impl Into<gpui::ElementId>,
    icon_path: &'static str,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: ShellColors,
) -> gpui::Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(6.0))
        .h(px(30.0))
        .px(px(10.0))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(colors.button_border)
        .bg(colors.button)
        .text_size(px(13.0))
        .text_color(if enabled { colors.text } else { colors.muted })
        .when(enabled, |this| {
            this.hover(|style| style.bg(colors.crumb_hover))
                .cursor_pointer()
        })
        .when(!enabled, |this| this.opacity(0.55))
        .child(
            gpui::svg()
                .path(icon_path)
                .flex_none()
                .size(px(14.0))
                .text_color(if enabled { colors.text } else { colors.muted }),
        )
        .child(truncating(label))
}
