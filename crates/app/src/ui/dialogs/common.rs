// SPDX-License-Identifier: Apache-2.0
//! Shared GPUI presentation helpers for the native dialogs.
//!
//! These helpers only render; they never validate or mutate state. Every label
//! comes from the locale table through [`crate::i18n::tr`].

use gpui::{
    div, prelude::*, px, AnyElement, App, Div, Entity, Hsla, IntoElement, ParentElement, Pixels,
    Render, SharedString, Styled, Window,
};
use gpui_component::{
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    form::{field, v_form, Field},
    input::{Input, InputState},
    radio::Radio,
    scroll::ScrollableElement as _,
    v_flex, ActiveTheme, Disableable, StyledExt as _, WindowExt as _,
};

use crate::i18n::{tr, Locale};

/// Dialog widths from the Scheme C prototypes, fitted to the 1080 pt shell.
pub const WIDE_DIALOG_WIDTH: f32 = 760.0;
pub const MEDIUM_DIALOG_WIDTH: f32 = 600.0;
pub const NARROW_DIALOG_WIDTH: f32 = 540.0;

/// Space kept free below a window-constrained dialog box.
///
/// `gpui_component::Dialog` places each layer at `viewport_height / 10` and
/// offsets every stacked layer by 16 px without ever bounding the box itself,
/// so a tall body grows past the window edge instead of scrolling. Capping the
/// dialog at `viewport - top - gutter` keeps 32 px of bottom margin for a
/// single layer and still leaves 16 px when one more layer (add 16 px) is
/// stacked on top.
const DIALOG_BOTTOM_GUTTER: f32 = 32.0;

/// Floor for the computed dialog height so an unusually short viewport cannot
/// produce a zero-height dialog. The shell's own minimum window is 960×640,
/// which is far above this.
const DIALOG_MIN_HEIGHT: f32 = 120.0;

/// Cap for the self-hosted `compat` renderers, which receive no `Window` and
/// therefore cannot measure the viewport. 560 px fits the 640 pt minimum shell
/// window with a 40 px margin and keeps the pinned action row on screen.
const COMPAT_DIALOG_MAX_HEIGHT: f32 = 560.0;

/// The tallest a dialog box may be for the given viewport height.
///
/// `gpui_component::Dialog::render` positions the box at
/// `viewport_height / 10` (its default `margin_top`) and leaves its height
/// `auto`; taffy then sizes the box from its content, so the built-in
/// `contents` region (`flex_1` + `overflow_hidden` + `overflow_y_scrollbar`)
/// never receives a definite height and cannot scroll. Bounding the box with
/// `max_h` makes taffy clamp the flex container first, which in turn gives the
/// scroll region a definite height.
fn dialog_max_height_for_viewport(viewport_height: f32) -> f32 {
    let top_offset = viewport_height / 10.0;
    (viewport_height - top_offset - DIALOG_BOTTOM_GUTTER).max(DIALOG_MIN_HEIGHT)
}

/// [`dialog_max_height_for_viewport`] against the live window.
fn dialog_max_height(window: &Window) -> Pixels {
    px(dialog_max_height_for_viewport(f32::from(
        window.viewport_size().height,
    )))
}

/// A self-hosted dialog body with a pinned action row.
///
/// The `compat` renderers are handed to a shell overlay rather than a
/// `gpui_component::Dialog`, so they get the same fit by hand: the body
/// scrolls inside [`COMPAT_DIALOG_MAX_HEIGHT`] and `actions` stays visible
/// below it. The production dialogs use [`dialog_max_height`] plus
/// [`DialogEntity::footer`] instead.
pub(crate) fn framed_dialog_body(body: AnyElement, actions: AnyElement) -> AnyElement {
    v_flex()
        .gap_4()
        .max_h(px(COMPAT_DIALOG_MAX_HEIGHT))
        .child(
            div()
                .id("compat-dialog-body")
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(div().overflow_y_scrollbar().child(body)),
        )
        .child(div().flex_shrink_0().child(actions))
        .into_any_element()
}

/// A created text input with an optional initial value and mask.
pub(crate) fn text_input(
    window: &mut Window,
    cx: &mut App,
    placeholder: &'static str,
    value: &str,
    masked: bool,
) -> Entity<InputState> {
    let value = value.to_owned();
    cx.new(move |cx| {
        let state = InputState::new(window, cx).placeholder(placeholder);
        let state = state.default_value(value);
        if masked {
            state.masked(true)
        } else {
            state
        }
    })
}

/// The dialog's semantic colours, captured once per render.
#[derive(Clone, Copy)]
pub(crate) struct DialogColors {
    pub foreground: Hsla,
    pub background: Hsla,
    pub border: Hsla,
    pub muted: Hsla,
    pub danger: Hsla,
    pub warning: Hsla,
    pub success: Hsla,
    pub primary: Hsla,
}

impl DialogColors {
    /// Scheme C light tokens for the pure render adapters that do not receive
    /// an `App`. The full dialog entities use the live component theme.
    pub(crate) fn shell_light() -> Self {
        fn rgb(hex: u32) -> Hsla {
            gpui::Rgba {
                r: ((hex >> 16) & 0xFF) as f32 / 255.0,
                g: ((hex >> 8) & 0xFF) as f32 / 255.0,
                b: (hex & 0xFF) as f32 / 255.0,
                a: 1.0,
            }
            .into()
        }
        Self {
            foreground: rgb(0x1F2328),
            background: rgb(0xFFFFFF),
            border: rgb(0xE3E6EA),
            muted: rgb(0x59636E),
            danger: rgb(0xB42318),
            warning: rgb(0x9A6700),
            success: rgb(0x1A7F37),
            primary: rgb(0x2563EB),
        }
    }

    pub(crate) fn from_app(cx: &App) -> Self {
        let theme = cx.theme();
        Self {
            foreground: theme.foreground,
            background: theme.background,
            border: theme.border,
            muted: theme.muted_foreground,
            danger: theme.danger,
            warning: theme.warning,
            success: theme.success,
            primary: theme.primary,
        }
    }
}

/// One form field with a localized label, the input, and optional help/error
/// text. The error is shown in the danger colour.
pub(crate) fn input_field(
    locale: Locale,
    label_key: &'static str,
    input: &Entity<InputState>,
    help: Option<SharedString>,
    error: Option<SharedString>,
    colors: DialogColors,
) -> Field {
    let mut field = field()
        .label(tr(locale, label_key))
        .child(Input::new(input));
    if let Some(help) = help {
        field = field.child(
            div()
                .text_size(px(12.0))
                .text_color(colors.muted)
                .child(help),
        );
    }
    if let Some(error) = error {
        field = field.child(
            div()
                .text_size(px(12.0))
                .text_color(colors.danger)
                .child(error),
        );
    }
    field
}

/// A vertical form with a sensible gap.
pub(crate) fn form(children: Vec<Field>) -> impl IntoElement {
    v_form().gap_3().children(children)
}

/// A titled section inside a dialog.
pub(crate) fn section(
    title: SharedString,
    body: impl IntoElement,
    colors: DialogColors,
) -> impl IntoElement {
    v_flex()
        .gap_2()
        .child(
            div()
                .text_size(px(13.0))
                .font_semibold()
                .text_color(colors.foreground)
                .child(title),
        )
        .child(body)
}

/// A neutral note line.
pub(crate) fn note(text: impl Into<SharedString>, colors: DialogColors) -> Div {
    div()
        .text_size(px(12.0))
        .text_color(colors.muted)
        .child(text.into())
}

/// A warning banner; the text may be several lines.
pub(crate) fn warning(text: impl Into<SharedString>, colors: DialogColors) -> Div {
    div()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(colors.warning)
        .text_size(px(12.0))
        .text_color(colors.warning)
        .child(text.into())
}

/// An error banner.
pub(crate) fn error_banner(text: impl Into<SharedString>, colors: DialogColors) -> Div {
    div()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(colors.danger)
        .text_size(px(12.0))
        .text_color(colors.danger)
        .child(text.into())
}

/// A success banner.
pub(crate) fn success(text: impl Into<SharedString>, colors: DialogColors) -> Div {
    div()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(colors.success)
        .text_size(px(12.0))
        .text_color(colors.success)
        .child(text.into())
}

/// A two-column summary row. Values are runtime strings, never literals.
pub(crate) fn summary_row(label: SharedString, value: SharedString, colors: DialogColors) -> Div {
    div()
        .flex()
        .items_start()
        .justify_between()
        .gap_4()
        .text_size(px(12.0))
        .child(div().text_color(colors.muted).child(label))
        .child(
            div()
                .font_medium()
                .text_color(colors.foreground)
                .text_align(gpui::TextAlign::Right)
                .child(value),
        )
}

/// A selectable card row used for providers, classes, modes and priorities.
/// The radio owns the click; the surrounding card makes the whole row legible.
pub(crate) fn choice_card(
    id: impl Into<gpui::ElementId>,
    title: SharedString,
    description: Option<SharedString>,
    checked: bool,
    disabled: bool,
    colors: DialogColors,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    choice_card_with_value(
        id,
        title,
        description,
        None,
        checked,
        disabled,
        colors,
        on_click,
    )
}

/// [`choice_card`] with a right-aligned trailing value, used by the upload
/// storage-class rows so the design's per-class unit price sits beside the
/// description instead of being folded into it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn choice_card_with_value(
    id: impl Into<gpui::ElementId>,
    title: SharedString,
    description: Option<SharedString>,
    value: Option<SharedString>,
    checked: bool,
    disabled: bool,
    colors: DialogColors,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let mut radio = Radio::new(id).checked(checked).disabled(disabled);
    if !disabled {
        radio = radio.on_click(on_click);
    }
    let body = v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(div().text_size(px(13.0)).font_medium().child(title))
        .when_some(description, |this, description| {
            this.child(
                div()
                    .text_size(px(12.0))
                    .text_color(colors.muted)
                    .child(description),
            )
        });
    div()
        .flex()
        .items_start()
        .gap_3()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(if checked {
            colors.primary
        } else {
            colors.border
        })
        .bg(colors.background)
        .when(disabled, |this| this.opacity(0.55))
        .child(radio)
        .child(body)
        .when_some(value, |this, value| {
            this.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.0))
                    .text_color(colors.foreground)
                    .child(value),
            )
        })
        .into_any_element()
}

/// A checkbox line with the click handler attached.
pub(crate) fn checkbox_line(
    id: impl Into<gpui::ElementId>,
    label: SharedString,
    checked: bool,
    disabled: bool,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    Checkbox::new(id)
        .label(label)
        .checked(checked)
        .disabled(disabled)
        .on_click(on_click)
        .into_any_element()
}

/// A dialog button label at the dialog body text size.
///
/// `gpui_component::Button::label` renders its own label container at
/// `text_base` (the 16 px root rem), which is visibly larger than the 13 px
/// dialog body. Passing the label through this helper instead keeps every
/// dialog button the same size as the surrounding text while preserving the
/// button's own layout and states.
pub(crate) fn button_text(label: impl Into<SharedString>) -> Div {
    div().text_size(px(13.0)).child(label.into())
}

/// A footer action button. The primary variant is used for the confirming
/// action; destructive dialogs pass `danger = true`.
pub(crate) fn action_button(
    id: impl Into<gpui::ElementId>,
    label: SharedString,
    enabled: bool,
    danger: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let button = Button::new(id).child(button_text(label)).disabled(!enabled);
    let button = if danger {
        button.danger()
    } else {
        button.primary()
    };
    button.on_click(on_click).into_any_element()
}

/// A secondary action button.
pub(crate) fn secondary_button(
    id: impl Into<gpui::ElementId>,
    label: SharedString,
    enabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    Button::new(id)
        .child(button_text(label))
        .disabled(!enabled)
        .on_click(on_click)
        .into_any_element()
}

/// Localized storage-class label. The keys are shared with the shell locale
/// table so the two surfaces cannot drift.
pub(crate) fn class_label(locale: Locale, class: objport_core::StorageClass) -> &'static str {
    match class {
        objport_core::StorageClass::Standard => tr(locale, "class.standard"),
        objport_core::StorageClass::Ia => tr(locale, "class.ia"),
        objport_core::StorageClass::Archive => tr(locale, "class.archive"),
        objport_core::StorageClass::ColdArchive => tr(locale, "class.coldArchive"),
        objport_core::StorageClass::DeepColdArchive => tr(locale, "class.deepColdArchive"),
    }
}

/// The action row shared by every dialog. Dialogs that fit in a normal window
/// render it at the end of the body; tall dialogs (upload, connection) return
/// it from [`DialogEntity::footer`] so `gpui_component::Dialog` pins it below
/// the scrolling body. Labels and enabled state are read from the dialog
/// entity, so the row re-renders with the dialog; the dialog's own
/// Enter/Escape handlers still call the same methods.
#[allow(clippy::too_many_arguments)]
pub(crate) fn action_row(
    locale: Locale,
    id_prefix: &'static str,
    primary_key: &'static str,
    primary_enabled: bool,
    primary_danger: bool,
    extra: Vec<AnyElement>,
    on_cancel: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    on_primary: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let mut row = div()
        .flex()
        .items_center()
        .justify_end()
        .gap_2()
        .pt_2()
        .flex_shrink_0();
    for element in extra {
        row = row.child(element);
    }
    let cancel_id: SharedString = format!("{id_prefix}-cancel").into();
    let primary_id: SharedString = format!("{id_prefix}-primary").into();
    row.child(secondary_button(
        cancel_id,
        tr(locale, "dialog.cancel").into(),
        true,
        on_cancel,
    ))
    .child(action_button(
        primary_id,
        tr(locale, primary_key).into(),
        primary_enabled,
        primary_danger,
        on_primary,
    ))
}

// ---------------------------------------------------------------------------
// Modal lifecycle
// ---------------------------------------------------------------------------

/// The small lifecycle every dialog entity implements. `submit` sends the
/// typed outcome exactly once and returns true when the dialog may close.
/// `cancel` sends `Cancelled` only if no outcome was produced yet.
///
/// Every dialog owns an action row. Tall dialogs (upload, connection) pin that
/// row in the dialog footer so it stays visible while the body scrolls; the
/// rest keep it at the end of the body, where it is short enough to scroll
/// into view.
pub(crate) trait DialogEntity: Render + Sized + 'static {
    fn submit(&mut self, cx: &mut gpui::Context<Self>) -> bool;
    fn cancel(&mut self, cx: &mut gpui::Context<Self>);

    /// Whether [`Self::footer`] supplies a pinned action row.
    ///
    /// This is a separate query because attaching an empty footer still adds
    /// one 16 px flex gap inside `gpui_component::Dialog`; dialogs that keep
    /// their row in the body must not get that extra spacing.
    fn has_pinned_footer(&self) -> bool {
        false
    }

    /// The pinned action row, rebuilt on every render so labels and enabled
    /// state follow the dialog entity. Only called when
    /// [`Self::has_pinned_footer`] returns true.
    fn footer(&self, _view: Entity<Self>, _cx: &App) -> Option<AnyElement> {
        None
    }
}

/// Present one dialog entity. The entity is the dialog body; it owns its
/// action row, so enabled state and result banners re-render with it. Escape,
/// the close icon and the overlay route through the same cancel path.
///
/// The dialog box is capped at [`dialog_max_height`] so the built-in
/// `contents` scroll region takes effect on tall bodies. Entities that pin
/// their action row supply it through [`DialogEntity::footer`], which
/// `gpui_component::Dialog` renders outside the scroll region.
pub(crate) fn present_dialog<D: DialogEntity>(
    window: &mut Window,
    cx: &mut App,
    entity: Entity<D>,
    title: SharedString,
    width: f32,
) {
    let view = entity.clone();
    window.open_dialog(cx, move |dialog, window, cx| {
        let ok_view = view.clone();
        let cancel_view = view.clone();
        let body_view = view.clone();
        let footer_view = view.clone();
        let dialog = dialog
            .title(
                div()
                    .flex_shrink_0()
                    .text_size(px(16.0))
                    .font_semibold()
                    .child(title.clone()),
            )
            .w(px(width))
            .max_h(dialog_max_height(window))
            .overlay_closable(false)
            .close_button(true)
            .on_ok(move |_, _window, cx| ok_view.update(cx, |this, cx| this.submit(cx)))
            .on_cancel(move |_, _window, cx| {
                cancel_view.update(cx, |this, cx| this.cancel(cx));
                true
            })
            .child(body_view);
        if footer_view.read(cx).has_pinned_footer() {
            dialog.footer(move |_, _, _, cx| {
                footer_view
                    .read(cx)
                    .footer(footer_view.clone(), cx)
                    .into_iter()
                    .collect::<Vec<_>>()
            })
        } else {
            dialog
        }
    });
}

// ---------------------------------------------------------------------------
// Height-cap self-check (compile-only; no UI launch).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialog_height_keeps_a_bottom_gutter_below_the_gpui_component_top_offset() {
        for viewport_height in [640.0, 720.0, 903.0, 920.0, 1080.0] {
            let max_height = dialog_max_height_for_viewport(viewport_height);
            let top_offset = viewport_height / 10.0;
            assert!(
                top_offset + max_height <= viewport_height - DIALOG_BOTTOM_GUTTER + 0.01,
                "dialog bottom {} exceeds viewport {viewport_height} minus gutter",
                top_offset + max_height
            );
            assert!(
                max_height >= DIALOG_MIN_HEIGHT,
                "dialog height floor not applied for viewport {viewport_height}"
            );
        }
        // The capture window is 920 pt tall; the dialog must use most of it
        // rather than being squeezed by an arbitrary small constant.
        assert!(dialog_max_height_for_viewport(920.0) > 700.0);
    }

    #[test]
    fn dialog_height_floors_at_the_minimum_on_short_viewports() {
        for viewport_height in [0.0, 40.0, 100.0] {
            assert_eq!(
                dialog_max_height_for_viewport(viewport_height),
                DIALOG_MIN_HEIGHT,
                "viewport {viewport_height}"
            );
        }
    }

    #[test]
    #[allow(clippy::assertions_on_constants)] // the point is to pin a compile-time constant
    fn compat_dialog_cap_fits_the_minimum_shell_window() {
        // `shell.rs` opens windows with a 640 pt minimum height; the whole
        // self-hosted compat frame (body + pinned actions) must stay inside it.
        assert!(
            COMPAT_DIALOG_MAX_HEIGHT <= 640.0 - 80.0,
            "compat cap {COMPAT_DIALOG_MAX_HEIGHT} too tall for the minimum window"
        );
    }
}
