// SPDX-License-Identifier: Apache-2.0
//! Select a destination class. The shell confirms the exact plan after preflight.

use async_channel::{Receiver, Sender};
use gpui::{prelude::*, App, Context, Render, SharedString, Window};
use gpui_component::{v_flex, WindowExt as _};
use objport_core::StorageClass;

use crate::i18n::{tr, Locale};
use crate::jobs::BrowseCapabilities;
use crate::ui::dialogs::common::{
    action_row, choice_card, class_label, note, present_dialog, DialogColors, DialogEntity,
    WIDE_DIALOG_WIDTH,
};
use crate::ui::dialogs::state::{available_change_targets, fill};

pub struct ChangeClassDialogRequest {
    pub selection_count: usize,
    pub folder_count: usize,
    pub capabilities: BrowseCapabilities,
    pub default_target: Option<StorageClass>,
}

pub enum ChangeClassDialogOutcome {
    Selected(StorageClass),
    Cancelled,
}

pub fn open_change_class_dialog(
    window: &mut Window,
    cx: &mut App,
    locale: Locale,
    request: ChangeClassDialogRequest,
) -> Receiver<ChangeClassDialogOutcome> {
    let (sender, receiver) = async_channel::unbounded();
    let targets = available_change_targets(&request.capabilities);
    let target = request
        .default_target
        .filter(|class| targets.contains(class))
        .or_else(|| targets.first().copied());
    let entity = cx.new(|_| ChangeClassDialog {
        locale,
        request,
        targets,
        target,
        sender: Some(sender),
    });
    present_dialog(
        window,
        cx,
        entity,
        tr(locale, "class.title").into(),
        WIDE_DIALOG_WIDTH,
    );
    receiver
}

struct ChangeClassDialog {
    locale: Locale,
    request: ChangeClassDialogRequest,
    targets: Vec<StorageClass>,
    target: Option<StorageClass>,
    sender: Option<Sender<ChangeClassDialogOutcome>>,
}

impl Render for ChangeClassDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DialogColors::from_app(cx);
        let locale = self.locale;
        let view = cx.entity();
        let cards = self.targets.iter().map(|&class| {
            let view = view.clone();
            choice_card(
                SharedString::from(format!("class-target-{}", class.as_str())),
                class_label(locale, class).to_owned().into(),
                None,
                self.target == Some(class),
                false,
                colors,
                move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        this.target = Some(class);
                        cx.notify();
                    })
                },
            )
        });
        v_flex()
            .gap_4()
            .child(note(
                fill(
                    tr(locale, "class.intro"),
                    &[
                        ("objects", self.request.selection_count.to_string()),
                        ("folders", self.request.folder_count.to_string()),
                    ],
                ),
                colors,
            ))
            .children(cards)
            .child(action_row(
                locale,
                "class",
                "class.preflight",
                self.target.is_some(),
                false,
                Vec::new(),
                {
                    let view = view.clone();
                    move |_, window, cx| {
                        view.update(cx, |this, cx| this.cancel(cx));
                        window.close_dialog(cx);
                    }
                },
                move |_, window, cx| {
                    if view.update(cx, |this, cx| this.submit(cx)) {
                        window.close_dialog(cx);
                    }
                },
            ))
    }
}

impl DialogEntity for ChangeClassDialog {
    fn submit(&mut self, _cx: &mut Context<Self>) -> bool {
        let Some(class) = self.target else {
            return false;
        };
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(ChangeClassDialogOutcome::Selected(class));
        }
        true
    }

    fn cancel(&mut self, _cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(ChangeClassDialogOutcome::Cancelled);
        }
    }
}
