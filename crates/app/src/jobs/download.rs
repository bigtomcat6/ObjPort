// SPDX-License-Identifier: Apache-2.0
//! Download worker over `objport_core::download`.
//!
//! The core workflow owns the safety-critical parts: private `.part` staging,
//! identity-bound Range resume, ETag/Content-Range/length validation, CRC64/XZ
//! verification and an anchored no-clobber link. This worker only maps that
//! report into queue phases, propagates cooperative pause between objects and
//! records sanitized diagnostics.
//!
//! Pause is cooperative at a ranged-body chunk boundary. The worker wraps the
//! adapter's stream and, while the queue is paused, returns a transient
//! sentinel before the next provider chunk. The core's documented transient
//! path then syncs and keeps the identity-bound `.part`/`.part.meta` pair, so
//! a later attempt resumes with a validated Range from the staged length.
//! Nothing is published or renamed by this pause path. A pause that arrives
//! during the initial HEAD or response request becomes the same pause outcome
//! before any bytes are appended. A mismatched partial is refused and left
//! untouched for the user to remove; an integrity failure removes the staging
//! pair. This layer never claims a resumable partial it does not have.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::{future::Either, stream::StreamExt};
use objport_core::browser::{
    BrowseError, BrowseStorage, DeleteBatchResult, DirectoryPage, DownloadBody, DownloadResponse,
    DownloadStream, FragmentPage, ObjectDetails, RestoreOutcome, RestorePriority,
};
use objport_core::download::{
    download_object, DownloadError, DownloadRequest as CoreDownloadRequest,
};
use objport_core::{
    AbortRequest, CompleteRequest, CompletedMultipart, HeadObject, HeadRequest, InitiateRequest,
    InitiateResult, ListPartsPage, ListPartsRequest, ObjectKey, PrepareRequest, PreparedCreate,
    Storage, StorageError, Target, TransitionRequest, TransitionResult, UploadPartRequest,
    UploadedPart,
};

use crate::jobs::browse::{BrowseStorageHandle, Diagnostics};
use crate::jobs::queue::{DownloadSpec, JobFailure, JobId, JobPhase, SharedState};

/// Internal marker for the worker's cooperative pause. The detail contains no
/// secret and never reaches the queue as a failure: [`run_download`] maps it to
/// [`JobPhase::Paused`].
const PAUSE_ERROR_DETAIL: &str = "objport: operator pause before the next ranged chunk";

fn pause_error() -> BrowseError {
    BrowseError::transient(PAUSE_ERROR_DETAIL)
}

fn is_pause_outcome(error: &DownloadError) -> bool {
    matches!(
        error,
        DownloadError::Browse(error) if error.detail.as_deref() == Some(PAUSE_ERROR_DETAIL)
    )
}

pub(crate) async fn run_download(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    id: JobId,
    spec: DownloadSpec,
) -> Result<(), JobFailure> {
    if !state.scope.owns(&spec.scope) {
        return Err(JobFailure::failed(
            "The confirmed scope changed before the download started; nothing was downloaded.",
        ));
    }
    let key = ObjectKey::new(&spec.entry.key).map_err(|message| {
        JobFailure::failed(format!(
            "invalid confirmed key {}: {message}",
            spec.entry.key
        ))
    })?;
    let pause = state.pause_receiver();
    if state.paused.load(Ordering::SeqCst) {
        state.update(id, |job| {
            job.phase = JobPhase::Paused;
            job.message = "Paused before the download started".to_owned();
        });
        return Ok(());
    }
    state.update(id, |job| {
        job.phase = JobPhase::Downloading;
        job.bytes_total = spec.entry.size_bytes;
        job.message = format!("Downloading to {}", spec.destination_root.display());
    });
    let pausable = PausableBrowseStorage {
        inner: storage,
        pause,
    };
    let report = download_object(
        &pausable,
        CoreDownloadRequest {
            key: &key,
            relative_path: &spec.relative_path,
            destination_root: &spec.destination_root,
        },
    )
    .await;
    match report {
        Ok(report) => {
            state.update(id, |job| {
                job.bytes_done = report.bytes;
                job.bytes_total = report.bytes;
                job.phase = JobPhase::Finalizing;
                job.message = "CRC64 verified; committed without overwriting".to_owned();
            });
            state.finish(
                id,
                JobPhase::Completed,
                format!(
                    "Downloaded {} ({} bytes)",
                    report.path.display(),
                    report.bytes
                ),
            );
            Ok(())
        }
        Err(error) if is_pause_outcome(&error) => {
            // The sentinel is produced only before appending the next provider
            // chunk. Core has already synced the validated prefix and left the
            // identity-bound staging pair; no final name was published. The
            // queue's paused-spec flow re-dispatches this exact spec on resume.
            state.update(id, |job| {
                job.phase = JobPhase::Paused;
                job.message =
                    "Paused at a ranged-chunk boundary; the identity-bound .part (if any) will resume"
                        .to_owned();
            });
            Ok(())
        }
        Err(error) => {
            let (message, diagnostics) = download_failure(&error, &spec);
            if let Some(diagnostics) = diagnostics {
                state.log(
                    crate::jobs::log::JobLog::new(
                        crate::jobs::log::LogLevel::Error,
                        Some(id),
                        message.clone(),
                    )
                    .with_diagnostics(&diagnostics),
                );
            }
            let failure = if matches!(error, DownloadError::InvalidPartial { .. }) {
                // A partial that no longer matches the current identity is
                // never appended to or retried automatically; it needs a
                // human decision.
                JobFailure::attention(message)
            } else {
                JobFailure::failed(message)
            };
            Err(failure)
        }
    }
}

fn download_failure(error: &DownloadError, spec: &DownloadSpec) -> (String, Option<Diagnostics>) {
    match error {
        DownloadError::Browse(error) if error.is_transient() => (
            format!(
                "Download of {} was interrupted: {error}. Any staged prefix is kept for a \
                 validated resume; no destination file was created.",
                spec.entry.key
            ),
            Some(Diagnostics::from_browse_error(error)),
        ),
        DownloadError::Browse(error) => (
            format!(
                "Download of {} failed: {error}. Nothing was installed and no staged bytes were published.",
                spec.entry.key
            ),
            Some(Diagnostics::from_browse_error(error)),
        ),
        DownloadError::DestinationExists(path) => (
            format!(
                "The destination already exists; nothing was overwritten: {}",
                path.display()
            ),
            None,
        ),
        DownloadError::UnsafePath(detail) => (
            format!(
                "The planned destination path was unsafe; no request was sent: {detail}"
            ),
            None,
        ),
        DownloadError::InvalidPartial { path, detail } => (
            format!(
                "The staged partial for {} could not be used safely and was not appended to: \
                 {} ({detail}). If no other download is using that path, remove it before \
                 downloading again; it is never appended to automatically.",
                spec.entry.key,
                path.display()
            ),
            None,
        ),
        DownloadError::Local(error) => (
            format!(
                "Local file error while downloading {}: {error}. Nothing was installed.",
                spec.entry.key
            ),
            None,
        ),
    }
}

/// Wraps the adapter for one download attempt so the body stream can observe
/// the queue's pause signal at chunk boundaries. Every non-download operation
/// delegates unchanged; the download itself only gains a cooperative stop
/// point.
struct PausableBrowseStorage {
    inner: BrowseStorageHandle,
    pause: tokio::sync::watch::Receiver<bool>,
}

#[async_trait]
impl Storage for PausableBrowseStorage {
    fn target(&self) -> &Target {
        self.inner.target()
    }

    async fn prepare_create(
        &self,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        self.inner.prepare_create(request).await
    }

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        self.inner.initiate_multipart(request).await
    }

    async fn upload_part(
        &self,
        request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        self.inner.upload_part(request).await
    }

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        self.inner.list_parts(request).await
    }

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        self.inner.complete_multipart(request).await
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        self.inner.abort_multipart(request).await
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        self.inner.head_object(request).await
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        self.inner.copy_transition(request).await
    }
}

#[async_trait]
impl BrowseStorage for PausableBrowseStorage {
    async fn list_dir(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<DirectoryPage, BrowseError> {
        self.inner.list_dir(prefix, delimiter, cursor).await
    }

    async fn get_range(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadResponse, BrowseError> {
        self.inner.get_range(key, offset, etag).await
    }

    async fn get_range_stream(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadStream, BrowseError> {
        if *self.pause.borrow() {
            return Err(pause_error());
        }
        let stream = self.inner.get_range_stream(key, offset, etag).await?;
        Ok(DownloadStream {
            http_status: stream.http_status,
            etag: stream.etag,
            crc64_xz: stream.crc64_xz,
            content_length: stream.content_length,
            content_range: stream.content_range,
            object_size: stream.object_size,
            body: pause_aware_body(stream.body, self.pause.clone()),
        })
    }

    async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
        if *self.pause.borrow() {
            return Err(pause_error());
        }
        self.inner.head_details(key).await
    }

    async fn create_folder(&self, prefix: &str) -> Result<(), BrowseError> {
        self.inner.create_folder(prefix).await
    }

    async fn delete_object(&self, key: &ObjectKey) -> Result<(), BrowseError> {
        self.inner.delete_object(key).await
    }

    async fn delete_quiet(&self, keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError> {
        self.inner.delete_quiet(keys).await
    }

    async fn restore(
        &self,
        key: &ObjectKey,
        days: u32,
        priority: RestorePriority,
    ) -> Result<RestoreOutcome, BrowseError> {
        self.inner.restore(key, days, priority).await
    }

    async fn list_fragments(
        &self,
        prefix: &str,
        key_cursor: Option<&str>,
        upload_cursor: Option<&str>,
    ) -> Result<FragmentPage, BrowseError> {
        self.inner
            .list_fragments(prefix, key_cursor, upload_cursor)
            .await
    }

    async fn abort_fragment(&self, key: &ObjectKey, upload_id: &str) -> Result<(), BrowseError> {
        self.inner.abort_fragment(key, upload_id).await
    }
}

/// The queue pause signal races the provider stream. A pause returns one
/// transient sentinel before the next chunk is delivered; core's transient
/// path then keeps the already-synced, identity-bound staging pair. Delivering
/// no chunk here means no partially-written provider chunk is possible on the
/// pause path.
fn pause_aware_body(
    inner: DownloadBody,
    pause: tokio::sync::watch::Receiver<bool>,
) -> DownloadBody {
    enum Step {
        Item(Option<Result<Vec<u8>, BrowseError>>),
        Pause,
        SignalClosed,
    }

    Box::pin(futures_util::stream::unfold(
        (inner, pause),
        |(mut inner, mut pause)| async move {
            loop {
                let paused = *pause.borrow_and_update();
                if paused {
                    return Some((Err(pause_error()), (inner, pause)));
                }
                let step = {
                    let changed = Box::pin(pause.changed());
                    let next = Box::pin(inner.next());
                    // Poll the pause signal first so a pause that is already
                    // visible wins over one more buffered provider chunk.
                    match futures_util::future::select(changed, next).await {
                        Either::Left((result, _next)) => {
                            if result.is_err() {
                                Step::SignalClosed
                            } else {
                                Step::Pause
                            }
                        }
                        Either::Right((item, _changed)) => Step::Item(item),
                    }
                };
                match step {
                    Step::Item(Some(item)) => return Some((item, (inner, pause))),
                    Step::Item(None) => return None,
                    Step::Pause => continue,
                    Step::SignalClosed => {
                        // The queue owns the sender for this attempt's lifetime.
                        // If it still closes unexpectedly, finish the body
                        // without a pause race instead of spinning on a closed
                        // channel.
                        let item = inner.next().await;
                        return item.map(|item| (item, (inner, pause)));
                    }
                }
            }
        },
    ))
}

/// Keep the unused-import checker honest: these types are the trait bound
/// documentation for the function signature above.
#[allow(dead_code)]
fn _bounds(_storage: &dyn BrowseStorage) {}

#[cfg(test)]
#[path = "download_pause_tests.rs"]
mod download_pause_tests;
