// SPDX-License-Identifier: Apache-2.0
//! Restore dialog for Archive, ColdArchive and DeepColdArchive objects.
//!
//! Defaults to 7 days, offers 1..=7 days for Archive and 1..=365 for the cold
//! classes, restricts tier choice to Standard/High, and skips an object whose
//! restore is already running or already restored. The restore itself is
//! planned and executed by `crate::jobs`; this dialog returns a typed
//! [`crate::jobs::RestoreRequest`].

use async_channel::{Receiver, Sender};
use gpui::{
    prelude::*, App, Context, Entity, IntoElement, ParentElement, Render, SharedString,
    Subscription, Window,
};
use gpui_component::{
    input::{InputEvent, InputState},
    radio::Radio,
    v_flex, WindowExt as _,
};

use crate::estimate::{format_cny, format_count};
use crate::i18n::{tr, Locale};
use crate::jobs::browse::{BrowseCapabilities, BrowseObject};
use crate::ui::dialogs::common::{
    action_row, class_label, error_banner, form, input_field, note, present_dialog, section,
    summary_row, text_input, DialogColors, DialogEntity, MEDIUM_DIALOG_WIDTH,
};
use crate::ui::dialogs::state::{fill, restore_preview, restore_request, RestorePreview};

pub struct RestoreDialogRequest {
    pub candidates: Vec<BrowseObject>,
    pub capabilities: BrowseCapabilities,
    pub default_days: u32,
}

pub enum RestoreDialogOutcome {
    Request(crate::jobs::RestoreRequest),
    Cancelled,
}

pub fn open_restore_dialog(
    window: &mut Window,
    cx: &mut App,
    locale: Locale,
    request: RestoreDialogRequest,
) -> Receiver<RestoreDialogOutcome> {
    let (sender, receiver) = async_channel::unbounded();
    let title: SharedString = tr(locale, "restore.title").into();
    let entity = cx.new(|cx| RestoreDialog::new(window, cx, locale, request, sender));
    present_dialog(window, cx, entity, title, MEDIUM_DIALOG_WIDTH);
    receiver
}

struct RestoreDialog {
    locale: Locale,
    candidates: Vec<BrowseObject>,
    preview: RestorePreview,
    days: Entity<InputState>,
    high_priority: bool,
    error: Option<&'static str>,
    sender: Option<Sender<RestoreDialogOutcome>>,
    _subscriptions: Vec<Subscription>,
}

impl RestoreDialog {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        locale: Locale,
        request: RestoreDialogRequest,
        sender: Sender<RestoreDialogOutcome>,
    ) -> Self {
        let preview = restore_preview(&request.candidates, &request.capabilities);
        let default_days = preview.default_days(if request.default_days == 0 {
            7
        } else {
            request.default_days
        });
        let days = text_input(
            window,
            cx,
            tr(locale, "restore.daysPlaceholder"),
            &default_days.to_string(),
            false,
        );
        let mut this = Self {
            locale,
            candidates: request.candidates,
            preview,
            days,
            high_priority: false,
            error: None,
            sender: Some(sender),
            _subscriptions: Vec::new(),
        };
        let input = this.days.clone();
        this._subscriptions.push(cx.subscribe(
            &input,
            |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            },
        ));
        this
    }

    fn days(&self, cx: &App) -> Option<u32> {
        self.days.read(cx).value().trim().parse::<u32>().ok()
    }
}

impl Render for RestoreDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DialogColors::from_app(cx);
        let locale = self.locale;
        let preview = &self.preview;
        let parsed_days = self.days(cx);
        let days_valid = parsed_days.is_some_and(|days| preview.days_valid(days));
        let can_submit =
            parsed_days.is_some_and(|days| preview.can_submit(days, self.high_priority));

        let class_names = if preview.classes.is_empty() {
            tr(locale, "restore.folderClasses").to_owned()
        } else {
            preview
                .classes
                .iter()
                .map(|class| class_label(locale, *class))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut body = v_flex().gap_4();
        body = body.child(note(
            fill(
                tr(locale, "restore.intro"),
                &[
                    ("objects", preview.restorable.to_string()),
                    ("folders", preview.folders.to_string()),
                    ("classes", class_names),
                ],
            ),
            colors,
        ));

        let skip_total = preview.skipped.total();
        if skip_total > 0 {
            let mut skips = v_flex().gap_1();
            if preview.skipped.running > 0 {
                skips = skips.child(summary_row(
                    tr(locale, "restore.running").into(),
                    preview.skipped.running.to_string().into(),
                    colors,
                ));
            }
            if preview.skipped.already_restored > 0 {
                skips = skips.child(summary_row(
                    tr(locale, "restore.alreadyRestored").into(),
                    preview.skipped.already_restored.to_string().into(),
                    colors,
                ));
            }
            if preview.skipped.not_archive > 0 {
                skips = skips.child(summary_row(
                    tr(locale, "restore.notArchive").into(),
                    preview.skipped.not_archive.to_string().into(),
                    colors,
                ));
            }
            if preview.skipped.unsupported > 0 {
                skips = skips.child(summary_row(
                    tr(locale, "restore.unsupported").into(),
                    preview.skipped.unsupported.to_string().into(),
                    colors,
                ));
            }
            if preview.skipped.unknown > 0 {
                skips = skips.child(summary_row(
                    tr(locale, "restore.unknown").into(),
                    preview.skipped.unknown.to_string().into(),
                    colors,
                ));
            }
            body = body.child(section(tr(locale, "restore.skipped").into(), skips, colors));
        }

        if preview.folders > 0 {
            body = body.child(note(
                tr(locale, "restore.foldersResolved").to_owned(),
                colors,
            ));
        }

        let day_help = fill(
            tr(locale, "restore.daysRange"),
            &[
                ("min", preview.min_days.to_string()),
                ("max", preview.max_days.to_string()),
            ],
        );
        let day_error = if parsed_days.is_none() || !days_valid {
            Some(tr(locale, "restore.daysInvalid").to_owned().into())
        } else {
            None
        };
        body = body.child(form(vec![input_field(
            locale,
            "restore.days",
            &self.days,
            Some(day_help.into()),
            day_error,
            colors,
        )]));

        let mut priority = v_flex()
            .gap_2()
            .child(
                Radio::new("restore-standard")
                    .label(tr(locale, "restore.priorityStandard"))
                    .checked(!self.high_priority)
                    .on_click({
                        let view = cx.entity().clone();
                        move |_, _, cx| {
                            view.update(cx, |this, cx| {
                                this.high_priority = false;
                                cx.notify();
                            });
                        }
                    }),
            )
            .child(
                Radio::new("restore-high")
                    .label(tr(locale, "restore.priorityHigh"))
                    .checked(self.high_priority)
                    .disabled(!preview.high_allowed)
                    .on_click({
                        let view = cx.entity().clone();
                        move |_, _, cx| {
                            view.update(cx, |this, cx| {
                                if this.preview.high_allowed {
                                    this.high_priority = true;
                                    cx.notify();
                                }
                            });
                        }
                    }),
            );
        if !preview.high_allowed {
            priority = priority.child(note(tr(locale, "restore.archiveNoTier").to_owned(), colors));
        }
        if preview.deep_cold {
            priority = priority.child(note(tr(locale, "restore.deepColdTime").to_owned(), colors));
        }
        body = body.child(section(
            tr(locale, "restore.priority").into(),
            priority,
            colors,
        ));

        let fee = preview.paper_request_fee_cny();
        body = body.child(section(
            tr(locale, "restore.estimateTitle").into(),
            v_flex()
                .gap_1()
                .child(summary_row(
                    tr(locale, "restore.knownRequests").into(),
                    format_count(preview.known_requests()).into(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "restore.paperFee").into(),
                    fee.map(format_cny)
                        .unwrap_or_else(|| tr(locale, "restore.notEstimated").to_owned())
                        .into(),
                    colors,
                ))
                .child(note(tr(locale, "restore.estimateNote").to_owned(), colors)),
            colors,
        ));

        if let Some(key) = self.error {
            body = body.child(error_banner(tr(locale, key).to_owned(), colors));
        }
        body = body.child(action_row(
            locale,
            "restore",
            "restore.confirm",
            can_submit,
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

impl super::common::DialogEntity for RestoreDialog {
    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(days) = self.days(cx) else {
            self.error = Some("restore.daysInvalid");
            cx.notify();
            return false;
        };
        if !self.preview.can_submit(days, self.high_priority) {
            self.error = Some(if !self.preview.days_valid(days) {
                "restore.daysInvalid"
            } else if self.preview.restorable == 0 && self.preview.folders == 0 {
                "restore.noTargets"
            } else {
                "restore.priorityUnavailable"
            });
            cx.notify();
            return false;
        }
        let Some(request) =
            restore_request(&self.preview, &self.candidates, days, self.high_priority)
        else {
            return false;
        };
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(RestoreDialogOutcome::Request(request));
        }
        cx.notify();
        true
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(RestoreDialogOutcome::Cancelled);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialogs::state::restore_preview;

    fn deep_cold() -> BrowseObject {
        BrowseObject {
            key: "a.bin".to_owned(),
            size: 1,
            class: objport_core::StorageClass::DeepColdArchive,
            last_modified: None,
            etag: None,
            restore: crate::jobs::browse::RestoreState::NotRestored,
            sha256: None,
            is_folder: false,
        }
    }

    #[test]
    fn deep_cold_preview_offers_high_priority() {
        let preview = restore_preview(&[deep_cold()], &BrowseCapabilities::conservative());
        assert!(preview.high_allowed);
        assert_eq!(preview.default_days(7), 7);
        assert!(preview.can_submit(7, true));
    }
}
