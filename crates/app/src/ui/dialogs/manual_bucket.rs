// SPDX-License-Identifier: Apache-2.0
//! Manual bucket name/region dialog for a connection whose ListBuckets was
//! denied.
//!
//! The shell forwards the validated value to
//! `BrowserState::add_manual_bucket`, which validates again. No remote request
//! is made here.

use async_channel::{Receiver, Sender};
use gpui::{
    prelude::*, App, Context, Entity, IntoElement, ParentElement, Render, SharedString,
    Subscription, Window,
};
use gpui_component::{
    input::{InputEvent, InputState},
    v_flex, WindowExt as _,
};

use crate::i18n::{tr, Locale};
use crate::ui::dialogs::common::{
    action_row, error_banner, form, input_field, note, present_dialog, text_input, DialogColors,
    DialogEntity, NARROW_DIALOG_WIDTH,
};
use crate::ui::dialogs::state::manual_bucket;

pub struct ManualBucketDialogRequest {
    pub connection_label: String,
}

pub enum ManualBucketDialogOutcome {
    Add { name: String, region: String },
    Cancelled,
}

pub fn open_manual_bucket_dialog(
    window: &mut Window,
    cx: &mut App,
    locale: Locale,
    request: ManualBucketDialogRequest,
) -> Receiver<ManualBucketDialogOutcome> {
    let (sender, receiver) = async_channel::unbounded();
    let title: SharedString = tr(locale, "bucket.title").into();
    let entity = cx.new(|cx| ManualBucketDialog::new(window, cx, locale, request, sender));
    present_dialog(window, cx, entity, title, NARROW_DIALOG_WIDTH);
    receiver
}

struct ManualBucketDialog {
    locale: Locale,
    connection_label: String,
    name: Entity<InputState>,
    region: Entity<InputState>,
    error: bool,
    sender: Option<Sender<ManualBucketDialogOutcome>>,
    _subscriptions: Vec<Subscription>,
}

impl ManualBucketDialog {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        locale: Locale,
        request: ManualBucketDialogRequest,
        sender: Sender<ManualBucketDialogOutcome>,
    ) -> Self {
        let name = text_input(window, cx, tr(locale, "bucket.namePlaceholder"), "", false);
        let region = text_input(
            window,
            cx,
            tr(locale, "bucket.regionPlaceholder"),
            "cn-hangzhou",
            false,
        );
        let mut this = Self {
            locale,
            connection_label: request.connection_label,
            name,
            region,
            error: false,
            sender: Some(sender),
            _subscriptions: Vec::new(),
        };
        for input in [&this.name, &this.region] {
            this._subscriptions.push(cx.subscribe(
                input,
                |this: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.error = false;
                        cx.notify();
                    }
                },
            ));
        }
        this
    }
}

impl Render for ManualBucketDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DialogColors::from_app(cx);
        let locale = self.locale;
        let name = self.name.read(cx).value().to_string();
        let region = self.region.read(cx).value().to_string();
        let valid = manual_bucket(&name, &region).is_some();

        let mut body = v_flex().gap_4();
        body = body.child(note(
            format!(
                "{}: {}",
                tr(locale, "bucket.connection"),
                self.connection_label
            ),
            colors,
        ));
        body = body.child(note(tr(locale, "bucket.hint").to_owned(), colors));
        let fields = vec![
            input_field(
                locale,
                "bucket.name",
                &self.name,
                None,
                self.error
                    .then(|| tr(locale, "bucket.nameInvalid").to_owned().into()),
                colors,
            ),
            input_field(
                locale,
                "bucket.region",
                &self.region,
                Some(tr(locale, "bucket.regionHelp").into()),
                self.error
                    .then(|| tr(locale, "bucket.regionInvalid").to_owned().into()),
                colors,
            ),
        ];
        body = body.child(form(fields));
        if self.error {
            body = body.child(error_banner(
                tr(locale, "bucket.invalid").to_owned(),
                colors,
            ));
        }
        body = body.child(action_row(
            locale,
            "bucket",
            "bucket.add",
            valid,
            false,
            Vec::new(),
            {
                let view = cx.entity().clone();
                move |_, window, cx| {
                    view.update(cx, |this, cx| this.cancel(cx));
                    window.close_dialog(cx);
                }
            },
            {
                let view = cx.entity().clone();
                move |_, window, cx| {
                    let submitted = view.update(cx, |this, cx| this.submit(cx));
                    if submitted {
                        window.close_dialog(cx);
                    }
                }
            },
        ));
        body
    }
}

impl super::common::DialogEntity for ManualBucketDialog {
    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        let name = self.name.read(cx).value().to_string();
        let region = self.region.read(cx).value().to_string();
        let Some(entry) = manual_bucket(&name, &region) else {
            self.error = true;
            cx.notify();
            return false;
        };
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(ManualBucketDialogOutcome::Add {
                name: entry.name,
                region: entry.region,
            });
        }
        cx.notify();
        true
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(ManualBucketDialogOutcome::Cancelled);
        }
        cx.notify();
    }
}
