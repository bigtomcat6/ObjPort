// SPDX-License-Identifier: Apache-2.0
//! Flat render adapters matching the shell's `window.md` seam.
//!
//! The full dialog entities in [`super::connection`] and [`super::upload`]
//! own their lifecycle and return a typed outcome through a channel. The shell
//! was written against a simpler pair of pure render functions that receive an
//! owned state and forward user intent as an event. Both shapes are supported:
//! this module is the pure adapter, while the `open_*` functions open a real
//! `gpui_component::Dialog` and return the typed value.
//!
//! Nothing here reads an input value or performs I/O; the shell owns the field
//! entities and the state transitions.

use std::rc::Rc;

use gpui::{div, prelude::*, px, AnyElement, Entity, IntoElement, ParentElement, SharedString};
use gpui_component::{
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    form::{field, v_form},
    input::{Input, InputState},
    radio::Radio,
    v_flex, Disableable, StyledExt as _,
};

use crate::i18n::{tr, Locale};
use crate::ui::dialogs::common::{
    button_text, choice_card, choice_card_with_value, framed_dialog_body, DialogColors,
};
use crate::ui::dialogs::state::{fill, upload_class_card, upload_class_for_row_id};

/// One field-level validation message supplied by the shell.
pub struct DialogFieldIssue {
    pub field: &'static str,
    pub message: String,
}

pub struct ConnectionDialogFields {
    pub name: Entity<InputState>,
    pub access_key_id: Entity<InputState>,
    pub secret: Entity<InputState>,
    pub region: Entity<InputState>,
    pub endpoint: Entity<InputState>,
}

pub struct ConnectionProviderRow {
    pub name: String,
    pub detail: String,
    pub supported: bool,
    pub selected: bool,
}

pub struct ConnectionDialogState {
    pub title: String,
    pub fields: ConnectionDialogFields,
    pub endpoint_auto: bool,
    pub transfer_acceleration: bool,
    pub acceleration_note: String,
    pub testing: bool,
    pub test_summary: Option<String>,
    pub save_enabled: bool,
    pub issues: Vec<DialogFieldIssue>,
    pub secret_note: String,
    pub providers: Vec<ConnectionProviderRow>,
}

#[derive(Clone, Debug)]
pub enum ConnectionDialogEvent {
    ToggleAcceleration(bool),
    SelectEndpointAuto,
    SelectEndpointCustom,
    Test,
    Save,
    Cancel,
}

/// Render the connection body for the shell's overlay. The shell reads and
/// validates the five input values; this function only dispatches events.
pub fn connection_dialog(
    state: &ConnectionDialogState,
    locale: Locale,
    on_event: impl Fn(ConnectionDialogEvent) + 'static,
) -> AnyElement {
    let on_event = Rc::new(on_event);
    let colors = DialogColors::shell_light();
    let mut body = v_flex().gap_4();
    body = body.child(
        div()
            .text_size(px(16.0))
            .font_semibold()
            .text_color(colors.foreground)
            .child(state.title.clone()),
    );

    let providers = state
        .providers
        .iter()
        .enumerate()
        .map(|(index, provider)| {
            choice_card(
                ("connection-provider", index),
                provider.name.clone().into(),
                Some(provider.detail.clone().into()),
                provider.selected,
                !provider.supported,
                colors,
                |_, _, _| {},
            )
        })
        .collect::<Vec<_>>();
    body = body.child(
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_size(px(13.0))
                    .font_semibold()
                    .child(tr(locale, "connection.provider")),
            )
            .child(div().grid().grid_cols(2).gap_2().children(providers)),
    );

    let fields = vec![
        field()
            .label(tr(locale, "connection.label"))
            .child(Input::new(&state.fields.name)),
        field()
            .label(tr(locale, "connection.accessKeyId"))
            .child(Input::new(&state.fields.access_key_id)),
        field()
            .label(tr(locale, "connection.secret"))
            .child(Input::new(&state.fields.secret))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(colors.muted)
                    .child(state.secret_note.clone()),
            ),
        field()
            .label(tr(locale, "connection.region"))
            .child(Input::new(&state.fields.region)),
    ];
    if !state.issues.is_empty() {
        body = body.child(v_flex().gap_1().children(state.issues.iter().map(|issue| {
            div()
                .text_size(px(12.0))
                .text_color(colors.danger)
                .child(issue.message.clone())
        })));
    }

    body = body.child(v_form().gap_3().children(fields));

    let endpoint_choices = div()
        .flex()
        .gap_4()
        .child(
            Radio::new("connection-endpoint-auto")
                .label(tr(locale, "connection.endpointAuto"))
                .checked(state.endpoint_auto)
                .on_click({
                    let callback = on_event.clone();
                    move |_, _, _| callback(ConnectionDialogEvent::SelectEndpointAuto)
                }),
        )
        .child(
            Radio::new("connection-endpoint-custom")
                .label(tr(locale, "connection.endpointCustom"))
                .checked(!state.endpoint_auto)
                .on_click({
                    let callback = on_event.clone();
                    move |_, _, _| callback(ConnectionDialogEvent::SelectEndpointCustom)
                }),
        );
    body = body.child(
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_size(px(13.0))
                    .font_semibold()
                    .child(tr(locale, "connection.endpoint")),
            )
            .child(endpoint_choices)
            .child(Input::new(&state.fields.endpoint).disabled(state.endpoint_auto)),
    );

    body = body.child(
        Checkbox::new("connection-provider-acceleration")
            .label(tr(locale, "connection.acceleration"))
            .checked(state.transfer_acceleration)
            .disabled(true)
            .on_click({
                let callback = on_event.clone();
                move |checked, _, _| callback(ConnectionDialogEvent::ToggleAcceleration(*checked))
            }),
    );
    body = body.child(
        div()
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(state.acceleration_note.clone()),
    );

    if let Some(summary) = &state.test_summary {
        body = body.child(
            div()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .text_size(px(12.0))
                .text_color(colors.muted)
                .child(summary.clone()),
        );
    }

    let test_label = if state.testing {
        tr(locale, "dialog.testing")
    } else {
        tr(locale, "dialog.test")
    };
    body = body.child(
        div().flex().items_center().justify_between().gap_3().child(
            Button::new("connection-test")
                .child(button_text(test_label))
                .disabled(state.testing)
                .on_click({
                    let callback = on_event.clone();
                    move |_, _, _| callback(ConnectionDialogEvent::Test)
                }),
        ),
    );

    let actions = div()
        .flex()
        .items_center()
        .justify_end()
        .gap_2()
        .pt_2()
        .child(
            Button::new("connection-cancel")
                .child(button_text(tr(locale, "dialog.cancel")))
                .on_click({
                    let callback = on_event.clone();
                    move |_, _, _| callback(ConnectionDialogEvent::Cancel)
                }),
        )
        .child(
            Button::new("connection-save")
                .child(button_text(tr(locale, "connection.save")))
                .primary()
                .disabled(!state.save_enabled)
                .on_click({
                    let callback = on_event.clone();
                    move |_, _, _| callback(ConnectionDialogEvent::Save)
                }),
        );
    framed_dialog_body(body.into_any_element(), actions.into_any_element())
}

pub struct UploadGroupRow {
    /// Stable remove-target id (not necessarily the display name).
    pub id: String,
    pub name: String,
    pub detail: String,
    pub selected: bool,
}

pub struct UploadChoiceRow {
    /// Stable id: standard / ia / archive / cold / deep, or convert / direct /
    /// lifecycle for a mode row.
    pub id: String,
    pub name: String,
    pub description: String,
    pub price: String,
    pub selected: bool,
}

pub struct UploadDialogState {
    pub title: String,
    pub target: String,
    pub pending_summary: String,
    pub groups: Vec<UploadGroupRow>,
    pub classes: Vec<UploadChoiceRow>,
    pub write_modes: Vec<UploadChoiceRow>,
    pub show_write_modes: bool,
    pub conflict_summary: String,
    pub warning: String,
    pub note: String,
    pub estimate: String,
    pub primary_label: String,
    pub primary_enabled: bool,
}

#[derive(Clone, Debug)]
pub enum UploadDialogEvent {
    AddFiles,
    AddFolder,
    SelectClass(String),
    SelectMode(String),
    RemoveGroup(String),
    Start,
    Cancel,
}

/// Render the upload body for the shell's overlay. The shell owns the scan and
/// queue submission; `Start` only dispatches intent.
pub fn upload_dialog(
    state: &UploadDialogState,
    locale: Locale,
    on_event: impl Fn(UploadDialogEvent) + 'static,
) -> AnyElement {
    let on_event = Rc::new(on_event);
    let colors = DialogColors::shell_light();

    let groups = state
        .groups
        .iter()
        .map(|group| {
            let id = group.id.clone();
            div()
                .flex()
                .items_center()
                .gap_3()
                .p_2()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().text_size(px(13.0)).child(group.name.clone()))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(colors.muted)
                                .child(group.detail.clone()),
                        ),
                )
                .when(group.selected, |this| {
                    this.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(colors.primary)
                            .child("✓"),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("upload-remove-{}", group.id)))
                        .child(button_text(tr(locale, "dialog.remove")))
                        .on_click({
                            let callback = on_event.clone();
                            move |_, _, _| callback(UploadDialogEvent::RemoveGroup(id.clone()))
                        }),
                )
                .into_any_element()
        })
        .collect::<Vec<_>>();

    let mut body = v_flex().gap_4();
    body = body.child(
        div()
            .text_size(px(16.0))
            .font_semibold()
            .text_color(colors.foreground)
            .child(state.title.clone()),
    );
    body = body.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("upload-add-files")
                    .child(button_text(tr(locale, "upload.addFiles")))
                    .on_click({
                        let callback = on_event.clone();
                        move |_, _, _| callback(UploadDialogEvent::AddFiles)
                    }),
            )
            .child(
                Button::new("upload-add-folder")
                    .child(button_text(tr(locale, "upload.addFolder")))
                    .on_click({
                        let callback = on_event.clone();
                        move |_, _, _| callback(UploadDialogEvent::AddFolder)
                    }),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(colors.muted)
                    .child(format!("{} | {}", state.target, state.pending_summary)),
            ),
    );
    body = body.child(v_flex().gap_1().children(groups));
    body = body.child(
        div()
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(state.conflict_summary.clone()),
    );

    let classes = state
        .classes
        .iter()
        .map(|row| {
            let id = row.id.clone();
            // The five well-known class ids use the same plain-language copy
            // and indicative reference price as the production dialog, so a
            // caller that still passes the old adapter wording cannot leak it
            // through this render path.
            let (description, price) = if let Some(class) = upload_class_for_row_id(&row.id) {
                let card = upload_class_card(class);
                (
                    tr(locale, card.description_key).to_owned(),
                    card.price_cny_per_gb_month.map(|price| {
                        fill(
                            tr(locale, "upload.classPrice"),
                            &[("price", price.to_owned())],
                        )
                    }),
                )
            } else {
                let price = (!row.price.is_empty()).then(|| row.price.clone());
                (row.description.clone(), price)
            };
            choice_card_with_value(
                SharedString::from(format!("upload-class-{}", row.id)),
                row.name.clone().into(),
                Some(description.into()),
                price.map(Into::into),
                row.selected,
                false,
                colors,
                {
                    let callback = on_event.clone();
                    move |_, _, _| callback(UploadDialogEvent::SelectClass(id.clone()))
                },
            )
        })
        .collect::<Vec<_>>();
    body = body.child(
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_size(px(13.0))
                    .font_semibold()
                    .child(tr(locale, "upload.storageClass")),
            )
            .children(classes)
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(colors.muted)
                    .child(tr(locale, "upload.classPriceCaveat")),
            ),
    );

    if state.show_write_modes {
        let modes = state
            .write_modes
            .iter()
            .map(|row| {
                let id = row.id.clone();
                v_flex()
                    .gap_1()
                    .child(
                        Radio::new(SharedString::from(format!("upload-mode-{}", row.id)))
                            .label(row.name.clone())
                            .checked(row.selected)
                            .on_click({
                                let callback = on_event.clone();
                                move |_, _, _| callback(UploadDialogEvent::SelectMode(id.clone()))
                            }),
                    )
                    .when(!row.description.is_empty(), |this| {
                        this.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(colors.muted)
                                .child(row.description.clone()),
                        )
                    })
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        body = body.child(
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_semibold()
                        .child(tr(locale, "upload.writeMode")),
                )
                .children(modes),
        );
    }

    if !state.warning.is_empty() {
        body = body.child(
            div()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(colors.warning)
                .text_size(px(12.0))
                .text_color(colors.warning)
                .child(state.warning.clone()),
        );
    }
    body = body.child(
        div()
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(state.note.clone()),
    );
    body = body.child(
        div()
            .p_3()
            .rounded_lg()
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(state.estimate.clone()),
    );
    let actions = div()
        .flex()
        .items_center()
        .justify_end()
        .gap_2()
        .pt_2()
        .child(
            Button::new("upload-cancel")
                .child(button_text(tr(locale, "dialog.cancel")))
                .on_click({
                    let callback = on_event.clone();
                    move |_, _, _| callback(UploadDialogEvent::Cancel)
                }),
        )
        .child(
            Button::new("upload-start")
                .child(button_text(state.primary_label.clone()))
                .primary()
                .disabled(!state.primary_enabled)
                .on_click({
                    let callback = on_event.clone();
                    move |_, _, _| callback(UploadDialogEvent::Start)
                }),
        );
    framed_dialog_body(body.into_any_element(), actions.into_any_element())
}
