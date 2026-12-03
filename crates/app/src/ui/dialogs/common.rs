// SPDX-License-Identifier: Apache-2.0
//! Shared GPUI presentation helpers for the native dialogs.
//!
//! These helpers only render; they never validate or mutate state. Every label
//! comes from the locale table through [`crate::i18n::tr`].

use gpui::{
    div, prelude::*, px, AnyElement, App, Div, Entity, Hsla, IntoElement, ParentElement, Render,
    SharedString, Styled, Window,
};
use gpui_component::{
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    form::{field, v_form, Field},
    input::{Input, InputState},
    radio::Radio,
    v_flex, ActiveTheme, Disableable, StyledExt as _, WindowExt as _,
};

use crate::i18n::{tr, Locale};

/// Dialog widths from the Scheme C prototypes, fitted to the 1080 pt shell.
pub const WIDE_DIALOG_WIDTH: f32 = 760.0;
pub const MEDIUM_DIALOG_WIDTH: f32 = 600.0;
pub const NARROW_DIALOG_WIDTH: f32 = 540.0;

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

/// A footer action button. The primary variant is used for the confirming
/// action; destructive dialogs pass `danger = true`.
pub(crate) fn action_button(
    id: impl Into<gpui::ElementId>,
    label: SharedString,
    enabled: bool,
    danger: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let button = Button::new(id).label(label).disabled(!enabled);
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
        .label(label)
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

/// The in-body action row used by every dialog. The row lives inside the
/// dialog body so its labels and enabled state re-render with the dialog
/// entity; the dialog's own Enter/Escape handlers still call the same methods.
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
    let mut row = div().flex().items_center().justify_end().gap_2().pt_2();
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
pub(crate) trait DialogEntity: Render + Sized + 'static {
    fn submit(&mut self, cx: &mut gpui::Context<Self>) -> bool;
    fn cancel(&mut self, cx: &mut gpui::Context<Self>);
}

/// Present one dialog entity. The entity is the dialog body; it owns its
/// action row, so enabled state and result banners re-render with it. Escape,
/// the close icon and the overlay route through the same cancel path.
pub(crate) fn present_dialog<D: DialogEntity>(
    window: &mut Window,
    cx: &mut App,
    entity: Entity<D>,
    title: SharedString,
    width: f32,
) {
    let view = entity.clone();
    window.open_dialog(cx, move |dialog, _window, _cx| {
        let ok_view = view.clone();
        let cancel_view = view.clone();
        let body_view = view.clone();
        dialog
            .title(
                div()
                    .text_size(px(16.0))
                    .font_semibold()
                    .child(title.clone()),
            )
            .w(px(width))
            .overlay_closable(false)
            .close_button(true)
            .on_ok(move |_, _window, cx| ok_view.update(cx, |this, cx| this.submit(cx)))
            .on_cancel(move |_, _window, cx| {
                cancel_view.update(cx, |this, cx| this.cancel(cx));
                true
            })
            .child(body_view)
    });
}
