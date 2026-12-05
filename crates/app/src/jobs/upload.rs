// SPDX-License-Identifier: Apache-2.0
//! Upload worker over the production `objport_core::Engine`.
//!
//! The engine remains the only writer of the durable manifest and the only
//! dispatcher of multipart, Complete and conditional transition calls. This
//! worker maps engine statuses to queue phases, exposes live part progress,
//! and never claims a completion the engine did not durably verify.
//!
//! Pause is delegated to `Engine::pause_uploads`, so a running upload stops at
//! a part/Complete checkpoint. The current attempt token, upload id, part
//! receipts and fingerprints stay in the manifest; resume calls the same
//! `upload_key` again. No part or completion list is rebuilt from remote state.
//!
//! A native-picker entry that carries its actual source path is registered
//! through `Engine::scan_selected` immediately before dispatch. That path is
//! format-agnostic: extensionless files and dotfiles are accepted, only the
//! selected files are registered, and symlinks are refused. A legacy entry
//! without a source path must already be registered by an earlier scan.
#![allow(clippy::result_large_err)]

use std::sync::atomic::Ordering;
use std::sync::Arc;

use objport_core::browser::BrowseStorageHandle;
use objport_core::engine::{UploadMode, UploadOptions};
use objport_core::{
    AmbiguousStage, Error as CoreError, ErrorKind, Event as CoreEvent, ObjectKey, ObjectStatus,
    SelectedFile, TransitionOutcome, UploadReport,
};

use crate::jobs::queue::{
    update_bytes, JobEvent, JobFailure, JobId, JobPhase, RemoteExistingDetails,
    RemoteExistingReview, SharedState, UploadLifecycle, UploadSpec,
};

pub(crate) async fn run_upload(
    state: Arc<SharedState>,
    engine: Option<Arc<objport_core::Engine>>,
    storage: BrowseStorageHandle,
    id: JobId,
    spec: UploadSpec,
) -> Result<(), JobFailure> {
    let engine = engine.ok_or_else(|| JobFailure::failed("No upload engine is configured."))?;
    if !state.scope.owns(&spec.scope) {
        return Err(JobFailure::failed(
            "The confirmed scope changed before the upload started; no request was sent.",
        ));
    }
    if engine.target() != state.scope.stamp().target() {
        return Err(JobFailure::failed(
            "The upload engine target does not match the confirmed target.",
        ));
    }
    let key = spec.entry.key.clone();
    if state.paused.load(Ordering::SeqCst) {
        state.update(id, |job| {
            job.phase = JobPhase::Paused;
            job.message = "Paused before upload dispatch".to_owned();
        });
        return Ok(());
    }
    // A native-picker selection carries the actual source path. Register that
    // exact file (any extension, including dotfiles) before dispatch instead
    // of relying on a configured-extension folder scan. A legacy entry with
    // no source path must already be registered in the durable manifest.
    if spec.entry.source_path.is_some() {
        register_selected(&engine, &spec)?;
    }
    let snapshot = engine
        .snapshot_key(&key)
        .map_err(|error| JobFailure::failed(error.to_string()))?
        .ok_or_else(|| {
            JobFailure::failed(format!(
                "{key} is not registered in the durable manifest; scan it before uploading."
            ))
        })?;
    state.update(id, |job| {
        job.bytes_total = snapshot.fingerprint.size.max(spec.entry.size_bytes);
        if snapshot.parts_total > 0 && snapshot.parts_uploaded > 0 {
            // The manifest exposes part counts, not exact resumed byte
            // offsets. Start from the durable ratio so the display never
            // claims more progress than the receipts support.
            let ratio = snapshot.parts_uploaded as f64 / snapshot.parts_total as f64;
            job.bytes_done = (job.bytes_total as f64 * ratio) as u64;
        }
        job.phase = JobPhase::Preparing;
        job.message = format!("Durable status: {}", snapshot.status.as_str());
    });
    match snapshot.status {
        ObjectStatus::Failed | ObjectStatus::Aborted => {
            engine.restart_key(&key).await.map_err(|error| {
                JobFailure::failed(format!(
                    "Could not restart the failed durable attempt: {error}"
                ))
            })?;
        }
        ObjectStatus::SkippedRemoteExisting => {
            // The engine does a fresh HEAD on the next upload: present means
            // skip again, missing means it restarts the rejected attempt. Do
            // not restart here, so a still-present remote key is never claimed
            // or overwritten.
        }
        ObjectStatus::CompleteUncertain => {
            let reconciled = match spec.lifecycle {
                UploadLifecycle::Direct { class } => {
                    engine.reconcile_with_upload_class(&key, class).await
                }
                _ => engine.reconcile(&key).await,
            }
            .map_err(|error| JobFailure::attention(error.to_string()))?;
            if matches!(
                reconciled.status,
                ObjectStatus::CompleteUncertain | ObjectStatus::TransitionUncertain
            ) {
                return Err(JobFailure::attention(
                    "Upload completion is still ambiguous. Reconcile again later; nothing was replayed.",
                ));
            }
        }
        ObjectStatus::TransitionUncertain => {
            let reconciled = engine
                .reconcile(&key)
                .await
                .map_err(|error| JobFailure::attention(error.to_string()))?;
            if matches!(
                reconciled.status,
                ObjectStatus::CompleteUncertain | ObjectStatus::TransitionUncertain
            ) {
                return Err(JobFailure::attention(
                    "Storage-class transition is still ambiguous. Reconcile again later.",
                ));
            }
        }
        ObjectStatus::Verified | ObjectStatus::Archived | ObjectStatus::TransitionNotEligible
            if matches!(
                spec.lifecycle,
                UploadLifecycle::StandardThenConvert { .. } | UploadLifecycle::Direct { .. }
            ) =>
        {
            match snapshot.status {
                ObjectStatus::Verified => {
                    let target = spec.lifecycle.target_class().expect("guarded lifecycle");
                    if snapshot.storage_class == Some(target) {
                        state.finish(
                            id,
                            JobPhase::Completed,
                            format!("The object is already verified in {target}."),
                        );
                        return Ok(());
                    }
                    let outcome = engine
                        .transition_key_confirmed(
                            &key,
                            target,
                            objport_core::engine::ManualTransitionConfirmation::app_owned_confirmed(
                            ),
                        )
                        .await
                        .map_err(|error| JobFailure::attention(error.to_string()))?;
                    return finish_transition(state, id, &key, outcome);
                }
                ObjectStatus::Archived => {
                    state.finish(
                        id,
                        JobPhase::Completed,
                        "The object is already archived; no request was sent.",
                    );
                    return Ok(());
                }
                ObjectStatus::TransitionNotEligible => {
                    state.finish(
                        id,
                        JobPhase::Skipped,
                        "The object is verified but the engine recorded it as not eligible for the requested class.",
                    );
                    return Ok(());
                }
                _ => {}
            }
        }
        ObjectStatus::Verified | ObjectStatus::Archived | ObjectStatus::TransitionNotEligible => {
            let message = match snapshot.status {
                ObjectStatus::Verified => {
                    "The object is already verified; no upload request was sent."
                }
                ObjectStatus::Archived => {
                    "The object is already verified and archived; no request was sent."
                }
                _ => "The object is already verified; its class transition is not eligible.",
            };
            state.finish(id, JobPhase::Completed, message);
            return Ok(());
        }
        ObjectStatus::Pending
        | ObjectStatus::Uploading
        | ObjectStatus::Paused
        | ObjectStatus::TransitionPending => {}
    }

    let options = upload_options(spec.lifecycle);
    let local_path = spec
        .entry
        .source_path
        .as_ref()
        .unwrap_or(&snapshot.source_path)
        .display()
        .to_string();
    let local_size = snapshot.fingerprint.size.max(spec.entry.size_bytes);
    let listener = start_event_listener(state.clone(), engine.clone(), id, key.clone());
    let result = engine.upload_key_with_options(&key, options).await;
    listener.abort();
    match result {
        Ok(report) => finish_report(state, id, &key, report),
        Err(CoreError::SkippedRemoteExisting(message)) => {
            let details = remote_existing_details(&engine, &storage, &key).await;
            state.emit(JobEvent::RemoteExistingReview(RemoteExistingReview {
                job: id,
                key: key.as_str().to_owned(),
                local_path: Some(local_path),
                local_size,
                remote: details,
            }));
            state.finish(id, JobPhase::SkippedRemoteExisting, message);
            Ok(())
        }
        Err(error) => Err(map_engine_failure(&state, id, &key, error)),
    }
}

/// Best-effort remote HEAD for the review row. The browse adapter can report
/// the last-modified time; the engine HEAD is the fallback and leaves fields it
/// does not expose as unknown. A failed HEAD never changes the skip outcome.
async fn remote_existing_details(
    engine: &objport_core::Engine,
    storage: &BrowseStorageHandle,
    key: &ObjectKey,
) -> RemoteExistingDetails {
    let mut details = RemoteExistingDetails {
        size: None,
        storage_class: None,
        last_modified: None,
    };
    if let Ok(object) = storage.head_details(key).await {
        details.size = Some(object.size);
        details.storage_class = Some(object.storage_class);
        details.last_modified = object.last_modified;
        return details;
    }
    if let Ok(Some(head)) = engine.head(key).await {
        details.size = Some(head.size);
        details.storage_class = Some(head.class);
    }
    details
}

fn register_selected(engine: &objport_core::Engine, spec: &UploadSpec) -> Result<(), JobFailure> {
    let key = &spec.entry.key;
    let Some(source_path) = spec.entry.source_path.as_ref() else {
        return Err(JobFailure::failed(format!(
            "{key} is not registered in the durable manifest and no selected file is attached; select the file again."
        )));
    };
    // The selected file is registered before upload, so its current identity
    // is what the engine will use for the fresh attempt. Existing failed or
    // aborted rows are restarted deliberately below and may adopt a changed
    // source; every other status must still match.
    let metadata = std::fs::symlink_metadata(source_path).map_err(|error| {
        JobFailure::failed(format!(
            "The selected file is no longer readable at {}: {error}",
            source_path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(JobFailure::failed(format!(
            "The selected file is a symlink and is never uploaded: {}",
            source_path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(JobFailure::failed(format!(
            "The selected path is not a regular file: {}",
            source_path.display()
        )));
    }
    let fingerprint = objport_core::FileFingerprint::from_metadata(&metadata)
        .map_err(|error| JobFailure::failed(error.to_string()))?;
    let prefix = spec.scope.prefix();
    let relative = if prefix.is_empty() {
        key.as_str()
    } else {
        key.as_str()
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .ok_or_else(|| {
                JobFailure::failed(format!(
                    "{key} is outside the confirmed scope prefix {prefix:?}; nothing was registered."
                ))
            })?
    };
    if relative.is_empty() {
        return Err(JobFailure::failed(format!(
            "{key} has no destination path below the confirmed scope prefix; nothing was registered."
        )));
    }
    engine
        .scan_selected(
            prefix,
            &[SelectedFile {
                absolute_path: source_path.to_path_buf(),
                relative_path: relative.to_owned(),
            }],
        )
        .map_err(|error| {
            JobFailure::failed(format!(
                "Could not register the selected file {} as {key}: {error}",
                source_path.display()
            ))
        })?;
    let snapshot = engine
        .snapshot_key(key)
        .map_err(|error| JobFailure::failed(error.to_string()))?
        .ok_or_else(|| {
            JobFailure::failed(format!(
                "{key} was not registered from the selected file; nothing was uploaded."
            ))
        })?;
    // The durable row must describe exactly this selected file. An existing
    // non-pending row for another path or fingerprint is never adopted just
    // because the destination key happens to match.
    if snapshot.source_path != *source_path {
        return Err(JobFailure::conflict(format!(
            "{key} is already registered to a different source file ({}); select the file that produced that record or restart the key deliberately.",
            snapshot.source_path.display()
        )));
    }
    // Failed/aborted rows are restarted deliberately; skipped-remote-existing
    // rows are re-decided by a fresh HEAD (skip again or upload if missing).
    // Every other durable status is immutable until the user restarts or
    // rescans it, so a changed selected file must fail closed.
    if snapshot.fingerprint != fingerprint
        && !matches!(
            snapshot.status,
            ObjectStatus::Failed | ObjectStatus::Aborted | ObjectStatus::SkippedRemoteExisting
        )
    {
        return Err(JobFailure::failed(format!(
            "The selected file changed while it was being registered as {key}; nothing was uploaded."
        )));
    }
    Ok(())
}

fn upload_options(lifecycle: UploadLifecycle) -> UploadOptions {
    match lifecycle {
        UploadLifecycle::Standard | UploadLifecycle::BucketLifecycle { .. } => {
            UploadOptions::new(UploadMode::StandardLifecycle)
        }
        UploadLifecycle::StandardThenConvert { class } => UploadOptions {
            mode: UploadMode::StandardVerify,
            auto_transition: Some(class),
        },
        UploadLifecycle::Direct { class } => UploadOptions::new(UploadMode::DirectTarget(class)),
    }
}

fn start_event_listener(
    state: Arc<SharedState>,
    engine: Arc<objport_core::Engine>,
    id: JobId,
    key: ObjectKey,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut events = engine.subscribe();
        let mut parts_total = 0_u32;
        let mut parts_seen = 0_u32;
        let mut bytes_from_events = 0_u64;
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(_) => break,
            };
            match event {
                CoreEvent::UploadStarted {
                    key: event_key,
                    part_count,
                    ..
                } if event_key == key => {
                    parts_total = part_count;
                    parts_seen = 0;
                    state.update(id, |job| {
                        job.phase = JobPhase::Uploading;
                        job.message = format!("Uploading in {part_count} part(s)");
                    });
                }
                CoreEvent::PartUploaded {
                    key: event_key,
                    size,
                    ..
                } if event_key == key => {
                    parts_seen = parts_seen.saturating_add(1);
                    bytes_from_events = bytes_from_events.saturating_add(size);
                    let snapshot = state.job(id);
                    let base = snapshot
                        .as_ref()
                        .map(|job| job.bytes_done.saturating_sub(bytes_from_events - size))
                        .unwrap_or(0);
                    update_bytes(&state, id, base.saturating_add(bytes_from_events));
                    if parts_total > 0 && parts_seen >= parts_total {
                        state.update(id, |job| {
                            job.phase = JobPhase::Verifying;
                            job.message =
                                "All parts uploaded; verifying CRC64 and SHA-256".to_owned();
                        });
                    }
                }
                CoreEvent::ObjectVerified { key: event_key, .. } if event_key == key => {
                    state.update(id, |job| {
                        job.phase = JobPhase::Verifying;
                        job.message = "Verification passed; reconciling the final state".to_owned();
                    });
                }
                CoreEvent::TransitionPending { key: event_key, .. } if event_key == key => {
                    state.update(id, |job| {
                        job.phase = JobPhase::Converting;
                        job.message = "Converting storage class".to_owned();
                    });
                }
                CoreEvent::ObjectArchived { key: event_key, .. } if event_key == key => {
                    state.update(id, |job| {
                        job.phase = JobPhase::Converting;
                        job.message = "Archive copy confirmed; final report pending".to_owned();
                    });
                }
                CoreEvent::TransitionSkipped {
                    key: event_key,
                    reason,
                    ..
                } if event_key == key => {
                    state.update(id, |job| {
                        job.message = format!("Transition skipped: {}", reason.as_str());
                    });
                }
                CoreEvent::UploadPaused { key: event_key, .. } if event_key == key => {
                    state.update(id, |job| {
                        job.phase = JobPhase::Paused;
                        job.message =
                            "Paused at a durable checkpoint; resume reuses the same attempt"
                                .to_owned();
                    });
                }
                CoreEvent::UploadRetry {
                    key: event_key,
                    number,
                    attempt,
                    delay_millis,
                } if event_key == key => {
                    state.log(crate::jobs::log::JobLog::new(
                        crate::jobs::log::LogLevel::Warning,
                        Some(id),
                        format!(
                            "Part {number} retry {attempt} in {delay_millis} ms; durable receipts are unchanged."
                        ),
                    ));
                }
                CoreEvent::UploadAmbiguous {
                    key: event_key,
                    stage,
                    message,
                } if event_key == key => {
                    state.update(id, |job| {
                        job.phase = JobPhase::NeedsAttention;
                        job.message = format!(
                            "{} outcome ambiguous: {message}",
                            match stage {
                                AmbiguousStage::Complete => "Complete",
                                AmbiguousStage::Transition => "Transition",
                            }
                        );
                    });
                }
                CoreEvent::UploadFailed {
                    key: event_key,
                    message,
                } if event_key == key => {
                    state.update(id, |job| {
                        job.message = format!("Engine reported failure: {message}");
                    });
                }
                CoreEvent::TransitionFailed {
                    key: event_key,
                    message,
                } if event_key == key => {
                    state.update(id, |job| {
                        job.phase = JobPhase::NeedsAttention;
                        job.message = format!("Class transition failed: {message}");
                    });
                }
                _ => {}
            }
        }
    })
}

fn finish_report(
    state: Arc<SharedState>,
    id: JobId,
    key: &ObjectKey,
    report: UploadReport,
) -> Result<(), JobFailure> {
    match report.status {
        ObjectStatus::Paused => {
            state.update(id, |job| {
                job.phase = JobPhase::Paused;
                job.bytes_done = (job.bytes_done).min(job.bytes_total);
                job.message =
                    "Paused at a durable checkpoint; resume reuses the recorded parts".to_owned();
            });
            Ok(())
        }
        ObjectStatus::Verified => {
            state.update(id, |job| {
                job.bytes_done = job.bytes_total;
            });
            match report.transition {
                Some(transition) => finish_transition(state, id, key, transition),
                None => {
                    let class = report
                        .storage_class
                        .unwrap_or(objport_core::StorageClass::Standard);
                    state.finish(
                        id,
                        JobPhase::Completed,
                        format!("Upload verified (CRC64 parts and SHA-256 metadata) in {class}."),
                    );
                    Ok(())
                }
            }
        }
        ObjectStatus::Archived => {
            state.update(id, |job| {
                job.bytes_done = job.bytes_total;
            });
            state.finish(
                id,
                JobPhase::Completed,
                "Upload verified and archived after HEAD reconciliation.",
            );
            Ok(())
        }
        ObjectStatus::TransitionNotEligible => {
            state.finish(
                id,
                JobPhase::Skipped,
                "Upload verified but the object stayed in its current class: the transition was not eligible.",
            );
            Ok(())
        }
        ObjectStatus::SkippedRemoteExisting => {
            state.finish(
                id,
                JobPhase::SkippedRemoteExisting,
                "Upload skipped: remote key already exists. Nothing was overwritten.",
            );
            Ok(())
        }
        ObjectStatus::CompleteUncertain | ObjectStatus::TransitionUncertain => {
            state.finish(
                id,
                JobPhase::NeedsAttention,
                "The provider outcome is ambiguous. Reconcile with HEAD later; no request was replayed.",
            );
            Ok(())
        }
        ObjectStatus::Pending | ObjectStatus::Uploading | ObjectStatus::TransitionPending => {
            Err(JobFailure::failed(format!(
                "The upload ended in non-terminal status {}; inspect the durable manifest.",
                report.status.as_str()
            )))
        }
        ObjectStatus::Failed | ObjectStatus::Aborted => Err(JobFailure::failed(
            "The engine reported a failed or aborted upload. Nothing was marked successful.",
        )),
    }
}

fn finish_transition(
    state: Arc<SharedState>,
    id: JobId,
    key: &ObjectKey,
    report: objport_core::TransitionReport,
) -> Result<(), JobFailure> {
    let class = report.class;
    match report.outcome {
        TransitionOutcome::Archived | TransitionOutcome::AlreadyArchived => {
            state.finish(
                id,
                JobPhase::Completed,
                format!(
                    "Upload verified and converted to {class} for {key} after HEAD reconciliation."
                ),
            );
            Ok(())
        }
        TransitionOutcome::NotEligible(reason) => {
            let detail = report
                .detail
                .as_deref()
                .map(|detail| format!(": {detail}"))
                .unwrap_or_default();
            state.finish(
                id,
                JobPhase::Skipped,
                format!(
                    "Upload verified; transition to {class} skipped ({}{detail}). The object stayed in its current class.",
                    reason.as_str()
                ),
            );
            Ok(())
        }
    }
}

fn map_engine_failure(
    state: &SharedState,
    id: JobId,
    key: &ObjectKey,
    error: CoreError,
) -> JobFailure {
    let kind = error.kind();
    let message = format!("Upload failed for {key}: {error}");
    let snapshot = state
        .lock_jobs()
        .get(&id)
        .map(|job| job.message.clone())
        .unwrap_or_default();
    let phase = phase_for_engine_failure(kind, &snapshot);
    let mut failure = match phase {
        JobPhase::Conflict => JobFailure::conflict(message),
        JobPhase::NeedsAttention => JobFailure::attention(message),
        JobPhase::SkippedRemoteExisting => JobFailure {
            phase,
            message,
            diagnostics: None,
        },
        _ => JobFailure::failed(message),
    };
    // A conflict is a terminal, non-retryable outcome. Keep the durable
    // manifest untouched and never re-dispatch Complete.
    if phase == JobPhase::Conflict {
        failure.message = format!(
            "Target object already exists with a foreign identity; nothing was overwritten. {}",
            failure.message
        );
    }
    failure
}

/// Map an engine error kind to a terminal queue phase. The manifest message is
/// used only to distinguish a durable manifest conflict from other manifest
/// errors; a remote-existing skip is always its own phase, never Conflict.
fn phase_for_engine_failure(kind: ErrorKind, manifest_message: &str) -> JobPhase {
    match kind {
        ErrorKind::Ambiguous => JobPhase::NeedsAttention,
        ErrorKind::SkippedRemoteExisting => JobPhase::SkippedRemoteExisting,
        ErrorKind::Manifest => {
            if manifest_message.contains("already exists")
                || manifest_message.contains("foreign identity")
            {
                JobPhase::Conflict
            } else {
                JobPhase::Failed
            }
        }
        ErrorKind::Integrity | ErrorKind::Capability => JobPhase::Failed,
        ErrorKind::InvalidInput | ErrorKind::Local | ErrorKind::Storage | ErrorKind::Locked => {
            JobPhase::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::jobs::queue::{JobPhase, UploadLifecycle};
    use objport_core::{ErrorKind, StorageClass};

    #[test]
    fn transition_target_is_required_for_convert_lifecycle() {
        assert_eq!(
            UploadLifecycle::StandardThenConvert {
                class: StorageClass::Archive
            }
            .requires_transition(),
            Some(StorageClass::Archive)
        );
        assert_eq!(UploadLifecycle::Standard.requires_transition(), None);
    }

    #[test]
    fn skipped_remote_existing_maps_to_its_own_terminal_phase() {
        let phase = super::phase_for_engine_failure(ErrorKind::SkippedRemoteExisting, "");
        assert_eq!(phase, JobPhase::SkippedRemoteExisting);
        assert_ne!(phase, JobPhase::Failed);
        assert_ne!(phase, JobPhase::Conflict);
        assert!(phase.is_terminal());
        assert!(phase.is_success());
        // The durable-manifest conflict mapper still reports a real conflict.
        assert_eq!(
            super::phase_for_engine_failure(ErrorKind::Manifest, "already exists and is not owned"),
            JobPhase::Conflict
        );
    }
}
