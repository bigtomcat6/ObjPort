// SPDX-License-Identifier: Apache-2.0
//! Jobs-queue wiring for the shell.
//!
//! The shell never writes to storage directly for transferable actions. It
//! asks the typed [`crate::jobs`] planner for a plan, freezes the queue
//! target/prefix, confirms it, then submits to the queue. The queue owns live
//! counts, retry/pause and sanitized logs.

use std::sync::Arc;

use gpui::{Context, Window};

use crate::jobs::{
    BrowseCapabilities, DuplicatePolicy, JobEvent, JobLog, JobPhase, JobQueue, JobQueueOptions,
    JobScope, LogLevel, UploadBatch,
};
use crate::tr;
use crate::ui::dialogs::state::{upload_capabilities_from_browse, UploadClassCapability};
use crate::ui::dialogs::{
    open_change_class_dialog, open_download_dialog, open_upload_dialog, ChangeClassDialogOutcome,
    ChangeClassDialogRequest, DownloadDialogOutcome, DownloadDialogRequest, UploadDialogOutcome,
    UploadDialogRequest, UploadTarget,
};
use crate::ui::shell::{
    JobRow, JobRowPhase, ObjPortApp, PendingModal, ToastLevel, UploadBatchSkips,
};

impl ObjPortApp {
    /// The queue for the active bucket, created on demand. A queue is
    /// target-frozen; crossing to another bucket requires a new queue, which
    /// is why the queue slot remembers the bucket and prefix.
    pub(crate) fn ensure_job_queue(&mut self, cx: &mut Context<Self>) -> Option<Arc<JobQueue>> {
        if self.profile_updating {
            return None;
        }
        let bucket = self.active_bucket()?.clone();
        let prefix = self
            .browser
            .active_folder()
            .map(|folder| folder.prefix().to_owned())
            .unwrap_or_default();
        if let Some(slot) = self
            .job_queues
            .iter_mut()
            .find(|slot| slot.bucket == bucket && slot.queue.accepts_work())
        {
            if slot.prefix != prefix {
                slot.queue.change_scope_prefix(&prefix).ok()?;
                slot.prefix = prefix;
            }
            return Some(slot.queue.clone());
        }
        let storage = self.browse_for(&bucket)?;
        let target = storage.target().clone();
        let scope = JobScope::new(target.clone(), &prefix).ok()?;
        let preferences = *self.connections.preferences();
        let engine_storage: Arc<dyn objport_core::Storage> = storage.clone();
        let manifest_path = self.settings_path.with_file_name("manifest.sqlite");
        let engine = match objport_core::Engine::open(
            engine_storage,
            manifest_path,
            objport_core::EngineConfig {
                part_size: preferences.part_size_bytes,
                max_concurrent_uploads: preferences.concurrency as usize,
                ..Default::default()
            },
        ) {
            Ok(engine) => Some(Arc::new(engine)),
            Err(error) => {
                self.set_toast(ToastLevel::Error, error.to_string());
                None
            }
        };
        let options = JobQueueOptions {
            storage,
            engine,
            scope,
            capabilities: BrowseCapabilities::from_oss(&crate::provider::oss_browse_capabilities()),
            max_parallel: preferences.concurrency as usize,
            log_capacity: 500,
            log_path: None,
        };
        match JobQueue::start(options) {
            Ok(queue) => {
                let queue = Arc::new(queue);
                if self.panel.paused {
                    queue.pause_all();
                }
                self.start_job_events(&queue, self.job_queues.len(), cx);
                self.job_queues.push(crate::ui::shell::QueueSlot {
                    bucket,
                    prefix,
                    queue: queue.clone(),
                    speed_bps: 0,
                });
                Some(queue)
            }
            Err(error) => {
                self.set_toast(ToastLevel::Error, error.to_string());
                None
            }
        }
    }

    fn start_job_events(&mut self, queue: &JobQueue, slot: usize, cx: &mut Context<Self>) {
        let receiver = queue.events();
        let task = cx.spawn(async move |weak: gpui::WeakEntity<Self>, cx| {
            while let Ok(event) = receiver.recv().await {
                let updated = weak.upgrade();
                let Some(weak) = updated else {
                    break;
                };
                if weak
                    .update(cx, |this, cx| {
                        this.apply_job_event(slot, event);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.tasks.push(task);
    }

    fn apply_job_event(&mut self, slot: usize, event: JobEvent) {
        match event {
            JobEvent::JobAdded(snapshot) | JobEvent::JobUpdated(snapshot) => {
                self.replace_job_row(slot, snapshot);
            }
            JobEvent::JobFinished(snapshot) => {
                if snapshot.phase == JobPhase::SkippedRemoteExisting {
                    for batch in &mut self.upload_batch_skips {
                        batch.record_skip(slot, snapshot.id);
                    }
                }
                self.replace_job_row(slot, snapshot);
            }
            JobEvent::JobRemoved(id) => {
                self.job_rows.retain(|row| row.id != (slot, id.0));
            }
            JobEvent::RemoteExistingReview(review) => {
                // Transient only; `push` dedupes by (slot, job) so a repeated
                // event for the same skipped job cannot duplicate the row.
                self.skip_reviews.push(crate::ui::shell::SkipReviewRow {
                    slot,
                    job: review.job,
                    key: review.key,
                    local_path: review.local_path,
                    local_size: review.local_size,
                    remote: review.remote,
                });
            }
            JobEvent::QueueChanged(snapshot) => {
                self.job_queues[slot].speed_bps = snapshot.speed_bps
            }
            JobEvent::PausedChanged(_) => {}
            JobEvent::Log(log) => self.push_job_log(log),
            JobEvent::Message(text) => {
                self.push_log(None, ToastLevel::Info, text.clone());
            }
        }
    }

    fn replace_job_row(&mut self, slot: usize, snapshot: crate::jobs::JobSnapshot) {
        let view = JobRow {
            id: (slot, snapshot.id.0),
            name: snapshot.label.clone(),
            size_bytes: snapshot.bytes_total,
            done_bytes: snapshot.bytes_done,
            phase: job_phase(snapshot.phase),
            message: snapshot.message.clone(),
            failure_reason: snapshot.failure_reason,
            speed_bps: Some(snapshot.speed_bps),
            kind: snapshot.kind,
        };
        self.job_rows.retain(|row| row.id != view.id);
        self.job_rows.push(view);
        self.job_rows.sort_by_key(|row| row.id);
        if !self.transfers.is_empty() {
            self.job_rows.retain(|row| row.id.0 != usize::MAX);
            self.transfers.clear();
        }
    }

    fn push_job_log(&mut self, log: JobLog) {
        let level = match log.level {
            LogLevel::Info => ToastLevel::Info,
            LogLevel::Warning => ToastLevel::Warning,
            LogLevel::Error => ToastLevel::Error,
        };
        let timestamp = time_from_millis(log.at_unix_millis);
        let text = job_log_text(&log);
        self.push_log(Some(timestamp), level, text);
    }

    pub(crate) fn job_rows_for_panel(&self) -> Vec<JobRow> {
        self.job_rows.clone()
    }

    // ------------------------------------------------------------------
    // Upload
    // ------------------------------------------------------------------

    pub(crate) fn request_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bucket) = self.active_bucket().cloned() else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noSelection"),
            );
            return;
        };
        let Some(connection) = self
            .connections
            .connections()
            .iter()
            .find(|connection| connection.id.as_str() == bucket.connection().as_str())
            .cloned()
        else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noWorkspace"),
            );
            return;
        };
        let target = UploadTarget {
            connection_label: connection.label.clone(),
            bucket: bucket.name().to_owned(),
            region: bucket.region().to_owned(),
            prefix: self
                .browser
                .active_folder()
                .map(|folder| folder.prefix().trim_end_matches('/').to_owned())
                .unwrap_or_default(),
        };
        let capabilities =
            BrowseCapabilities::from_oss(&crate::provider::oss_browse_capabilities());
        let classes: Vec<UploadClassCapability> = upload_capabilities_from_browse(&capabilities);
        let preferences = *self.connections.preferences();
        let locale = self.locale;
        let queue = self.ensure_job_queue(cx).map(|queue| {
            let scope = queue.scope_stamp();
            (queue, scope)
        });
        let receiver = open_upload_dialog(
            window,
            cx,
            locale,
            UploadDialogRequest {
                target,
                classes,
                part_size_bytes: preferences.part_size_bytes,
                concurrency: preferences.concurrency,
                initial_selection: self.pending_upload_selection.take(),
                initial_duplicate_policy: DuplicatePolicy::Rename,
            },
        );
        self.tasks.push(cx.spawn_in(window, async move |weak, cx| {
            if let Ok(outcome) = receiver.recv().await {
                let _ = weak.update_in(cx, |this, _window, cx| {
                    match outcome {
                        UploadDialogOutcome::Start(start) => {
                            this.start_upload(start, queue);
                        }
                        UploadDialogOutcome::Cancelled => {}
                    }
                    cx.notify();
                });
            }
        }));
    }

    fn start_upload(
        &mut self,
        start: crate::ui::dialogs::UploadDialogStart,
        queue: Option<(Arc<JobQueue>, crate::jobs::ScopeStamp)>,
    ) {
        let Some((queue, scope)) = queue else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noBackend"),
            );
            return;
        };
        let batch = UploadBatch {
            scope,
            lifecycle: start.lifecycle,
            entries: start.entries,
        };
        match queue.enqueue_upload(batch) {
            Ok(submission) => {
                if !submission.job_ids.is_empty() {
                    if let Some(slot) = self
                        .job_queues
                        .iter()
                        .position(|slot| Arc::ptr_eq(&slot.queue, &queue))
                    {
                        self.upload_batch_skips
                            .push(UploadBatchSkips::new(slot, &submission.job_ids));
                    }
                }
                self.set_toast(
                    ToastLevel::Info,
                    format!(
                        "{} {}",
                        tr(self.locale, "action.uploadStarted"),
                        submission.job_ids.len()
                    ),
                );
                if !submission.rejected.is_empty() {
                    self.set_toast(
                        ToastLevel::Warning,
                        format!(
                            "{} {}",
                            tr(self.locale, "panel.failed"),
                            submission.rejected.len()
                        ),
                    );
                }
            }
            Err(error) => self.set_toast(ToastLevel::Error, error.to_string()),
        }
    }

    /// Finder drop: scan the supplied paths locally, then open the typed upload
    /// dialog with that selection. A scan failure is surfaced; no file is
    /// silently uploaded.
    pub(crate) fn handle_file_drop(
        &mut self,
        paths: &gpui::ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.browser.active_folder().cloned() else {
            self.set_toast(ToastLevel::Warning, tr(self.locale, "action.noTarget"));
            return;
        };
        let prefix = folder.prefix().trim_end_matches('/').to_owned();
        let generation = self.profile_generation;
        let paths = paths.paths().to_vec();
        let scanned = self.runtime.spawn(async move {
            crate::jobs::scan_local(&crate::jobs::LocalScanRequest {
                paths,
                prefix,
                duplicate_policy: DuplicatePolicy::Rename,
                include_hidden: false,
                max_files: 100_000,
            })
            .map_err(|error| error.to_string())
        });
        self.tasks.push(cx.spawn_in(window, async move |weak, cx| {
            let result = scanned.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if !this.profile_current(generation)
                    || this.browser.active_folder() != Some(&folder)
                {
                    this.set_toast(ToastLevel::Warning, tr(this.locale, "action.noTarget"));
                    cx.notify();
                    return;
                }
                match result {
                    Ok(Ok(selection)) => {
                        if selection.files.is_empty() {
                            this.set_toast(ToastLevel::Warning, tr(this.locale, "action.noTarget"));
                        } else {
                            this.pending_upload_selection = Some(selection);
                            this.open_upload_dialog_for_pending(window, cx);
                        }
                    }
                    Ok(Err(error)) => this.set_toast(ToastLevel::Error, error),
                    Err(error) => this.set_toast(ToastLevel::Error, error.to_string()),
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn open_upload_dialog_for_pending(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_upload(window, cx);
    }

    // ------------------------------------------------------------------
    // Download
    // ------------------------------------------------------------------

    pub(crate) fn download_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bucket) = self.active_bucket().cloned() else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noSelection"),
            );
            return;
        };
        let Some(folder) = self.browser.active_folder().cloned() else {
            return;
        };
        let selected = self.browser.selected_rows();
        let (prefix, count, bytes, restore_needed, running) = if !selected.is_empty() {
            let source_folder = (selected.len() == 1)
                .then(|| selected[0].as_folder_prefix())
                .flatten()
                .map(|prefix| crate::browser_state::FolderId::new(bucket.clone(), prefix))
                .unwrap_or(folder.clone());
            let rows = self
                .browser
                .rows()
                .into_iter()
                .filter(|row| selected.iter().any(|id| id == &row.id))
                .collect::<Vec<_>>();
            let bytes: u64 = rows.iter().filter_map(|row| row.size).sum();
            (
                source_folder.prefix().to_owned(),
                rows.len(),
                bytes,
                rows.iter().filter(|row| row_needs_restore(row)).count(),
                rows.iter().filter(|row| row_is_restoring(row)).count(),
            )
        } else {
            (folder.prefix().to_owned(), 0, 0, 0, 0)
        };
        let locale = self.locale;
        let Some(queue) = self.ensure_job_queue(cx) else {
            self.set_toast(ToastLevel::Warning, tr(locale, "toolbar.reason.noBackend"));
            return;
        };
        let planner = queue.planner();
        let generation = self.profile_generation;
        let receiver = open_download_dialog(
            window,
            cx,
            locale,
            DownloadDialogRequest {
                prefix: prefix.clone(),
                source_label: format!("{}/{}", bucket.name(), prefix),
                object_count: count,
                total_bytes: bytes,
                restore_needed,
                running_restores: running,
                suggested_directory: None,
                initial_duplicate_policy: DuplicatePolicy::Rename,
            },
        );
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok(outcome) = receiver.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    if !this.profile_current(generation) {
                        return;
                    }
                    match outcome {
                        DownloadDialogOutcome::Request(request) => {
                            let rx = this.spawn_profile_read(async move {
                                let mut plan = planner.plan_download(request).await?;
                                if !selected.is_empty() {
                                    plan.entries.retain(|entry| {
                                        selected.iter().any(|row| match row {
                                            crate::browser_state::RowId::Object(key) => {
                                                entry.key == *key
                                            }
                                            crate::browser_state::RowId::Folder(prefix) => {
                                                entry.key.starts_with(prefix)
                                            }
                                        })
                                    });
                                }
                                Ok::<_, crate::jobs::PlanError>(plan)
                            });
                            this.tasks.push(cx.spawn(async move |weak, cx| {
                                let plan = rx.await;
                                let _ = weak.update(cx, |this, cx| {
                                    if !this.profile_current(generation) {
                                        return;
                                    }
                                    match plan {
                                        Ok(Ok(plan)) => match queue.enqueue_download(plan) {
                                            Ok(ids) => this.set_toast(
                                                ToastLevel::Info,
                                                format!(
                                                    "{} {}",
                                                    tr(this.locale, "action.downloadStarted"),
                                                    ids.len()
                                                ),
                                            ),
                                            Err(error) => {
                                                this.set_toast(ToastLevel::Error, error.to_string())
                                            }
                                        },
                                        Ok(Err(error)) => {
                                            this.set_toast(ToastLevel::Error, error.to_string())
                                        }
                                        Err(error) => {
                                            this.set_toast(ToastLevel::Error, error.to_string())
                                        }
                                    }
                                    cx.notify();
                                });
                            }));
                        }
                        DownloadDialogOutcome::Cancelled => {}
                    }
                    cx.notify();
                });
            }
        }));
    }

    // ------------------------------------------------------------------
    // Change class
    // ------------------------------------------------------------------

    pub(crate) fn begin_change_class(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(folder) = self.browser.active_folder().cloned() else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noSelection"),
            );
            return;
        };
        let selected = self.browser.selected_rows();
        if selected.is_empty() {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noSelection"),
            );
            return;
        }
        if selected.iter().any(|row| match row {
            crate::browser_state::RowId::Object(key) => objport_core::ObjectKey::new(key).is_err(),
            crate::browser_state::RowId::Folder(prefix) => {
                objport_core::ObjectKey::folder_marker(prefix).is_err()
            }
        }) {
            self.set_toast(ToastLevel::Warning, tr(self.locale, "action.noTarget"));
            cx.notify();
            return;
        }
        let Some(queue) = self.ensure_job_queue(cx) else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noBackend"),
            );
            return;
        };
        let planner = queue.planner();
        let generation = self.profile_generation;
        let description = format!(
            "{} · oss://{}/{} ({})",
            self.browser
                .connection_label(folder.bucket().connection())
                .unwrap_or(folder.bucket().connection().as_str()),
            folder.bucket().name(),
            folder.prefix(),
            folder.bucket().region()
        );
        let locale = self.locale;
        let receiver = open_change_class_dialog(
            window,
            cx,
            locale,
            ChangeClassDialogRequest {
                selection_count: selected.len(),
                folder_count: selected
                    .iter()
                    .filter(|row| row.as_folder_prefix().is_some())
                    .count(),
                capabilities: planner.capabilities().clone(),
                default_target: Some(objport_core::StorageClass::DeepColdArchive),
            },
        );
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok(ChangeClassDialogOutcome::Selected(target_class)) = receiver.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    if !this.profile_current(generation) || queue.scope_stamp() != *planner.scope()
                    {
                        return;
                    }
                    let request = crate::jobs::ChangeClassRequest {
                        keys: selected.into_iter().map(|row| row.label()).collect(),
                        recursive_folders: true,
                        target_class,
                    };
                    let preflight =
                        this.spawn_profile_read(
                            async move { planner.plan_change_class(request).await },
                        );
                    this.tasks.push(cx.spawn(async move |weak, cx| {
                        let result = preflight.await;
                        let _ = weak.update(cx, |this, cx| {
                            if !this.profile_current(generation) {
                                return;
                            }
                            match result {
                                Ok(Ok(plan))
                                    if this.pending.is_none()
                                        && queue.scope_stamp() == *plan.scope() =>
                                {
                                    this.pending = Some(PendingModal::ConfirmClass {
                                        queue,
                                        plan,
                                        description,
                                        generation,
                                    });
                                }
                                Ok(Ok(_)) => this.set_toast(
                                    ToastLevel::Warning,
                                    tr(this.locale, "action.noTarget"),
                                ),
                                Ok(Err(error)) => {
                                    this.set_toast(ToastLevel::Error, error.to_string())
                                }
                                Err(error) => this.set_toast(ToastLevel::Error, error.to_string()),
                            }
                            cx.notify();
                        });
                    }));
                });
            }
        }));
    }

    pub(crate) fn confirm_class_change(&mut self, cx: &mut Context<Self>) {
        let Some(PendingModal::ConfirmClass {
            queue,
            plan,
            generation,
            ..
        }) = self.pending.take()
        else {
            return;
        };
        if self.profile_current(generation) {
            match queue.submit_change_class(plan.confirm()) {
                Ok(_) => self.set_toast(
                    ToastLevel::Info,
                    tr(self.locale, "action.classChangeStarted"),
                ),
                Err(error) => self.set_toast(ToastLevel::Error, error.to_string()),
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Queue controls
    // ------------------------------------------------------------------

    pub(crate) fn jobs_retry_failed(&mut self, cx: &mut Context<Self>) {
        for slot in &self.job_queues {
            slot.queue.retry_failed();
        }
        cx.notify();
    }

    /// Acknowledge one transient skip review row. This never changes queue
    /// statistics and never contacts storage: the upload was already skipped.
    pub(crate) fn confirm_skip_review(&mut self, slot: usize, job: crate::jobs::JobId) {
        let _ = self.skip_reviews.confirm(slot, job);
    }
}

fn job_phase(phase: JobPhase) -> JobRowPhase {
    use crate::ui::shell::JobRowPhase as Row;
    match phase {
        JobPhase::Queued => Row::Queued,
        JobPhase::Preparing => Row::Preparing,
        JobPhase::Uploading => Row::Uploading,
        JobPhase::Verifying => Row::Verifying,
        JobPhase::Converting => Row::Converting,
        JobPhase::Downloading => Row::Downloading,
        JobPhase::Writing | JobPhase::Finalizing => Row::Writing,
        JobPhase::Paused => Row::Paused,
        JobPhase::Completed => Row::Completed,
        JobPhase::Skipped => Row::Skipped,
        JobPhase::SkippedRemoteExisting => Row::SkippedRemoteExisting,
        JobPhase::Failed => Row::Failed,
        JobPhase::Conflict => Row::Conflict,
        JobPhase::NeedsAttention => Row::Attention,
    }
}

/// Preserve the complete job-log text in the in-memory Logs model. The panel
/// wraps it; nothing here shortens the key or its safe diagnostic.
fn job_log_text(log: &JobLog) -> String {
    if let Some(request_id) = &log.request_id {
        format!("{} (RequestId {request_id})", log.message)
    } else {
        log.message.clone()
    }
}

fn time_from_millis(millis: u128) -> String {
    let total_seconds = (millis / 1000) as u64;
    let seconds = total_seconds % 60;
    let minutes = (total_seconds / 60) % 60;
    let hours = (total_seconds / 3600) % 24;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

fn row_needs_restore(row: &crate::browser_state::ObjectRow) -> bool {
    row.storage_class.is_some_and(|class| {
        matches!(
            class,
            objport_core::StorageClass::Archive
                | objport_core::StorageClass::ColdArchive
                | objport_core::StorageClass::DeepColdArchive
        ) && matches!(
            row.restore,
            Some(objport_core::browser::RestoreState::Unrestored) | None
        )
    })
}

fn row_is_restoring(row: &crate::browser_state::ObjectRow) -> bool {
    matches!(
        row.restore,
        Some(objport_core::browser::RestoreState::Pending)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_log_text_keeps_a_long_unbroken_key_and_safe_diagnostic() {
        let key = format!(
            "photos/2024/{}raw",
            "very-long-unbroken-segment-".repeat(18)
        );
        let diagnostic =
            format!("Upload failed for {key}: storage error: HTTP 403, code=AccessDenied");
        let log = JobLog::new(LogLevel::Error, None, diagnostic);
        let text = job_log_text(&log);
        assert!(
            text.contains(&key),
            "the full key must reach the Logs model"
        );
        assert!(text.contains("HTTP 403"), "{text}");
        assert!(text.contains("code=AccessDenied"), "{text}");
        assert!(text.len() > 500, "the diagnostic must not be shortened");
    }
}
