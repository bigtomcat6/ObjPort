// SPDX-License-Identifier: Apache-2.0
//! Download destination dialog.
//!
//! The destination is chosen only with the native directory picker. Duplicate
//! policy is Skip or Rename; nothing is ever overwritten. The actual listing,
//! restore gate and `.objport-part` workflow are in the jobs download plan.

use std::path::PathBuf;

use async_channel::{Receiver, Sender};
use gpui::{
    div, prelude::*, px, App, Context, IntoElement, ParentElement, PathPromptOptions, Render,
    SharedString, Window,
};
use gpui_component::{button::Button, radio::Radio, v_flex, WindowExt as _};

use crate::estimate::{format_bytes, format_count};
use crate::i18n::{tr, Locale};
use crate::jobs::DuplicatePolicy;
use crate::ui::dialogs::common::{
    action_row, error_banner, note, present_dialog, section, summary_row, warning, DialogColors,
    DialogEntity, NARROW_DIALOG_WIDTH,
};
use crate::ui::dialogs::state::{download_can_submit, download_request, fill};

pub struct DownloadDialogRequest {
    pub prefix: String,
    pub source_label: String,
    pub object_count: usize,
    pub total_bytes: u64,
    pub restore_needed: usize,
    pub running_restores: usize,
    pub suggested_directory: Option<PathBuf>,
    pub initial_duplicate_policy: DuplicatePolicy,
}

pub enum DownloadDialogOutcome {
    Request(crate::jobs::DownloadRequest),
    Cancelled,
}

pub fn open_download_dialog(
    window: &mut Window,
    cx: &mut App,
    locale: Locale,
    request: DownloadDialogRequest,
) -> Receiver<DownloadDialogOutcome> {
    let (sender, receiver) = async_channel::unbounded();
    let title: SharedString = tr(locale, "download.title").into();
    let entity = cx.new(|_cx| DownloadDialog::new(locale, request, sender));
    present_dialog(window, cx, entity, title, NARROW_DIALOG_WIDTH);
    receiver
}

struct DownloadDialog {
    locale: Locale,
    prefix: String,
    source_label: String,
    object_count: usize,
    total_bytes: u64,
    restore_needed: usize,
    running_restores: usize,
    destination: Option<PathBuf>,
    duplicate_policy: DuplicatePolicy,
    error: Option<&'static str>,
    sender: Option<Sender<DownloadDialogOutcome>>,
}

impl DownloadDialog {
    fn new(
        locale: Locale,
        request: DownloadDialogRequest,
        sender: Sender<DownloadDialogOutcome>,
    ) -> Self {
        let destination = request.suggested_directory.filter(|path| path.is_dir());
        Self {
            locale,
            prefix: request.prefix,
            source_label: request.source_label,
            object_count: request.object_count,
            total_bytes: request.total_bytes,
            restore_needed: request.restore_needed,
            running_restores: request.running_restores,
            destination,
            duplicate_policy: request.initial_duplicate_policy,
            error: None,
            sender: Some(sender),
        }
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr(self.locale, "download.pickPrompt").into()),
        });
        let view = cx.entity().clone();
        cx.spawn(async move |_weak, cx| {
            let Ok(answer) = receiver.await else {
                return;
            };
            let Ok(Some(paths)) = answer else {
                return;
            };
            if let Some(path) = paths.into_iter().next() {
                let _ = view.update(cx, |this, cx| {
                    this.destination = Some(path);
                    this.error = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl Render for DownloadDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DialogColors::from_app(cx);
        let locale = self.locale;
        let can_submit = download_can_submit(self.destination.as_deref(), self.duplicate_policy);
        let destination_label = self
            .destination
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| tr(locale, "download.noDestination").to_owned());

        let mut body = v_flex().gap_4();
        body = body.child(section(
            tr(locale, "download.source").into(),
            v_flex()
                .gap_1()
                .child(summary_row(
                    tr(locale, "download.sourceLabel").into(),
                    self.source_label.clone().into(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "download.count").into(),
                    format_count(self.object_count as u64).into(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "download.size").into(),
                    format_bytes(self.total_bytes).into(),
                    colors,
                ))
                .when(self.restore_needed > 0, |this| {
                    this.child(warning(
                        fill(
                            tr(locale, "download.restoreNeeded"),
                            &[("count", self.restore_needed.to_string())],
                        ),
                        colors,
                    ))
                })
                .when(self.running_restores > 0, |this| {
                    this.child(note(
                        fill(
                            tr(locale, "download.runningRestores"),
                            &[("count", self.running_restores.to_string())],
                        ),
                        colors,
                    ))
                }),
            colors,
        ));

        body = body.child(section(
            tr(locale, "download.destination").into(),
            v_flex()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_size(px(12.0))
                                .text_color(colors.muted)
                                .child(destination_label),
                        )
                        .child(
                            Button::new("download-choose")
                                .label(tr(locale, "dialog.browse"))
                                .on_click({
                                    let view = cx.entity().clone();
                                    move |_, _, cx| {
                                        view.update(cx, |this, cx| this.choose(cx));
                                    }
                                }),
                        ),
                )
                .child(note(
                    tr(locale, "download.destinationHint").to_owned(),
                    colors,
                )),
            colors,
        ));

        let policy_row = |policy: DuplicatePolicy| {
            Radio::new(SharedString::from(format!(
                "download-policy-{}",
                match policy {
                    DuplicatePolicy::Skip => "skip",
                    DuplicatePolicy::Rename => "rename",
                }
            )))
            .label(match policy {
                DuplicatePolicy::Skip => tr(locale, "download.skip"),
                DuplicatePolicy::Rename => tr(locale, "download.rename"),
            })
            .checked(self.duplicate_policy == policy)
            .on_click({
                let view = cx.entity().clone();
                move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        this.duplicate_policy = policy;
                        cx.notify();
                    });
                }
            })
        };
        body = body.child(section(
            tr(locale, "download.duplicates").into(),
            v_flex()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .gap_4()
                        .child(policy_row(DuplicatePolicy::Skip))
                        .child(policy_row(DuplicatePolicy::Rename)),
                )
                .child(note(tr(locale, "download.note").to_owned(), colors)),
            colors,
        ));

        if let Some(key) = self.error {
            body = body.child(error_banner(tr(locale, key).to_owned(), colors));
        }
        body = body.child(action_row(
            locale,
            "download",
            "download.confirm",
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

impl super::common::DialogEntity for DownloadDialog {
    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(destination) = self.destination.clone() else {
            self.error = Some("download.chooseFirst");
            cx.notify();
            return false;
        };
        let Some(request) = download_request(&self.prefix, &destination, self.duplicate_policy)
        else {
            self.error = Some("download.destinationInvalid");
            cx.notify();
            return false;
        };
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(DownloadDialogOutcome::Request(request));
        }
        cx.notify();
        true
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(DownloadDialogOutcome::Cancelled);
        }
        cx.notify();
    }
}
