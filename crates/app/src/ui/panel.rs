// SPDX-License-Identifier: Apache-2.0
//! Collapsible transfers and logs panel.

use gpui::{div, prelude::*, px, SharedString, Window};
use gpui_component::{button::Button, checkbox::Checkbox, h_flex, v_flex, Disableable};

use crate::ui::shell::{JobRowPhase, ObjPortApp, PanelTab, ToastLevel};
use crate::ui::strings::bytes;
use crate::ui::theme::{hairline, ShellColors, RADIUS_SMALL};
use crate::ui::widgets::{panel_tab, progress_bar};
use crate::{tr, Locale};

impl ObjPortApp {
    pub(crate) fn render_panel(
        &mut self,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let colors = self.colors(cx);
        let locale = self.locale;
        let transfers = self.job_rows_for_panel();
        let transfer_count = transfers
            .iter()
            .filter(|row| {
                !matches!(
                    row.phase,
                    JobRowPhase::Completed
                        | JobRowPhase::Skipped
                        | JobRowPhase::SkippedRemoteExisting
                )
            })
            .count();
        let open = self.panel.open;
        let tab = self.panel.tab;
        let logs = self.logs.clone();
        let paused = self.panel.paused;
        let weak = cx.entity().downgrade();

        v_flex()
            .id("bottom-panel")
            .w_full()
            .flex_none()
            .bg(colors.panel)
            .border_t(hairline())
            .border_color(colors.border)
            .child(
                h_flex()
                    .h(px(34.0))
                    .px(px(10.0))
                    .gap(px(4.0))
                    .items_center()
                    .child(
                        div()
                            .id("panel-tab-transfers")
                            .cursor_pointer()
                            .child(panel_tab(
                                format!("{} ({transfer_count})", tr(locale, "panel.transfers")),
                                open && tab == PanelTab::Transfers,
                                colors,
                            ))
                            .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                                this.panel.open = true;
                                this.panel.tab = PanelTab::Transfers;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("panel-tab-logs")
                            .cursor_pointer()
                            .child(panel_tab(
                                tr(locale, "panel.logs"),
                                open && tab == PanelTab::Logs,
                                colors,
                            ))
                            .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                                this.panel.open = true;
                                this.panel.tab = PanelTab::Logs;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("panel-pause")
                            .h(px(26.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .rounded(px(RADIUS_SMALL))
                            .text_size(px(12.0))
                            .text_color(colors.text)
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.crumb_hover))
                            .child(if paused {
                                tr(locale, "panel.resumeAll")
                            } else {
                                tr(locale, "panel.pauseAll")
                            })
                            .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                                if this.panel.paused {
                                    this.resume_all(cx);
                                } else {
                                    this.pause_all(cx);
                                }
                            })),
                    )
                    .child(
                        div()
                            .id("panel-retry")
                            .h(px(26.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .rounded(px(RADIUS_SMALL))
                            .text_size(px(12.0))
                            .text_color(colors.text)
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.crumb_hover))
                            .child(tr(locale, "objects.retry"))
                            .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                                this.jobs_retry_failed(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("panel-clear")
                            .h(px(26.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .rounded(px(RADIUS_SMALL))
                            .text_size(px(12.0))
                            .text_color(colors.text)
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.crumb_hover))
                            .child(tr(locale, "panel.clearCompleted"))
                            .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                                this.clear_completed(cx);
                            })),
                    )
                    .child(
                        div()
                            .id("panel-toggle")
                            .size(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(RADIUS_SMALL))
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.crumb_hover))
                            .child(
                                gpui::svg()
                                    .path(if open {
                                        "icons/close.svg"
                                    } else {
                                        "icons/panel-bottom.svg"
                                    })
                                    .flex_none()
                                    .size(px(13.0))
                                    .text_color(colors.text),
                            )
                            .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                                this.panel.open = !this.panel.open;
                                cx.notify();
                            })),
                    ),
            )
            .when(open, |this| {
                this.child(
                    v_flex()
                        .h(px(180.0))
                        .min_h_0()
                        .border_t(hairline())
                        .border_color(colors.border)
                        .when(tab == PanelTab::Transfers, |this| {
                            this.child(self.render_skip_review(colors, locale, cx))
                                .child(self.render_transfer_table(transfers, colors, locale, weak))
                        })
                        .when(tab == PanelTab::Logs, |this| {
                            this.child(render_log_view(logs, colors))
                        }),
                )
            })
    }

    /// Transient pending review for uploads skipped because the remote key
    /// already exists. Only "Confirm Skip" is offered: there is no overwrite.
    /// Confirming removes the review row; it never changes queue statistics.
    fn render_skip_review(
        &mut self,
        colors: ShellColors,
        locale: Locale,
        cx: &mut gpui::Context<ObjPortApp>,
    ) -> impl IntoElement {
        let reviews = self.skip_reviews.rows().to_vec();
        let mut section = v_flex()
            .id("skip-review")
            .flex_none()
            .max_h(px(92.0))
            .overflow_y_scroll()
            .border_b(hairline())
            .border_color(colors.border)
            .px(px(12.0))
            .py(px(4.0))
            .gap(px(2.0));
        if self.skip_reviews.is_empty() {
            return section;
        }
        section = section.child(
            h_flex()
                .gap(px(8.0))
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .text_size(px(11.0))
                        .text_color(colors.muted)
                        .child(format!(
                            "{} · {}",
                            crate::ui::dialogs::state::fill(
                                tr(locale, "panel.pendingSkipReview"),
                                &[("count", self.skip_reviews.len().to_string())],
                            ),
                            tr(locale, "panel.skipReviewIntro"),
                        )),
                )
                .child(
                    Button::new("skip-review-select-all")
                        .label(tr(locale, "panel.skipReviewSelectAll"))
                        .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                            this.skip_reviews.select_all();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("skip-review-confirm-selected")
                        .label(tr(locale, "panel.skipReviewConfirmSelected"))
                        .disabled(!self.skip_reviews.has_selection())
                        .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                            this.skip_reviews.confirm_selected();
                            cx.notify();
                        })),
                ),
        );
        for review in reviews {
            let slot = review.slot;
            let job = review.job;
            let selected = self.skip_reviews.is_selected((slot, job));
            let remote_size = review
                .remote
                .size
                .map(bytes)
                .unwrap_or_else(|| unknown(locale).to_owned());
            let remote_class = review
                .remote
                .storage_class
                .map(|class| crate::ui::dialogs::common::class_label(locale, class).to_owned())
                .unwrap_or_else(|| unknown(locale).to_owned());
            let remote_modified = review
                .remote
                .last_modified
                .clone()
                .unwrap_or_else(|| unknown(locale).to_owned());
            let local_path = review
                .local_path
                .clone()
                .unwrap_or_else(|| unknown(locale).to_owned());
            let key = review.key.clone();
            section = section.child(
                v_flex()
                    .id(SharedString::from(format!("skip-review-row-{slot}-{}", job.0)))
                    .gap(px(1.0))
                    .text_size(px(11.0))
                    .child(
                        h_flex()
                            .gap(px(8.0))
                            .items_center()
                            .child(
                                Checkbox::new("skip-review-select")
                                    .checked(selected)
                                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                        this.skip_reviews.set_selected((slot, job), *checked);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(colors.text)
                                    .child(format!("{}: {key}", tr(locale, "panel.skipReviewKey"))),
                            )
                            .child(
                                Button::new("skip-review-confirm")
                                .label(tr(locale, "panel.skipReviewConfirm"))
                                .on_click(cx.listener(move |this: &mut ObjPortApp, _, _, cx| {
                                    this.confirm_skip_review(slot, job);
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(
                        div()
                            .text_color(colors.muted)
                            .child(format!(
                                "{}: {local_path} · {}: {} · {}: {remote_size} · {}: {remote_class} · {}: {remote_modified}",
                                tr(locale, "panel.skipReviewLocalPath"),
                                tr(locale, "panel.skipReviewLocalSize"),
                                bytes(review.local_size),
                                tr(locale, "panel.skipReviewRemoteSize"),
                                tr(locale, "panel.skipReviewClass"),
                                tr(locale, "panel.skipReviewLastModified"),
                            )),
                    ),
            );
        }
        section
    }

    fn render_transfer_table(
        &mut self,
        transfers: Vec<crate::ui::shell::JobRow>,
        colors: ShellColors,
        locale: Locale,
        weak: gpui::WeakEntity<ObjPortApp>,
    ) -> impl IntoElement {
        v_flex()
            .id("transfer-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .children(
                self.upload_batch_skips
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(index, batch)| {
                        div()
                            .px(px(12.0))
                            .py(px(4.0))
                            .text_size(px(11.0))
                            .text_color(colors.text)
                            .child(crate::ui::dialogs::state::fill(
                                tr(locale, "panel.uploadBatchRemoteSkips"),
                                &[
                                    ("batch", (index + 1).to_string()),
                                    ("skipped", batch.skipped.to_string()),
                                    ("total", batch.total.to_string()),
                                ],
                            ))
                    }),
            )
            .child(
                h_flex()
                    .h(px(24.0))
                    .px(px(12.0))
                    .gap(px(12.0))
                    .border_b(hairline())
                    .border_color(colors.border)
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(160.0))
                            .child(tr(locale, "panel.name")),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .flex_none()
                            .child(tr(locale, "objects.size")),
                    )
                    .child(
                        div()
                            .w(px(160.0))
                            .flex_none()
                            .child(tr(locale, "panel.progress")),
                    )
                    .child(
                        div()
                            .w(px(220.0))
                            .flex_none()
                            .child(tr(locale, "panel.status")),
                    ),
            )
            .when(transfers.is_empty(), |this| {
                this.child(
                    div()
                        .p(px(14.0))
                        .text_size(px(12.0))
                        .text_color(colors.muted)
                        .child(tr(locale, "panel.emptyTransfers")),
                )
            })
            .children(transfers.into_iter().enumerate().map(|(index, row)| {
                let terminal = matches!(
                    row.phase,
                    crate::ui::shell::JobRowPhase::Completed
                        | crate::ui::shell::JobRowPhase::Skipped
                        | crate::ui::shell::JobRowPhase::Failed
                        | crate::ui::shell::JobRowPhase::Conflict
                        | crate::ui::shell::JobRowPhase::Attention
                );
                let fraction = if row.size_bytes == 0 {
                    if terminal {
                        1.0
                    } else {
                        0.0
                    }
                } else {
                    row.done_bytes as f32 / row.size_bytes as f32
                };
                let (label, color) = job_phase_display(
                    row.phase,
                    &row.message,
                    row.failure_reason,
                    &row.kind,
                    locale,
                    colors,
                );
                let bar_color = if matches!(
                    row.phase,
                    crate::ui::shell::JobRowPhase::Failed
                        | crate::ui::shell::JobRowPhase::Conflict
                        | crate::ui::shell::JobRowPhase::Attention
                ) {
                    colors.error
                } else {
                    colors.accent
                };
                let _ = &weak;
                h_flex()
                    .id(("transfer-row", index))
                    .min_h(px(32.0))
                    .px(px(12.0))
                    .py(px(2.0))
                    .gap(px(12.0))
                    .items_center()
                    .border_t(hairline())
                    .border_color(colors.row_border)
                    .text_size(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(160.0))
                            .min_w_0()
                            .truncate()
                            .child(row.name.clone()),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .flex_none()
                            .text_color(colors.muted)
                            .child(bytes(row.size_bytes)),
                    )
                    .child(div().w(px(160.0)).flex_none().child(progress_bar(
                        fraction,
                        bar_color,
                        colors.track,
                    )))
                    .child(
                        div()
                            .w(px(220.0))
                            .flex_none()
                            .min_w_0()
                            .truncate()
                            .text_color(color)
                            .child(label),
                    )
            }))
    }
}

fn render_log_view(
    logs: std::collections::VecDeque<crate::ui::shell::LogLine>,
    colors: ShellColors,
) -> impl IntoElement {
    let font = gpui::font("Menlo");
    div()
        .id("log-view")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px(px(12.0))
        .py(px(6.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .text_size(px(12.0))
        .font(font)
        .text_color(colors.text)
        .when(logs.is_empty(), |this| {
            this.child(div().text_color(colors.muted).child("—"))
        })
        .children(logs.into_iter().rev().take(120).map(|line| {
            let color = match line.level {
                ToastLevel::Error => colors.error,
                ToastLevel::Warning => colors.warn,
                ToastLevel::Success => colors.ok,
                ToastLevel::Info => colors.text,
            };
            div()
                .w_full()
                .min_w_0()
                // Wrap instead of truncating: a long key and its safe
                // diagnostic must remain readable inside the scroll pane.
                // GPUI breaks an unseparated token when it exceeds the line.
                .whitespace_normal()
                .text_color(color)
                .child(log_line_display(&line))
        }))
}

fn log_line_display(line: &crate::ui::shell::LogLine) -> String {
    match &line.time {
        Some(time) => format!("{time}  {}", line.text),
        None => line.text.clone(),
    }
}

fn unknown(locale: Locale) -> &'static str {
    tr(locale, "panel.skipReviewUnknown")
}

fn job_phase_display(
    phase: crate::ui::shell::JobRowPhase,
    message: &str,
    failure_reason: Option<crate::jobs::UploadFailureReason>,
    kind: &crate::jobs::JobKind,
    locale: Locale,
    colors: ShellColors,
) -> (String, gpui::Hsla) {
    use crate::ui::shell::JobRowPhase as Phase;
    let label = match phase {
        Phase::Queued => tr(locale, "panel.jobQueued"),
        Phase::Preparing => tr(locale, "panel.jobPreparing"),
        Phase::Uploading => tr(locale, "panel.jobUploading"),
        Phase::Verifying => tr(locale, "panel.jobVerifying"),
        Phase::Converting => tr(locale, "panel.jobConverting"),
        Phase::Downloading => tr(locale, "panel.jobDownloading"),
        Phase::Writing => tr(locale, "panel.jobDownloading"),
        Phase::Paused => tr(locale, "panel.jobPaused"),
        Phase::Completed => tr(locale, "panel.jobCompleted"),
        Phase::Skipped => tr(locale, "panel.jobSkipped"),
        Phase::SkippedRemoteExisting => tr(locale, "panel.jobSkippedRemoteExisting"),
        Phase::Failed => tr(locale, "panel.jobFailed"),
        Phase::Conflict => tr(locale, "panel.jobConflict"),
        Phase::Attention => tr(locale, "panel.jobAttention"),
    };
    let color = match phase {
        Phase::Failed | Phase::Conflict | Phase::Attention => colors.error,
        Phase::Completed => colors.ok,
        Phase::Paused => colors.warn,
        _ => colors.text,
    };
    let _ = kind;
    if let (Phase::Failed, Some(reason)) = (phase, failure_reason) {
        // The spec puts the short reason first on a failed upload row. The
        // full key and provider diagnostic are in the Logs tab, not here.
        return (
            format!("{} · {label}", failure_reason_label(locale, reason)),
            color,
        );
    }
    if message.is_empty() {
        (label.to_owned(), color)
    } else {
        (format!("{label} · {message}"), color)
    }
}

/// Short localized reason for a failed upload row. The full key and safe
/// provider diagnostic live in the Logs tab; the status cell never repeats the
/// key that the name column already shows.
fn failure_reason_label(locale: Locale, reason: crate::jobs::UploadFailureReason) -> &'static str {
    use crate::jobs::UploadFailureReason as Reason;
    match reason {
        Reason::Timeout => tr(locale, "panel.uploadFailureTimeout"),
        Reason::TimeoutUncertain => tr(locale, "panel.uploadFailureTimeoutUncertain"),
        Reason::Network => tr(locale, "panel.uploadFailureNetwork"),
        Reason::Permission => tr(locale, "panel.uploadFailurePermission"),
        Reason::Other => tr(locale, "panel.uploadFailureOther"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobKind, UploadFailureReason};
    use crate::ui::shell::JobRowPhase;

    fn status(reason: UploadFailureReason, locale: Locale) -> String {
        job_phase_display(
            JobRowPhase::Failed,
            "photos/2024/scan-0001.raw failed somewhere",
            Some(reason),
            &JobKind::Upload,
            locale,
            ShellColors::light(),
        )
        .0
    }

    #[test]
    fn failed_upload_status_starts_with_short_localized_reason_and_omits_key() {
        for (reason, english, chinese) in [
            (UploadFailureReason::Timeout, "Upload timed out", "上传超时"),
            (
                UploadFailureReason::TimeoutUncertain,
                "Upload timed out; result unconfirmed",
                "上传超时，结果未确认",
            ),
            (
                UploadFailureReason::Network,
                "Network or service error",
                "网络或服务错误",
            ),
            (
                UploadFailureReason::Permission,
                "Permission denied",
                "权限不足",
            ),
            (
                UploadFailureReason::Other,
                "Upload failed; see log",
                "上传失败，请查看日志",
            ),
        ] {
            let english_status = status(reason, Locale::En);
            assert!(
                english_status.starts_with(english),
                "English status must start with the reason: {english_status}"
            );
            assert!(english_status.ends_with("Failed"), "{english_status}");
            assert!(
                !english_status.contains("photos/2024/scan-0001.raw"),
                "the row name already shows the key: {english_status}"
            );

            let chinese_status = status(reason, Locale::Zh);
            assert!(
                chinese_status.starts_with(chinese),
                "Chinese status must start with the reason: {chinese_status}"
            );
            assert!(chinese_status.ends_with("失败"), "{chinese_status}");
            assert!(
                !chinese_status.contains("photos/2024/scan-0001.raw"),
                "the row name already shows the key: {chinese_status}"
            );
        }
    }

    #[test]
    fn failed_row_without_a_typed_reason_keeps_the_existing_phase_wording() {
        let (status, _) = job_phase_display(
            JobRowPhase::Failed,
            "The durable manifest could not be read",
            None,
            &JobKind::Upload,
            Locale::En,
            ShellColors::light(),
        );
        assert_eq!(status, "Failed · The durable manifest could not be read");
    }

    #[test]
    fn log_entry_display_keeps_a_long_unbroken_key_and_safe_diagnostic() {
        let key = format!(
            "photos/2024/{}raw",
            "very-long-unbroken-segment-".repeat(18)
        );
        let text = format!("Upload failed for {key}: storage error: HTTP 403, code=AccessDenied");
        let line = crate::ui::shell::LogLine {
            time: Some("12:34:56".into()),
            level: ToastLevel::Error,
            text,
        };
        let shown = log_line_display(&line);
        assert!(shown.contains(&key), "{shown}");
        assert!(shown.contains("HTTP 403"), "{shown}");
        assert!(shown.contains("code=AccessDenied"), "{shown}");
        assert!(shown.len() > 500, "{shown}");
    }
}
