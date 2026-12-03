// SPDX-License-Identifier: Apache-2.0
//! Delete confirmation.
//!
//! The dialog consumes an unconfirmed [`DeletePlan`] built by the jobs
//! planner, so the visible counts already include folder descendants. It
//! shows total objects and bytes, missing/skipped rows, the class distribution
//! and every class with a minimum-storage duration (IA 30 d, Archive 60 d,
//! Cold/Deep Cold 180 d). Confirm requires an explicit acknowledgement and
//! returns `plan.confirm()`; cancellation performs no mutation.

use async_channel::{Receiver, Sender};
use gpui::{
    div, prelude::*, px, App, Context, IntoElement, ParentElement, Render, SharedString, Window,
};
use gpui_component::{v_flex, WindowExt as _};

use crate::estimate::{format_bytes, format_cny, format_count};
use crate::i18n::{tr, Locale};
use crate::jobs::DeletePlan;
use crate::ui::dialogs::common::{
    action_row, checkbox_line, class_label, error_banner, note, present_dialog, section,
    summary_row, warning, DialogColors, DialogEntity, MEDIUM_DIALOG_WIDTH,
};
use crate::ui::dialogs::state::{delete_object_samples, delete_preview, fill, DeletePreview};

pub struct DeleteDialogRequest {
    pub plan: DeletePlan,
    /// Folder keys from the selection. They are already expanded into the
    /// plan; this only lets the dialog state that descendants are included.
    pub selected_folders: Vec<String>,
    pub selected_objects: usize,
}

#[allow(clippy::large_enum_variant)]
pub enum DeleteDialogOutcome {
    Confirmed(DeletePlan),
    Cancelled,
}

pub fn open_delete_dialog(
    window: &mut Window,
    cx: &mut App,
    locale: Locale,
    request: DeleteDialogRequest,
) -> Receiver<DeleteDialogOutcome> {
    let (sender, receiver) = async_channel::unbounded();
    let title: SharedString = tr(locale, "delete.title").into();
    let entity = cx.new(|cx| DeleteDialog::new(locale, request, sender, cx));
    present_dialog(window, cx, entity, title, MEDIUM_DIALOG_WIDTH);
    receiver
}

struct DeleteDialog {
    locale: Locale,
    plan: Option<DeletePlan>,
    preview: DeletePreview,
    samples: Vec<crate::ui::dialogs::state::DeleteObjectRow>,
    selected_folders: usize,
    selected_objects: usize,
    acknowledged: bool,
    error: Option<&'static str>,
    sender: Option<Sender<DeleteDialogOutcome>>,
}

impl DeleteDialog {
    fn new(
        locale: Locale,
        request: DeleteDialogRequest,
        sender: Sender<DeleteDialogOutcome>,
        _cx: &mut Context<Self>,
    ) -> Self {
        let preview = delete_preview(&request.plan);
        let samples = delete_object_samples(&request.plan, 12);
        Self {
            locale,
            plan: Some(request.plan),
            preview,
            samples,
            selected_folders: request.selected_folders.len(),
            selected_objects: request.selected_objects,
            acknowledged: false,
            error: None,
            sender: Some(sender),
        }
    }
}

impl Render for DeleteDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DialogColors::from_app(cx);
        let locale = self.locale;
        let preview = &self.preview;
        let can_confirm = preview.can_confirm() && self.acknowledged;

        let mut body = v_flex().gap_4();
        body = body.child(warning(tr(locale, "delete.body").to_owned(), colors));
        body = body.child(section(
            tr(locale, "delete.scope").into(),
            v_flex()
                .gap_1()
                .child(summary_row(
                    tr(locale, "delete.objects").into(),
                    format_count(preview.objects as u64).into(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "delete.bytes").into(),
                    format_bytes(preview.total_bytes).into(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "delete.selection").into(),
                    fill(
                        tr(locale, "delete.selectionCounts"),
                        &[
                            ("objects", self.selected_objects.to_string()),
                            ("folders", self.selected_folders.to_string()),
                        ],
                    )
                    .into(),
                    colors,
                ))
                .when(self.selected_folders > 0, |this| {
                    this.child(summary_row(
                        tr(locale, "delete.descendants").into(),
                        preview
                            .objects
                            .saturating_sub(self.selected_objects)
                            .to_string()
                            .into(),
                        colors,
                    ))
                })
                .when(preview.missing > 0, |this| {
                    this.child(summary_row(
                        tr(locale, "delete.missing").into(),
                        preview.missing.to_string().into(),
                        colors,
                    ))
                })
                .when(preview.skipped > 0, |this| {
                    this.child(summary_row(
                        tr(locale, "delete.skipped").into(),
                        preview.skipped.to_string().into(),
                        colors,
                    ))
                }),
            colors,
        ));

        let mut classes = v_flex().gap_1();
        for count in &preview.classes {
            classes = classes.child(summary_row(
                class_label(locale, count.class).to_owned().into(),
                format!(
                    "{} | {}",
                    format_count(count.objects as u64),
                    format_bytes(count.bytes)
                )
                .into(),
                colors,
            ));
        }
        body = body.child(section(
            tr(locale, "delete.classes").into(),
            classes,
            colors,
        ));

        if preview.early_groups.is_empty() {
            body = body.child(note(tr(locale, "delete.noEarlyFee").to_owned(), colors));
        } else {
            let mut groups = v_flex().gap_2();
            for group in &preview.early_groups {
                groups = groups.child(warning(
                    fill(
                        tr(locale, "delete.earlyFee"),
                        &[
                            ("class", class_label(locale, group.class).to_owned()),
                            ("count", group.objects.to_string()),
                            ("days", group.minimum_days.to_string()),
                        ],
                    ),
                    colors,
                ));
            }
            groups = groups.child(note(tr(locale, "delete.earlyFeeNote").to_owned(), colors));
            body = body.child(section(
                tr(locale, "delete.earlyFeeTitle").into(),
                groups,
                colors,
            ));
        }

        body = body.child(section(
            tr(locale, "delete.estimateTitle").into(),
            v_flex()
                .gap_1()
                .child(summary_row(
                    tr(locale, "delete.requests").into(),
                    format_count(preview.fee_requests).into(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "delete.paperFee").into(),
                    preview
                        .paper_fee_cny
                        .map(format_cny)
                        .unwrap_or_else(|| tr(locale, "delete.notEstimated").to_owned())
                        .into(),
                    colors,
                ))
                .child(note(tr(locale, "delete.estimateNote").to_owned(), colors)),
            colors,
        ));

        if !self.samples.is_empty() {
            let mut list = v_flex().gap_1();
            for sample in &self.samples {
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .text_size(px(12.0))
                        .child(div().min_w_0().truncate().child(sample.key.clone()))
                        .child(
                            div()
                                .text_color(colors.muted)
                                .child(format_bytes(sample.size)),
                        ),
                );
            }
            if preview.objects > self.samples.len() {
                list = list.child(note(
                    fill(
                        tr(locale, "delete.more"),
                        &[("count", (preview.objects - self.samples.len()).to_string())],
                    ),
                    colors,
                ));
            }
            body = body.child(section(tr(locale, "delete.preview").into(), list, colors));
        }

        body = body.child(checkbox_line(
            "delete-acknowledge",
            tr(locale, "delete.acknowledge").into(),
            self.acknowledged,
            false,
            {
                let view = cx.entity().clone();
                move |checked, _, cx| {
                    view.update(cx, |this, cx| {
                        this.acknowledged = *checked;
                        this.error = None;
                        cx.notify();
                    });
                }
            },
        ));
        if let Some(key) = self.error {
            body = body.child(error_banner(tr(locale, key).to_owned(), colors));
        }
        body = body.child(action_row(
            locale,
            "delete",
            "delete.confirm",
            can_confirm,
            true,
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

impl super::common::DialogEntity for DeleteDialog {
    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.preview.can_confirm() {
            self.error = Some("delete.emptyPlan");
            cx.notify();
            return false;
        }
        if !self.acknowledged {
            self.error = Some("delete.acknowledgeRequired");
            cx.notify();
            return false;
        }
        let Some(plan) = self.plan.take() else {
            return false;
        };
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(DeleteDialogOutcome::Confirmed(plan.confirm()));
        }
        cx.notify();
        true
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(DeleteDialogOutcome::Cancelled);
        }
        cx.notify();
    }
}
