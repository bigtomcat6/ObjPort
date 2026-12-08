// SPDX-License-Identifier: Apache-2.0
//! Confirmed browse actions over `objport_core::browser` and
//! `objport_core::object_actions`.
//!
//! Delete submits the exact confirmed keys in quiet batches of at most 1000;
//! it never re-lists the prefix at apply time. Restore delegates class/day and
//! ongoing-skip policy to `request_restore`. Manual class changes use the
//! adapter's preserved same-key copy for every eligible selected object,
//! regardless of origin; the upload path keeps its own guarded engine
//! transition. Folder creation and fragment abort are exact-key core
//! operations.
#![allow(clippy::result_large_err)]

use std::sync::atomic::Ordering;
use std::sync::Arc;

use objport_core::browser::{BrowseError, BrowseStorageHandle, RestoreOutcome};
use objport_core::object_actions::request_restore;
use objport_core::{ManualCopyRequest, ObjectIdentity, ObjectKey, StorageError};

use crate::jobs::browse::{Diagnostics, ErrorClass};
use crate::jobs::log::{JobLog, LogLevel};
use crate::jobs::plan::{
    ChangeClassPlan, ClassMove, CreateFolderPlan, DeletePlan, FragmentCleanupPlan, RestorePlan,
};
use crate::jobs::queue::{JobFailure, JobId, JobPhase, SharedState};
use crate::jobs::scope::key_under_prefix;

pub(crate) async fn run_delete(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    id: JobId,
    plan: DeletePlan,
) -> Result<(), JobFailure> {
    guard(&state, plan.scope())?;
    let mut seen = std::collections::BTreeSet::new();
    let mut keys = Vec::with_capacity(plan.objects().len());
    let mut duplicates = 0_u64;
    for object in plan.objects() {
        ensure_in_scope(plan.scope(), &object.key)?;
        let key = if object.key.ends_with('/') {
            ObjectKey::folder_marker(&object.key)
        } else {
            ObjectKey::new(&object.key)
        }
        .map_err(|message| {
            JobFailure::failed(format!("invalid confirmed key {}: {message}", object.key))
        })?;
        if !seen.insert(key.as_str().to_owned()) {
            duplicates = duplicates.saturating_add(1);
            state.log(JobLog::new(
                LogLevel::Warning,
                Some(id),
                format!("Duplicate confirmed key {} was submitted once.", object.key),
            ));
            continue;
        }
        keys.push(key);
    }
    if keys.is_empty() {
        state.finish(
            id,
            JobPhase::Skipped,
            "The confirmed delete plan contained no unique keys.",
        );
        return Ok(());
    }
    let total = keys.len() as u64;
    state.update(id, |job| {
        job.bytes_done = 0;
        job.bytes_total = total;
        job.message = format!("Submitting {total} confirmed key(s) to core delete_keys");
    });
    if state.paused.load(Ordering::SeqCst) {
        return pause_action(state, id, 0, total, "delete submission");
    }
    // Core owns the <=1000-key quiet batching, duplicate rejection, per-key
    // accounting and interruption classification. We never re-list and never
    // use `object` as a delete target; the exact frozen keys above are the
    // only input.
    let report = match objport_core::delete_keys(storage.as_ref(), &keys).await {
        Ok(report) => report,
        Err(error) => {
            state.log(
                JobLog::new(
                    LogLevel::Error,
                    Some(id),
                    format!("Delete submission failed before any receipt: {error}"),
                )
                .with_diagnostics(&Diagnostics::from_browse_error(&error)),
            );
            return Err(remote_failure(
                format!("Delete submission failed before any confirmed receipt. {error}"),
                &error,
            ));
        }
    };
    let complete = report.is_complete();
    let requested = report.requested;
    let interrupted = report.interrupted.clone();
    let confirmed_keys = report.confirmed;
    let failures = report.failed;
    let unconfirmed_keys = report.unconfirmed;
    let unattempted_keys = report.unattempted;

    let mut absent = 0_u64;
    let mut failure_text = Vec::new();
    for failure in failures {
        if failure.error.is_not_found() {
            // The key was already gone. It is neither a confirmed delete nor a
            // reason to retry the whole plan.
            absent = absent.saturating_add(1);
            state.log(
                JobLog::new(
                    LogLevel::Warning,
                    Some(id),
                    format!("{} was already absent before delete.", failure.key),
                )
                .with_diagnostics(&Diagnostics::from_browse_error(&failure.error)),
            );
            continue;
        }
        state.log(
            JobLog::new(
                LogLevel::Error,
                Some(id),
                format!("Delete failed for {}: {}", failure.key, failure.error),
            )
            .with_diagnostics(&Diagnostics::from_browse_error(&failure.error)),
        );
        if let Some(request_id) = failure.error.request_id.as_deref() {
            state.update(id, |job| {
                job.request_id = Some(request_id.to_owned());
            });
        }
        failure_text.push(format!("{}: {}", failure.key, failure.error));
    }
    let mut unconfirmed_text = Vec::new();
    for key in unconfirmed_keys {
        state.log(JobLog::new(
            LogLevel::Warning,
            Some(id),
            format!("Delete outcome was not confirmed for {key}; it is not a success."),
        ));
        unconfirmed_text.push(key.as_str().to_owned());
    }
    for key in unattempted_keys {
        state.log(JobLog::new(
            LogLevel::Warning,
            Some(id),
            format!("Delete was not attempted for {key}; it is not a success."),
        ));
        unconfirmed_text.push(format!("{key} (not attempted)"));
    }
    if let Some(interruption) = &interrupted {
        state.log(
            JobLog::new(
                LogLevel::Error,
                Some(id),
                format!(
                    "Delete batch {} was interrupted after {} key(s) were submitted; later keys were not attempted. {}. No automatic retry was performed.",
                    interruption.batch_index + 1,
                    interruption.batch_size,
                    interruption.error
                ),
            )
            .with_diagnostics(&Diagnostics::from_browse_error(&interruption.error)),
        );
        if let Some(request_id) = interruption.error.request_id.as_deref() {
            state.update(id, |job| {
                job.request_id = Some(request_id.to_owned());
            });
        }
    }
    let confirmed = confirmed_keys.len() as u64;
    state.update(id, |job| {
        job.bytes_done = confirmed;
        job.bytes_total = total;
        job.message = format!(
            "Delete receipts: {confirmed} confirmed, {absent} already absent, {} failed, {} unconfirmed/not attempted",
            failure_text.len(),
            unconfirmed_text.len()
        );
    });
    if !complete || interrupted.is_some() || !unconfirmed_text.is_empty() || requested != keys.len()
    {
        let detail = interrupted
            .as_ref()
            .map(|interruption| format!(" Interruption: {}.", interruption.error))
            .unwrap_or_default();
        return Err(JobFailure::attention(format!(
            "Delete outcome is not fully confirmed: {confirmed} confirmed, {absent} already absent, {} failed, {} unconfirmed/not attempted, {} requested.{} No automatic retry was performed.",
            failure_text.len(),
            unconfirmed_text.len(),
            requested,
            detail
        )));
    }
    if !failure_text.is_empty() {
        return Err(JobFailure::failed(format!(
            "Deleted {confirmed} confirmed object(s); {absent} already absent; {} failed. {} No implicit prefix deletion was performed.",
            failure_text.len(),
            failure_text.join("; ")
        )));
    }
    let duplicate_note = if duplicates == 0 {
        String::new()
    } else {
        format!(" {duplicates} duplicate(s) were submitted once.")
    };
    state.finish(
        id,
        JobPhase::Completed,
        format!(
            "Deleted {confirmed} confirmed object(s); {absent} already absent. No implicit prefix deletion was performed.{duplicate_note}"
        ),
    );
    Ok(())
}

pub(crate) async fn run_restore(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    id: JobId,
    plan: RestorePlan,
) -> Result<(), JobFailure> {
    guard(&state, plan.scope())?;
    let total = plan.restorable().len() as u64;
    let mut submitted = 0_u64;
    let mut skipped = 0_u64;
    let mut failed = Vec::new();
    for candidate in plan.restorable() {
        if state.paused.load(Ordering::SeqCst) {
            return pause_action(state, id, submitted, total, "restore submission");
        }
        ensure_in_scope(plan.scope(), &candidate.key)?;
        let key = ObjectKey::new(&candidate.key).map_err(|message| {
            JobFailure::failed(format!(
                "invalid confirmed key {}: {message}",
                candidate.key
            ))
        })?;
        match request_restore(storage.as_ref(), &key, plan.days, plan.mode.to_priority()).await {
            Ok(RestoreOutcome::Initiated) => {
                submitted += 1;
                state.update(id, |job| {
                    job.bytes_done = submitted;
                    job.bytes_total = total;
                    job.message = format!(
                        "Submitted {submitted} of {total} restore request(s) in {} mode for {} day(s); completion is asynchronous",
                        plan.mode.as_str(),
                        plan.days
                    );
                });
            }
            Ok(RestoreOutcome::AlreadyRestored { expiry }) => {
                skipped += 1;
                state.log(JobLog::new(
                    LogLevel::Info,
                    Some(id),
                    format!(
                        "{} is already restored until {expiry}; skipped.",
                        candidate.key
                    ),
                ));
            }
            Ok(RestoreOutcome::SkippedOngoing) => {
                skipped += 1;
                state.log(JobLog::new(
                    LogLevel::Info,
                    Some(id),
                    format!(
                        "{} has a restore in progress; skipped rather than submitted again.",
                        candidate.key
                    ),
                ));
            }
            Err(error) => {
                state.log(
                    JobLog::new(
                        LogLevel::Error,
                        Some(id),
                        format!("Restore request failed for {}: {error}", candidate.key),
                    )
                    .with_diagnostics(&Diagnostics::from_browse_error(&error)),
                );
                failed.push(format!("{}: {error}", candidate.key));
            }
        }
    }
    if !failed.is_empty() {
        let error = failed.join("; ");
        return Err(JobFailure::failed(format!(
            "Submitted {submitted} of {total} restore request(s); {skipped} skipped; {} failed. {error}",
            failed.len()
        )));
    }
    state.finish(
        id,
        JobPhase::Completed,
        format!(
            "Submitted {submitted} restore request(s); {skipped} were already restored or ongoing. The provider completes restores asynchronously; this app does not poll."
        ),
    );
    Ok(())
}

pub(crate) async fn run_change_class(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    id: JobId,
    plan: ChangeClassPlan,
) -> Result<(), JobFailure> {
    guard(&state, plan.scope())?;
    let total = plan.moves().len() as u64;
    state.update(id, |job| {
        job.bytes_done = 0;
        job.bytes_total = total;
        job.message = format!("Copying {total} confirmed object(s) with preserved ACL/metadata");
    });
    let mut changed = 0_u64;
    let mut skipped = 0_u64;
    let mut failed = Vec::new();
    // A key counts as started once the copy call is issued. A pause observed
    // later must not turn the whole plan back into a resumable checkpoint: a
    // same-key copy may already have applied even when its response was
    // uncertain. Only a pause seen before the first key is safe to resume.
    // `index` is the number of keys already started at this point: each
    // completed iteration issues exactly one copy call, and the only other exit
    // in the body returns early, so no later iteration runs.
    for (index, move_) in plan.moves().iter().enumerate() {
        if state.paused.load(Ordering::SeqCst) {
            if index == 0 {
                return pause_action(state, id, changed, total, "storage-class change");
            }
            // The current key (if any) has already finished its copy and
            // post-copy provider checks at this point. Keep earlier outcomes
            // and require a fresh inspect/preflight/confirmation for the rest.
            return Err(pause_after_start_failure(
                &state,
                id,
                plan.moves(),
                index,
                changed,
                skipped,
                &failed,
            ));
        }
        ensure_in_scope(plan.scope(), &move_.key)?;
        let key = ObjectKey::new(&move_.key).map_err(|message| {
            JobFailure::failed(format!("invalid confirmed key {}: {message}", move_.key))
        })?;
        match storage
            .copy_manual(ManualCopyRequest {
                key: &key,
                class: plan.target_class,
                expected_source_class: move_.from,
                expected: &ObjectIdentity {
                    etag: move_.etag.clone(),
                    version_id: None,
                },
                max_bytes: plan.max_bytes,
            })
            .await
        {
            Ok(result) => {
                changed += 1;
                state.update(id, |job| {
                    job.bytes_done = changed;
                    job.bytes_total = total;
                    job.message = format!(
                        "Copied {changed} of {total} object(s) to {}; refs at {}",
                        plan.target_class,
                        result.identity.etag.as_deref().unwrap_or("unknown")
                    );
                });
            }
            Err(StorageError::Unsupported { message }) => {
                // The adapter read the exact ACL/metadata/protection
                // and definitively refused before any mutation. That
                // is a visible skip, not a failed copy.
                skipped += 1;
                state.log(JobLog::new(
                    LogLevel::Warning,
                    Some(id),
                    format!(
                        "{} was skipped for the preserved copy to {}: {message}",
                        move_.key, plan.target_class
                    ),
                ));
            }
            Err(error) => {
                let conflict = matches!(error, StorageError::Conflict { .. });
                state.log(JobLog::new(
                    LogLevel::Error,
                    Some(id),
                    format!(
                        "Preserved copy failed for {} ({}): {error}. No automatic retry or rollback was performed.",
                        move_.key,
                        if conflict { "not applied" } else { "outcome must be checked" }
                    ),
                ));
                failed.push(format!("{}: {error}", move_.key));
            }
        }
    }
    if !failed.is_empty() {
        return Err(JobFailure::failed(format!(
            "Changed {changed} object(s); {skipped} were not eligible; {} failed. No automatic retry or rollback was performed. {}",
            failed.len(),
            failed.join("; ")
        )));
    }
    state.finish(
        id,
        JobPhase::Completed,
        format!(
            "Changed {changed} object(s) to {} with preserved ACL/metadata copies; {skipped} were not eligible. No multipart-copy fallback was used.",
            plan.target_class
        ),
    );
    Ok(())
}

/// Finish a started class-change job as `NeedsAttention` instead of leaving a
/// resumable checkpoint behind. The earlier outcomes stay visible and the
/// remaining keys are named for a fresh inspect/preflight/confirmation.
fn pause_after_start_failure(
    state: &SharedState,
    id: JobId,
    moves: &[ClassMove],
    index: usize,
    changed: u64,
    skipped: u64,
    failed: &[String],
) -> JobFailure {
    let unattempted = &moves[index..];
    const MAX_LISTED_KEYS: usize = 20;
    for move_ in unattempted.iter().take(MAX_LISTED_KEYS) {
        state.log(JobLog::new(
            LogLevel::Warning,
            Some(id),
            format!("Not attempted after pause: {}", move_.key),
        ));
    }
    if unattempted.len() > MAX_LISTED_KEYS {
        state.log(JobLog::new(
            LogLevel::Warning,
            Some(id),
            format!(
                "{} more key(s) were not attempted after pause.",
                unattempted.len() - MAX_LISTED_KEYS
            ),
        ));
    }
    let mut listed = unattempted
        .iter()
        .take(MAX_LISTED_KEYS)
        .map(|move_| move_.key.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if unattempted.len() > MAX_LISTED_KEYS {
        listed.push_str(&format!(" (+{} more)", unattempted.len() - MAX_LISTED_KEYS));
    }
    let message = format!(
        "Paused after work started: changed {changed}, skipped {skipped}, {} failed; {} key(s) were not attempted: {listed}. The plan is not replayed on resume or retry; run a fresh inspect, preflight and confirmation before continuing.",
        failed.len(),
        unattempted.len()
    );
    state.log(JobLog::new(LogLevel::Warning, Some(id), message.clone()));
    JobFailure::attention(message)
}

pub(crate) async fn run_create_folder(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    id: JobId,
    plan: CreateFolderPlan,
) -> Result<(), JobFailure> {
    guard(&state, plan.scope())?;
    ensure_in_scope(plan.scope(), plan.key())?;
    match storage.create_folder(plan.key()).await {
        Ok(()) => {
            state.finish(
                id,
                JobPhase::Completed,
                format!("Created folder {}", plan.key()),
            );
            Ok(())
        }
        Err(error)
            if matches!(
                error.kind(),
                objport_core::browser::BrowseErrorKind::AlreadyExists
            ) =>
        {
            Err(remote_failure(
                format!(
                    "{} already exists; nothing was overwritten. {error}",
                    plan.key()
                ),
                &error,
            ))
        }
        Err(error) => Err(remote_failure(
            format!("Could not create {}: {error}", plan.key()),
            &error,
        )),
    }
}

pub(crate) async fn run_cleanup(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    id: JobId,
    plan: FragmentCleanupPlan,
) -> Result<(), JobFailure> {
    guard(&state, plan.scope())?;
    let total = plan.fragments().len() as u64;
    let mut aborted = 0_u64;
    let mut skipped = 0_u64;
    let mut failed = Vec::new();
    for fragment in plan.fragments() {
        if state.paused.load(Ordering::SeqCst) {
            return pause_action(state, id, aborted, total, "fragment cleanup");
        }
        ensure_in_scope(plan.scope(), &fragment.key)?;
        let key = ObjectKey::new(&fragment.key).map_err(|message| {
            JobFailure::failed(format!("invalid confirmed key {}: {message}", fragment.key))
        })?;
        match storage.abort_fragment(&key, &fragment.upload_id).await {
            Ok(()) => {
                aborted += 1;
                state.update(id, |job| {
                    job.bytes_done = aborted;
                    job.bytes_total = total;
                    job.message = format!("Aborted {aborted} of {total} incomplete upload(s)");
                });
            }
            Err(error) if error.is_not_found() => {
                skipped += 1;
                state.log(
                    JobLog::new(
                        LogLevel::Warning,
                        Some(id),
                        format!(
                            "Fragment {} ({}) was already absent; nothing to abort.",
                            fragment.key, fragment.upload_id
                        ),
                    )
                    .with_diagnostics(&Diagnostics::from_browse_error(&error)),
                );
            }
            Err(error) => {
                state.log(
                    JobLog::new(
                        LogLevel::Error,
                        Some(id),
                        format!(
                            "Abort failed for {} ({}): {error}",
                            fragment.key, fragment.upload_id
                        ),
                    )
                    .with_diagnostics(&Diagnostics::from_browse_error(&error)),
                );
                failed.push(format!("{}: {error}", fragment.key));
            }
        }
    }
    if !failed.is_empty() {
        return Err(JobFailure::failed(format!(
            "Aborted {aborted} fragment(s); {skipped} already absent; {} failed. {} No completed object was deleted.",
            failed.len(),
            failed.join("; ")
        )));
    }
    state.finish(
        id,
        JobPhase::Completed,
        format!(
            "Aborted {aborted} incomplete multipart upload(s); {skipped} were already absent. No completed object was deleted."
        ),
    );
    Ok(())
}

fn guard(state: &SharedState, scope: &crate::jobs::scope::ScopeStamp) -> Result<(), JobFailure> {
    if state.scope.owns(scope) {
        Ok(())
    } else {
        Err(JobFailure::failed(
            "The confirmed scope changed before this action started; no request was sent.",
        ))
    }
}

fn ensure_in_scope(scope: &crate::jobs::scope::ScopeStamp, key: &str) -> Result<(), JobFailure> {
    let prefix = scope.prefix();
    if prefix.is_empty() || key_under_prefix(key, prefix) {
        Ok(())
    } else {
        Err(JobFailure::failed(format!(
            "{key} is outside the confirmed scope; no request was sent."
        )))
    }
}

fn pause_action(
    state: Arc<SharedState>,
    id: JobId,
    done: u64,
    total: u64,
    action: &str,
) -> Result<(), JobFailure> {
    state.update(id, |job| {
        job.phase = JobPhase::Paused;
        job.bytes_done = done;
        job.bytes_total = total;
        job.message = format!(
            "Paused between {action} requests at {done} of {total}; no request was interrupted."
        );
    });
    Ok(())
}

fn remote_failure(message: String, error: &BrowseError) -> JobFailure {
    let class = crate::jobs::browse::error_kind(error);
    let mut failure = match class {
        ErrorClass::AlreadyExists => JobFailure::conflict(message),
        ErrorClass::Transient => JobFailure::failed(message),
        ErrorClass::Permanent => JobFailure::failed(message),
        ErrorClass::Missing => JobFailure::failed(message),
        ErrorClass::Unsupported => JobFailure::failed(message),
        ErrorClass::Integrity => JobFailure::failed(message),
        ErrorClass::NotRestored => JobFailure::failed(message),
    };
    failure.diagnostics = Some(Box::new(Diagnostics::from_browse_error(error)));
    failure
}
