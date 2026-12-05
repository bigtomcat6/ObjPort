// SPDX-License-Identifier: Apache-2.0
//! Upload dialog: local file/folder selection, capability-driven write modes,
//! skip/rename conflict policy, and a paper request estimate.
//!
//! The native picker accepts files and folders with no extension filter. The
//! selection is scanned by `crate::jobs::scan_local` on the GPUI background
//! executor; every decision about modes, limits and cost reuses the pure
//! helpers in [`super::state`] and `crate::estimate`.

use std::path::PathBuf;

use async_channel::{Receiver, Sender};
use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, IntoElement, ParentElement,
    PathPromptOptions, Render, SharedString, Task, Window,
};
use gpui_component::{
    button::Button, radio::Radio, v_flex, Disableable, StyledExt as _, WindowExt as _,
};

use crate::connections::WriteMode;
use crate::estimate::{format_bytes, format_cny, format_count};
use crate::i18n::{tr, Locale};
use crate::jobs::UploadLifecycle;
use crate::jobs::{scan_local, DuplicatePolicy, LocalScanRequest, LocalScanResult};
use crate::scan::ScannedFile;
use crate::ui::dialogs::common::{
    action_row, button_text, choice_card_with_value, class_label, note, present_dialog, section,
    summary_row, warning, DialogColors, WIDE_DIALOG_WIDTH,
};
use crate::ui::dialogs::state::{
    available_write_modes, fill, scanned_files, selectable_classes, upload_can_submit,
    upload_class_card, upload_estimate_view, upload_lifecycle, upload_part_problem,
    UploadClassCapability, UploadCostBasis,
};

pub struct UploadTarget {
    pub connection_label: String,
    pub bucket: String,
    pub region: String,
    /// Object-key prefix supplied to `scan_local`.
    pub prefix: String,
}

pub struct UploadDialogRequest {
    pub target: UploadTarget,
    pub classes: Vec<UploadClassCapability>,
    pub part_size_bytes: u64,
    pub concurrency: u16,
    pub initial_selection: Option<LocalScanResult>,
    pub initial_duplicate_policy: DuplicatePolicy,
}

pub struct UploadDialogStart {
    pub entries: Vec<crate::jobs::UploadEntry>,
    pub lifecycle: UploadLifecycle,
    pub duplicate_policy: DuplicatePolicy,
    pub total_bytes: u64,
}

pub enum UploadDialogOutcome {
    Start(UploadDialogStart),
    Cancelled,
}

pub fn open_upload_dialog(
    window: &mut Window,
    cx: &mut App,
    locale: Locale,
    request: UploadDialogRequest,
) -> Receiver<UploadDialogOutcome> {
    let (sender, receiver) = async_channel::unbounded();
    let title: SharedString = tr(locale, "upload.title").into();
    let entity = cx.new(|cx| UploadDialog::new(cx, locale, request, sender));
    present_dialog(window, cx, entity, title, WIDE_DIALOG_WIDTH);
    receiver
}

struct UploadDialog {
    locale: Locale,
    target: UploadTarget,
    classes: Vec<UploadClassCapability>,
    part_size_bytes: u64,
    concurrency: u16,
    selection: Option<LocalScanResult>,
    picked_paths: Vec<PathBuf>,
    duplicate_policy: DuplicatePolicy,
    class: objport_core::StorageClass,
    mode: WriteMode,
    scan_error: Option<String>,
    error: Option<&'static str>,
    scanning: bool,
    scan_generation: u64,
    scan_task: Option<Task<()>>,
    sender: Option<Sender<UploadDialogOutcome>>,
}

impl UploadDialog {
    fn new(
        _cx: &mut Context<Self>,
        locale: Locale,
        request: UploadDialogRequest,
        sender: Sender<UploadDialogOutcome>,
    ) -> Self {
        let classes = selectable_classes(&request.classes);
        let preferred = classes
            .iter()
            .find(|capability| {
                capability.class == objport_core::StorageClass::DeepColdArchive
                    && capability.convert_after_verify
            })
            .or_else(|| {
                classes
                    .iter()
                    .find(|capability| capability.class != objport_core::StorageClass::Standard)
            });
        let class = preferred
            .map(|capability| capability.class)
            .unwrap_or(objport_core::StorageClass::Standard);
        let capability = classes
            .iter()
            .find(|capability| capability.class == class)
            .copied()
            .unwrap_or(UploadClassCapability::standard());
        let modes = available_write_modes(capability);
        let mode = modes
            .first()
            .copied()
            .unwrap_or(WriteMode::StandardVerifiedThenConvert);
        Self {
            locale,
            target: request.target,
            classes,
            part_size_bytes: request.part_size_bytes,
            concurrency: request.concurrency,
            selection: request.initial_selection,
            picked_paths: Vec::new(),
            duplicate_policy: request.initial_duplicate_policy,
            class,
            mode,
            scan_error: None,
            error: None,
            scanning: false,
            scan_generation: 0,
            scan_task: None,
            sender: Some(sender),
        }
    }

    fn capability(&self) -> UploadClassCapability {
        self.classes
            .iter()
            .find(|capability| capability.class == self.class)
            .copied()
            .unwrap_or(UploadClassCapability::standard())
    }

    fn lifecycle(&self) -> Option<UploadLifecycle> {
        upload_lifecycle(self.class, self.mode, self.capability())
    }

    fn add_paths_and_scan(&mut self, mut paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths.drain(..) {
            if !self.picked_paths.contains(&path) {
                self.picked_paths.push(path);
            }
        }
        self.start_scan(self.picked_paths.clone(), cx);
    }

    fn rescan(&mut self, cx: &mut Context<Self>) {
        if !self.picked_paths.is_empty() {
            self.start_scan(self.picked_paths.clone(), cx);
        }
    }

    fn change_policy(&mut self, policy: DuplicatePolicy, cx: &mut Context<Self>) {
        self.duplicate_policy = policy;
        self.error = None;
        if !self.picked_paths.is_empty() {
            self.rescan(cx);
        } else {
            self.selection = None;
            cx.notify();
        }
    }

    fn start_scan(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        self.picked_paths = paths.clone();
        self.selection = None;
        self.error = None;
        let prefix = self.target.prefix.clone();
        let policy = self.duplicate_policy;
        self.scanning = true;
        self.scan_error = None;
        self.scan_generation = self.scan_generation.wrapping_add(1);
        let generation = self.scan_generation;
        let request = LocalScanRequest {
            paths,
            prefix,
            duplicate_policy: policy,
            include_hidden: false,
            max_files: 0,
        };
        let task = cx.background_spawn(async move { scan_local(&request) });
        let scan = cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if this.scan_generation != generation {
                    return;
                }
                this.scanning = false;
                match result {
                    Ok(selection) => {
                        this.selection = Some(selection);
                        this.scan_error = None;
                        this.error = None;
                    }
                    Err(error) => {
                        this.scan_error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        });
        self.scan_task = Some(scan);
        cx.notify();
    }

    fn choose(&mut self, files: bool, directories: bool, cx: &mut Context<Self>) {
        let prompt = if files {
            tr(self.locale, "upload.pickFiles")
        } else {
            tr(self.locale, "upload.pickFolder")
        };
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files,
            directories,
            multiple: true,
            prompt: Some(prompt.into()),
        });
        let view = cx.entity().clone();
        cx.spawn(async move |_weak, cx| {
            let Ok(answer) = receiver.await else {
                return;
            };
            let Ok(Some(paths)) = answer else {
                return;
            };
            let _ = view.update(cx, |this, cx| {
                this.add_paths_and_scan(paths, cx);
            });
        })
        .detach();
    }

    fn entries(&self) -> Vec<crate::jobs::UploadEntry> {
        self.selection
            .as_ref()
            .map(|selection| crate::ui::dialogs::state::upload_entries(&selection.files))
            .unwrap_or_default()
    }

    fn scanned(&self) -> Vec<ScannedFile> {
        self.selection
            .as_ref()
            .map(|selection| scanned_files(&selection.files))
            .unwrap_or_default()
    }
}

impl Render for UploadDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DialogColors::from_app(cx);
        let locale = self.locale;
        let files = self.scanned();
        let lifecycle = self.lifecycle();
        let estimate = upload_estimate_view(
            &files,
            self.part_size_bytes,
            lifecycle.unwrap_or(UploadLifecycle::Standard),
        );
        let part_problem = upload_part_problem(&files, self.part_size_bytes);

        let mut body = v_flex().gap_4();
        body = body.child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(14.0))
                                .font_semibold()
                                .child(tr(locale, "upload.pending")),
                        )
                        .child(note(
                            format!(
                                "{} | {} ({}) | {}",
                                self.target.connection_label,
                                self.target.bucket,
                                self.target.region,
                                if self.target.prefix.is_empty() {
                                    "/".to_owned()
                                } else {
                                    self.target.prefix.clone()
                                }
                            ),
                            colors,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("upload-add-files")
                                .child(button_text(tr(locale, "upload.addFiles")))
                                .disabled(self.scanning)
                                .on_click({
                                    let view = cx.entity().clone();
                                    move |_, _, cx| {
                                        view.update(cx, |this, cx| this.choose(true, false, cx));
                                    }
                                }),
                        )
                        .child(
                            Button::new("upload-add-folder")
                                .child(button_text(tr(locale, "upload.addFolder")))
                                .disabled(self.scanning)
                                .on_click({
                                    let view = cx.entity().clone();
                                    move |_, _, cx| {
                                        view.update(cx, |this, cx| this.choose(false, true, cx));
                                    }
                                }),
                        )
                        .child(
                            Button::new("upload-rescan")
                                .child(button_text(tr(locale, "upload.rescan")))
                                .disabled(self.scanning || self.picked_paths.is_empty())
                                .on_click({
                                    let view = cx.entity().clone();
                                    move |_, _, cx| {
                                        view.update(cx, |this, cx| this.rescan(cx));
                                    }
                                }),
                        ),
                ),
        );

        let selection_summary = self.selection.as_ref().map(|selection| {
            format!(
                "{} | {} | {}",
                fill(
                    tr(locale, "upload.selectionFiles"),
                    &[("count", format_count(selection.files.len() as u64))],
                ),
                fill(
                    tr(locale, "upload.duplicates"),
                    &[("count", selection.duplicates.len().to_string())],
                ),
                format_bytes(selection.total_bytes)
            )
        });
        if self.scanning {
            body = body.child(note(tr(locale, "upload.scanning").to_owned(), colors));
        } else if let Some(error) = &self.scan_error {
            body = body.child(warning(error.clone(), colors));
        } else if let Some(summary) = selection_summary {
            body = body.child(summary_row(
                tr(locale, "upload.selection").into(),
                summary.into(),
                colors,
            ));
        } else {
            body = body.child(section(
                tr(locale, "upload.selection").into(),
                v_flex()
                    .gap_2()
                    .child(note(tr(locale, "upload.noSelection").to_owned(), colors)),
                colors,
            ));
        }

        let mut list = v_flex().gap_1();
        if let Some(selection) = &self.selection {
            for file in selection.files.iter().take(200) {
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .text_size(px(12.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(file.key.as_str().to_owned()),
                        )
                        .child(
                            div()
                                .text_color(colors.muted)
                                .child(format_bytes(file.size_bytes)),
                        ),
                );
            }
            if selection.files.is_empty() {
                list = list.child(note(tr(locale, "upload.noFiles").to_owned(), colors));
            }
            if !selection.skipped.is_empty() {
                list = list.child(note(
                    fill(
                        tr(locale, "upload.skipped"),
                        &[("count", selection.skipped.len().to_string())],
                    ),
                    colors,
                ));
            }
            if !selection.duplicates.is_empty() {
                list = list.child(note(
                    fill(
                        tr(locale, "upload.duplicates"),
                        &[("count", selection.duplicates.len().to_string())],
                    ),
                    colors,
                ));
            }
        }
        body = body.child(section(
            tr(locale, "upload.files").into(),
            div()
                .id("upload-file-list")
                .max_h(px(180.0))
                .overflow_y_scroll()
                .child(list),
            colors,
        ));

        let class_cards = self
            .classes
            .iter()
            .map(|capability| {
                let class = capability.class;
                let title = class_label(locale, class).to_owned();
                let card = upload_class_card(class);
                let description = tr(locale, card.description_key).to_owned();
                let price = card.price_cny_per_gb_month.map(|price| {
                    fill(
                        tr(locale, "upload.classPrice"),
                        &[("price", price.to_owned())],
                    )
                });
                let class_id: SharedString = format!("upload-class-{}", class.as_str()).into();
                choice_card_with_value(
                    class_id,
                    title.into(),
                    Some(description.into()),
                    price.map(Into::into),
                    self.class == class,
                    false,
                    colors,
                    {
                        let view = cx.entity().clone();
                        move |_, _, cx| {
                            view.update(cx, |this, cx| {
                                this.class = class;
                                let modes = available_write_modes(this.capability());
                                this.mode = modes
                                    .first()
                                    .copied()
                                    .unwrap_or(WriteMode::StandardVerifiedThenConvert);
                                this.error = None;
                                cx.notify();
                            });
                        }
                    },
                )
            })
            .collect::<Vec<_>>();
        body = body.child(section(
            tr(locale, "upload.storageClass").into(),
            v_flex().gap_2().children(class_cards).child(note(
                tr(locale, "upload.classPriceCaveat").to_owned(),
                colors,
            )),
            colors,
        ));

        let capability = self.capability();
        if self.class != objport_core::StorageClass::Standard {
            let rows = WriteMode::ALL
                .iter()
                .map(|mode| {
                    let mode = *mode;
                    let enabled = capability.mode_supported(mode);
                    let (name, description) = match mode {
                        WriteMode::StandardVerifiedThenConvert => (
                            tr(locale, "upload.modeConvert"),
                            tr(locale, "upload.modeConvertDesc"),
                        ),
                        WriteMode::Direct => (
                            tr(locale, "upload.modeDirect"),
                            tr(locale, "upload.modeDirectDesc"),
                        ),
                        WriteMode::Lifecycle => (
                            tr(locale, "upload.modeLifecycle"),
                            tr(locale, "upload.modeLifecycleDesc"),
                        ),
                    };
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .when(!enabled, |this| this.opacity(0.55))
                        .child(
                            Radio::new(SharedString::from(format!(
                                "upload-mode-{}",
                                mode_label(mode)
                            )))
                            .checked(self.mode == mode)
                            .disabled(!enabled)
                            .on_click({
                                let view = cx.entity().clone();
                                move |_, _, cx| {
                                    view.update(cx, |this, cx| {
                                        this.mode = mode;
                                        cx.notify();
                                    });
                                }
                            }),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_size(px(13.0)).child(name))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(colors.muted)
                                        .child(description),
                                )
                                .when(!enabled, |this| {
                                    this.child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(colors.warning)
                                            .child(tr(locale, "upload.modeUnavailable")),
                                    )
                                }),
                        )
                })
                .collect::<Vec<_>>();
            body = body.child(section(
                tr(locale, "upload.writeMode").into(),
                v_flex().gap_2().children(rows),
                colors,
            ));
        }

        let policy_row = |policy: DuplicatePolicy| {
            Radio::new(SharedString::from(format!(
                "upload-policy-{}",
                policy_label(policy)
            )))
            .label(match policy {
                DuplicatePolicy::Skip => tr(locale, "upload.skipExisting"),
                DuplicatePolicy::Rename => tr(locale, "upload.renameExisting"),
            })
            .checked(self.duplicate_policy == policy)
            .on_click({
                let view = cx.entity().clone();
                move |_, _, cx| {
                    view.update(cx, |this, cx| this.change_policy(policy, cx));
                }
            })
        };
        body = body.child(section(
            tr(locale, "upload.sameName").into(),
            v_flex()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .gap_4()
                        .child(policy_row(DuplicatePolicy::Skip))
                        .child(policy_row(DuplicatePolicy::Rename)),
                )
                .child(note(
                    tr(locale, "upload.duplicateScopeNote").to_owned(),
                    colors,
                ))
                .child(note(
                    tr(locale, "upload.overwriteWarning").to_owned(),
                    colors,
                )),
            colors,
        ));

        body = body.child(warning(
            fill(
                tr(locale, "upload.verifyNote"),
                &[
                    ("part", format_bytes(self.part_size_bytes)),
                    ("concurrency", self.concurrency.to_string()),
                ],
            ),
            colors,
        ));

        let cost_value = match estimate.cost.paper_fee_cny {
            Some(fee) => format!(
                "{} | {}",
                format_count(estimate.cost.requests),
                format_cny(fee)
            ),
            None => fill(
                tr(locale, "upload.costUnrecorded"),
                &[("requests", format_count(estimate.cost.requests))],
            ),
        };
        let mut estimate_block = v_flex()
            .gap_1()
            .child(summary_row(
                tr(locale, "upload.objectsBytes").into(),
                format!(
                    "{} | {}",
                    format_count(estimate.object_count),
                    format_bytes(estimate.total_bytes)
                )
                .into(),
                colors,
            ))
            .child(summary_row(
                tr(locale, "upload.requests").into(),
                format_count(estimate.total_puts).into(),
                colors,
            ))
            .child(summary_row(
                tr(locale, "upload.heads").into(),
                fill(
                    tr(locale, "upload.headsCount"),
                    &[("count", format_count(estimate.verification_heads))],
                )
                .into(),
                colors,
            ))
            .child(summary_row(
                tr(locale, "upload.estimate").into(),
                match estimate.cost.basis {
                    UploadCostBasis::StandardUpload => {
                        tr(locale, "upload.estimateStandard").to_owned()
                    }
                    UploadCostBasis::StandardThenConvert => {
                        tr(locale, "upload.estimateStandardThenConvert").to_owned()
                    }
                    UploadCostBasis::DirectDeepColdArchive => fill(
                        tr(locale, "upload.estimateDirectDeepCold"),
                        &[(
                            "class",
                            class_label(locale, objport_core::StorageClass::DeepColdArchive)
                                .to_owned(),
                        )],
                    ),
                    UploadCostBasis::DirectClassRateUnrecorded => {
                        tr(locale, "upload.estimateDirectUnrecorded").to_owned()
                    }
                    UploadCostBasis::BucketLifecycle => {
                        tr(locale, "upload.estimateLifecycle").to_owned()
                    }
                }
                .into(),
                colors,
            ))
            .child(summary_row(
                tr(locale, "upload.paperFee").into(),
                cost_value.into(),
                colors,
            ))
            .child(summary_row(
                tr(locale, "upload.archiveEligible").into(),
                format!(
                    "{} | {}",
                    format_count(estimate.eligible_archive_objects),
                    fill(
                        tr(locale, "upload.oversized"),
                        &[("count", format_count(estimate.oversized_archive_objects))],
                    )
                )
                .into(),
                colors,
            ))
            .child(note(
                tr(locale, "upload.estimateExcludes").to_owned(),
                colors,
            ));
        if let Some(problem) = &part_problem {
            estimate_block = estimate_block.child(warning(
                fill(
                    tr(locale, "upload.partLimit"),
                    &[
                        ("parts", format_count(problem.parts)),
                        ("key", problem.key.clone()),
                    ],
                ),
                colors,
            ));
        }
        body = body.child(section(
            tr(locale, "upload.estimateTitle").into(),
            estimate_block,
            colors,
        ));
        if let Some(key) = self.error {
            body = body.child(crate::ui::dialogs::common::error_banner(
                tr(locale, key).to_owned(),
                colors,
            ));
        }

        // The action row lives in the dialog footer (see `DialogEntity`), so it
        // stays visible while the body above scrolls in a short window.
        body
    }
}

fn mode_label(mode: WriteMode) -> &'static str {
    match mode {
        WriteMode::StandardVerifiedThenConvert => "convert",
        WriteMode::Direct => "direct",
        WriteMode::Lifecycle => "lifecycle",
    }
}

fn policy_label(policy: DuplicatePolicy) -> &'static str {
    match policy {
        DuplicatePolicy::Skip => "skip",
        DuplicatePolicy::Rename => "rename",
    }
}

impl super::common::DialogEntity for UploadDialog {
    fn has_pinned_footer(&self) -> bool {
        true
    }

    fn footer(&self, view: Entity<Self>, _cx: &App) -> Option<AnyElement> {
        let locale = self.locale;
        let can_submit = !self.scanning
            && upload_can_submit(
                self.selection.as_ref(),
                self.lifecycle(),
                self.part_size_bytes,
            );
        Some(
            action_row(
                locale,
                "upload",
                "upload.start",
                can_submit,
                false,
                Vec::new(),
                {
                    let view = view.clone();
                    move |_, window, cx| {
                        view.update(cx, |this, cx| this.cancel(cx));
                        window.close_dialog(cx);
                    }
                },
                {
                    let view = view.clone();
                    move |_, window, cx| {
                        let submitted = view.update(cx, |this, cx| this.submit(cx));
                        if submitted {
                            window.close_dialog(cx);
                        }
                    }
                },
            )
            .into_any_element(),
        )
    }

    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        if self.scanning {
            self.error = Some("upload.scanning");
            cx.notify();
            return false;
        }
        let lifecycle = match self.lifecycle() {
            Some(lifecycle) => lifecycle,
            None => {
                self.error = Some("upload.modeUnavailable");
                cx.notify();
                return false;
            }
        };
        if !upload_can_submit(
            self.selection.as_ref(),
            Some(lifecycle),
            self.part_size_bytes,
        ) {
            self.error = Some(if self.selection.is_none() {
                "upload.noSelection"
            } else {
                "upload.startBlocked"
            });
            cx.notify();
            return false;
        }
        let start = UploadDialogStart {
            entries: self.entries(),
            lifecycle,
            duplicate_policy: self.duplicate_policy,
            total_bytes: self
                .selection
                .as_ref()
                .map(|selection| selection.total_bytes)
                .unwrap_or(0),
        };
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(UploadDialogOutcome::Start(start));
        }
        cx.notify();
        true
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(UploadDialogOutcome::Cancelled);
        }
        cx.notify();
    }
}

// The shell's `window.md` seam names these states under the upload module.
pub use crate::ui::dialogs::compat::{
    UploadChoiceRow, UploadDialogEvent, UploadDialogState, UploadGroupRow,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialogs::state::{
        available_write_modes, upload_lifecycle, UploadClassCapability,
    };

    #[test]
    fn standard_class_has_no_write_mode_choices() {
        let capability = UploadClassCapability::standard();
        assert!(available_write_modes(capability).is_empty());
        assert_eq!(
            upload_lifecycle(
                objport_core::StorageClass::Standard,
                WriteMode::StandardVerifiedThenConvert,
                capability
            ),
            Some(UploadLifecycle::Standard)
        );
    }

    #[test]
    fn mode_labels_are_stable_keys() {
        for mode in WriteMode::ALL {
            assert!(!mode_label(mode).is_empty());
        }
        assert_eq!(policy_label(DuplicatePolicy::Skip), "skip");
        assert_eq!(policy_label(DuplicatePolicy::Rename), "rename");
    }

    #[test]
    fn estimate_labels_use_user_facing_request_and_class_names() {
        for key in [
            "upload.requests",
            "upload.heads",
            "upload.headsCount",
            "upload.estimateDirectDeepCold",
            "upload.estimateDirectUnrecorded",
            "upload.costUnrecorded",
            "upload.estimateExcludes",
        ] {
            for locale in [Locale::En, Locale::Zh] {
                let text = tr(locale, key);
                for developer_wording in ["PUT", "HEAD", "DeepColdArchive"] {
                    assert!(
                        !text.contains(developer_wording),
                        "{key} for {locale:?} contains {developer_wording}"
                    );
                }
            }
        }

        let template = tr(Locale::En, "upload.estimateDirectDeepCold");
        assert!(template.contains("{class}"));
        let class = class_label(Locale::En, objport_core::StorageClass::DeepColdArchive);
        let rendered = fill(template, &[("class", class.to_owned())]);
        assert!(rendered.contains(class));
        assert!(!rendered.contains("DeepColdArchive"));
    }

    #[test]
    fn duplicate_policy_copy_scopes_the_policy_and_never_overwrites() {
        for locale in [Locale::En, Locale::Zh] {
            assert!(!tr(locale, "upload.duplicateScopeNote").is_empty());
            assert!(!tr(locale, "upload.overwriteWarning").is_empty());
        }
        let english_scope = tr(Locale::En, "upload.duplicateScopeNote").to_ascii_lowercase();
        assert!(english_scope.contains("this selection"));
        let english_warning = tr(Locale::En, "upload.overwriteWarning").to_ascii_lowercase();
        assert!(english_warning.contains("skipped"));
        assert!(english_warning.contains("never"));
        let chinese_scope = tr(Locale::Zh, "upload.duplicateScopeNote");
        assert!(chinese_scope.contains("本次选择"));
        let chinese_warning = tr(Locale::Zh, "upload.overwriteWarning");
        assert!(chinese_warning.contains("跳过"));
        assert!(chinese_warning.contains("绝不会"));
    }
}
