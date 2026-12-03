// SPDX-License-Identifier: Apache-2.0
//! Typed preflight plans for destructive, billable and remote actions.
//!
//! Plans are built against a frozen scope stamp and the exact objects the
//! operator saw. Apply re-checks that stamp, so a dialog cannot redirect
//! confirmed work to another target or prefix.
//!
//! All remote reads and writes use the core browser workflows:
//! `collect_directory`, `head_details`, `RestorePolicy`/`request_restore`,
//! `collect_fragments`, `download_object` and `delete_quiet`. The planner itself
//! is read-only. It charges no request fee; fees are labelled paper estimates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use objport_core::browser::{collect_directory, collect_fragments, BrowseStorageHandle};
use objport_core::object_actions::RestorePolicy;
use objport_core::{Engine, ObjectKey, ObjectStatus, StorageClass};

use crate::jobs::browse::{
    is_archive_class, relative_download_path, validate_action_key, validate_folder_key,
    BrowseCapabilities, BrowseObject, RestoreMode, RestoreState,
};
use crate::jobs::error::{PlanError, SubmitError};
use crate::jobs::local::DuplicatePolicy;
use crate::jobs::queue::SharedState;
use crate::jobs::scope::{key_under_prefix, ScopeStamp};

const MAX_PLAN_OBJECTS: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FragmentInfo {
    pub key: String,
    pub upload_id: String,
    pub initiated: Option<String>,
    pub storage_class: StorageClass,
}

/// Build typed, unconfirmed plans. The planner holds the core browse handle,
/// an optional upload engine (required only for app-owned class changes), and
/// the adapter capability set. It performs no mutation.
#[derive(Clone)]
pub struct ActionPlanner {
    storage: BrowseStorageHandle,
    engine: Option<Arc<Engine>>,
    capabilities: BrowseCapabilities,
    scope: ScopeStamp,
}

impl ActionPlanner {
    pub(crate) fn new(
        storage: BrowseStorageHandle,
        engine: Option<Arc<Engine>>,
        capabilities: BrowseCapabilities,
        scope: ScopeStamp,
    ) -> Self {
        Self {
            storage,
            engine,
            capabilities,
            scope,
        }
    }

    pub fn scope(&self) -> &ScopeStamp {
        &self.scope
    }

    pub fn capabilities(&self) -> &BrowseCapabilities {
        &self.capabilities
    }

    /// Preflight a delete. Files are confirmed with HEAD; selected folders are
    /// listed recursively. Missing objects are reported, never guessed.
    pub async fn plan_delete(&self, request: DeleteRequest) -> Result<DeletePlan, PlanError> {
        if request.keys.is_empty() {
            return Err(PlanError::Empty);
        }
        let mut objects = BTreeMap::<String, DeleteObject>::new();
        let mut missing = Vec::new();
        let mut skipped = Vec::new();
        for key in normalize_keys(request.keys.clone())? {
            self.require_in_scope(&key)?;
            let is_folder = validate_action_key(&key).map_err(PlanError::InvalidInput)?;
            if is_folder {
                if !request.recursive_folders {
                    skipped.push(PlanSkip {
                        key,
                        reason: "folder selection requires recursive confirmation".to_owned(),
                    });
                    continue;
                }
                let listed = self
                    .list_recursive(&key, MAX_PLAN_OBJECTS, true, &mut skipped)
                    .await?;
                for object in listed {
                    objects.entry(object.key.clone()).or_insert(DeleteObject {
                        key: object.key,
                        size: object.size,
                        class: object.class,
                        etag: object.etag,
                    });
                }
            } else {
                match self.head(&key).await? {
                    Some(head) => {
                        objects.insert(
                            key.clone(),
                            DeleteObject {
                                key,
                                size: head.size,
                                class: head.class,
                                etag: head.etag,
                            },
                        );
                    }
                    None => missing.push(key),
                }
            }
        }
        let objects: Vec<DeleteObject> = objects.into_values().collect();
        if objects.len() > MAX_PLAN_OBJECTS {
            return Err(PlanError::TooManyObjects {
                limit: MAX_PLAN_OBJECTS,
            });
        }
        let object_count = objects.len() as u64;
        Ok(DeletePlan {
            confirmed: false,
            scope: self.scope.clone(),
            objects,
            missing,
            skipped,
            fee: fee_estimate(object_count, "DeleteObject"),
        })
    }

    /// Preflight a restore. Class mode/day limits come from
    /// `objport_core::object_actions::RestorePolicy`; ongoing restores and
    /// already-restored objects are skipped, never re-submitted.
    pub async fn plan_restore(&self, request: RestoreRequest) -> Result<RestorePlan, PlanError> {
        if request.keys.is_empty() {
            return Err(PlanError::Empty);
        }
        let mut restorable = Vec::new();
        let mut skipped = Vec::new();
        let mut seen = BTreeSet::new();
        for key in normalize_keys(request.keys.clone())? {
            self.require_in_scope(&key)?;
            let is_folder = validate_action_key(&key).map_err(PlanError::InvalidInput)?;
            if is_folder {
                if !request.recursive_folders {
                    skipped.push(PlanSkip {
                        key,
                        reason: "folder selection requires recursive confirmation".to_owned(),
                    });
                    continue;
                }
                let listed = self
                    .list_recursive(&key, MAX_PLAN_OBJECTS, false, &mut skipped)
                    .await?;
                for object in listed {
                    self.restore_candidate(
                        object,
                        request.mode,
                        request.days,
                        &mut restorable,
                        &mut skipped,
                        &mut seen,
                    )?;
                }
            } else {
                match self.head(&key).await? {
                    Some(object) => {
                        self.restore_candidate(
                            object,
                            request.mode,
                            request.days,
                            &mut restorable,
                            &mut skipped,
                            &mut seen,
                        )?;
                    }
                    None => skipped.push(PlanSkip {
                        key,
                        reason: "object does not exist".to_owned(),
                    }),
                }
            }
        }
        if restorable.len() > MAX_PLAN_OBJECTS {
            return Err(PlanError::TooManyObjects {
                limit: MAX_PLAN_OBJECTS,
            });
        }
        let request_count = restorable.len() as u64;
        Ok(RestorePlan {
            confirmed: false,
            scope: self.scope.clone(),
            mode: request.mode,
            days: request.days,
            restorable,
            skipped,
            fee: fee_estimate(request_count, "RestoreObject"),
        })
    }

    /// Preflight an app-owned storage-class change. The upload engine is the
    /// authority: only a verified manifest row can be transitioned. Oversize,
    /// unsupported, unowned and already-target rows are skipped; there is no
    /// multipart-copy fallback.
    pub async fn plan_change_class(
        &self,
        request: ChangeClassRequest,
    ) -> Result<ChangeClassPlan, PlanError> {
        if request.keys.is_empty() {
            return Err(PlanError::Empty);
        }
        if request.target_class == StorageClass::Standard {
            return Err(PlanError::InvalidInput(
                "Standard is the upload class; it is not a transition target".into(),
            ));
        }
        let engine = self.engine.as_ref().ok_or_else(|| {
            PlanError::Unsupported(
                "class change requires the durable upload engine (app-owned objects only)".into(),
            )
        })?;
        if !self.capabilities.can_change_to(request.target_class) {
            return Err(PlanError::Unsupported(format!(
                "class change to {}",
                request.target_class
            )));
        }
        let max_bytes = self
            .capabilities
            .max_change_class_bytes
            .ok_or_else(|| PlanError::Unsupported("a conservative copy limit".into()))?;
        let mut moves = Vec::new();
        let mut skipped = Vec::new();
        let mut seen = BTreeSet::new();
        for key in normalize_keys(request.keys.clone())? {
            self.require_in_scope(&key)?;
            let is_folder = validate_action_key(&key).map_err(PlanError::InvalidInput)?;
            let candidates = if is_folder {
                if !request.recursive_folders {
                    skipped.push(PlanSkip {
                        key,
                        reason: "folder selection requires recursive confirmation".to_owned(),
                    });
                    continue;
                }
                self.list_recursive(&key, MAX_PLAN_OBJECTS, false, &mut skipped)
                    .await?
            } else {
                match self.head(&key).await? {
                    Some(object) => vec![object],
                    None => {
                        skipped.push(PlanSkip {
                            key,
                            reason: "object does not exist".to_owned(),
                        });
                        continue;
                    }
                }
            };
            for object in candidates {
                if !seen.insert(object.key.clone()) {
                    continue;
                }
                self.change_candidate(
                    object,
                    request.target_class,
                    max_bytes,
                    engine,
                    &mut moves,
                    &mut skipped,
                )
                .await?;
            }
        }
        if moves.len() > MAX_PLAN_OBJECTS {
            return Err(PlanError::TooManyObjects {
                limit: MAX_PLAN_OBJECTS,
            });
        }
        let move_count = moves.len() as u64;
        Ok(ChangeClassPlan {
            confirmed: false,
            scope: self.scope.clone(),
            target_class: request.target_class,
            max_bytes,
            moves,
            skipped,
            fee: fee_estimate(move_count, "CopyObject"),
        })
    }

    /// Plan a folder marker. Submission uses the adapter's idempotent
    /// `create_folder` operation; no object byte content is written here.
    pub async fn plan_create_folder(
        &self,
        request: CreateFolderRequest,
    ) -> Result<CreateFolderPlan, PlanError> {
        let key = normalize_folder_key(&request.key)?;
        self.require_in_scope(key.trim_end_matches('/'))?;
        if !self.capabilities.create_folder {
            return Err(PlanError::Unsupported("folder creation".into()));
        }
        Ok(CreateFolderPlan {
            confirmed: true,
            scope: self.scope.clone(),
            key,
            fee: fee_estimate(1, "PutObject"),
        })
    }

    /// List every incomplete multipart fragment under the prefix using core's
    /// dual-cursor collector. Cleaning fragments aborts uploads only.
    pub async fn plan_fragment_cleanup(
        &self,
        request: FragmentCleanupRequest,
    ) -> Result<FragmentCleanupPlan, PlanError> {
        if !self.capabilities.fragments {
            return Err(PlanError::Unsupported("multipart fragment listing".into()));
        }
        let prefix = normalize_list_prefix(&request.prefix)?;
        self.require_in_scope(prefix.trim_end_matches('/'))?;
        let entries = collect_fragments(self.storage.as_ref(), &prefix)
            .await
            .map_err(PlanError::Remote)?;
        let limit = request.max_fragments.max(1);
        if entries.len() > limit {
            return Err(PlanError::TooManyObjects { limit });
        }
        let mut fragments: Vec<FragmentInfo> = entries
            .into_iter()
            .map(|fragment| FragmentInfo {
                key: fragment.key.as_str().to_owned(),
                upload_id: fragment.upload_id,
                initiated: fragment.initiated,
                storage_class: fragment.storage_class.unwrap_or(StorageClass::Standard),
            })
            .collect();
        fragments.sort_by(|left, right| {
            left.key
                .cmp(&right.key)
                .then_with(|| left.upload_id.cmp(&right.upload_id))
        });
        let fragment_count = fragments.len() as u64;
        Ok(FragmentCleanupPlan {
            confirmed: false,
            scope: self.scope.clone(),
            fragments,
            fee: fee_estimate(fragment_count, "AbortMultipartUpload"),
        })
    }

    /// Plan a folder download. Entries preserve object keys relative to the
    /// requested prefix; existing local files are skipped or renamed. The core
    /// download workflow writes `<file>.part` with create-new, validates
    /// ETag/Content-Range/CRC64, and commits with a no-clobber hard link.
    pub async fn plan_download(&self, request: DownloadRequest) -> Result<DownloadPlan, PlanError> {
        let prefix = normalize_list_prefix(&request.prefix)?;
        self.require_in_scope(prefix.trim_end_matches('/'))?;
        if !self.capabilities.download {
            return Err(PlanError::Unsupported("download".into()));
        }
        if !request.destination_root.is_dir() {
            return Err(PlanError::InvalidInput(format!(
                "download destination is not a folder: {}",
                request.destination_root.display()
            )));
        }
        let mut skipped = Vec::new();
        let objects = self
            .list_recursive(&prefix, request.max_objects.max(1), false, &mut skipped)
            .await?;
        let mut physical = BTreeSet::<PathBuf>::new();
        let mut entries = Vec::new();
        for object in objects {
            if object.is_folder || object.key.ends_with('/') {
                continue;
            }
            if is_archive_class(object.class)
                && !matches!(object.restore, RestoreState::Restored { .. })
            {
                skipped.push(PlanSkip {
                    key: object.key,
                    reason: "archived object has no ready temporary copy; restore it first"
                        .to_owned(),
                });
                continue;
            }
            if !self.capabilities.download_sha256 && object.sha256.is_none() {
                // The core download path verifies CRC64, not SHA-256. A missing
                // SHA-256 is not a blocker; keep it explicit in the row.
            }
            let Some(relative) = relative_download_path(&object.key, prefix.trim_end_matches('/'))
            else {
                skipped.push(PlanSkip {
                    key: object.key,
                    reason: "object is outside the download prefix".to_owned(),
                });
                continue;
            };
            let mut destination = request.destination_root.join(&relative);
            if physical.contains(&destination) || destination.exists() {
                match request.duplicate_policy {
                    DuplicatePolicy::Skip => {
                        skipped.push(PlanSkip {
                            key: object.key,
                            reason: "local destination already exists or collides".to_owned(),
                        });
                        continue;
                    }
                    DuplicatePolicy::Rename => {
                        destination =
                            unique_destination(&request.destination_root, &relative, &physical);
                    }
                }
            }
            if !physical.insert(destination.clone()) {
                skipped.push(PlanSkip {
                    key: object.key,
                    reason: "local destination collides".to_owned(),
                });
                continue;
            }
            entries.push(DownloadEntry {
                key: object.key,
                size: object.size,
                class: object.class,
                sha256: object.sha256,
                etag: object.etag,
                relative_path: relative.to_string_lossy().replace('\\', "/"),
                destination,
            });
        }
        if entries.len() > MAX_PLAN_OBJECTS {
            return Err(PlanError::TooManyObjects {
                limit: MAX_PLAN_OBJECTS,
            });
        }
        Ok(DownloadPlan {
            scope: self.scope.clone(),
            prefix,
            destination_root: request.destination_root,
            entries,
            skipped,
        })
    }

    async fn head(&self, key: &str) -> Result<Option<BrowseObject>, PlanError> {
        let key = ObjectKey::new(key).map_err(PlanError::InvalidInput)?;
        match self.storage.head_details(&key).await {
            Ok(details) if details.key == key => Ok(Some(BrowseObject::from_details(details))),
            Ok(_) => Err(PlanError::InvalidInput(
                "HEAD returned a different key".into(),
            )),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(PlanError::Remote(error)),
        }
    }

    async fn list_recursive(
        &self,
        prefix: &str,
        limit: usize,
        include_folder_markers: bool,
        skipped: &mut Vec<PlanSkip>,
    ) -> Result<Vec<BrowseObject>, PlanError> {
        let page = collect_directory(self.storage.as_ref(), prefix, None)
            .await
            .map_err(PlanError::Remote)?;
        if !page.prefixes.is_empty() {
            return Err(PlanError::Unsupported(
                "recursive listing returned grouped prefixes".into(),
            ));
        }
        let mut objects = Vec::with_capacity(page.objects.len());
        let mut seen = BTreeSet::new();
        for object in page.objects {
            if !object.key.as_str().starts_with(prefix) {
                return Err(PlanError::OutsideScope(object.key.as_str().to_owned()));
            }
            if object.key.is_folder_marker() && !include_folder_markers {
                skipped.push(PlanSkip {
                    key: object.key.as_str().to_owned(),
                    reason: "folder marker is not an object for this action".to_owned(),
                });
                continue;
            }
            if !seen.insert(object.key.as_str().to_owned()) {
                return Err(PlanError::InvalidInput(
                    "directory listing repeated an object key".into(),
                ));
            }
            if !self.scope.prefix().is_empty()
                && !key_under_prefix(object.key.as_str(), self.scope.prefix())
            {
                return Err(PlanError::OutsideScope(object.key.as_str().to_owned()));
            }
            if objects.len() >= limit {
                return Err(PlanError::TooManyObjects { limit });
            }
            objects.push(BrowseObject::from_entry(object));
        }
        objects.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(objects)
    }

    async fn change_candidate(
        &self,
        object: BrowseObject,
        target: StorageClass,
        max_bytes: u64,
        engine: &Arc<Engine>,
        moves: &mut Vec<ClassMove>,
        skipped: &mut Vec<PlanSkip>,
    ) -> Result<(), PlanError> {
        if object.is_folder {
            return Ok(());
        }
        if is_archive_class(object.class) {
            skipped.push(PlanSkip {
                key: object.key,
                reason: "archive-class objects are not eligible for this class change".into(),
            });
            return Ok(());
        }
        let key = ObjectKey::new(&object.key).map_err(PlanError::InvalidInput)?;
        let snapshot = engine
            .snapshot_key(&key)
            .map_err(|error| PlanError::InvalidInput(error.to_string()))?;
        let Some(snapshot) = snapshot else {
            skipped.push(PlanSkip {
                key: object.key,
                reason: "not registered and verified by this application".to_owned(),
            });
            return Ok(());
        };
        if snapshot.status != ObjectStatus::Verified {
            skipped.push(PlanSkip {
                key: object.key,
                reason: format!(
                    "durable status {} is not eligible; only a verified app-owned object can change class",
                    snapshot.status.as_str()
                ),
            });
            return Ok(());
        }
        let from = snapshot.storage_class.unwrap_or(snapshot.desired_class);
        if from != object.class || snapshot.fingerprint.size != object.size {
            skipped.push(PlanSkip {
                key: object.key,
                reason: "remote class or size does not match the verified manifest".into(),
            });
            return Ok(());
        }
        if from == target {
            skipped.push(PlanSkip {
                key: object.key,
                reason: "object already has the selected class".to_owned(),
            });
            return Ok(());
        }
        if snapshot.fingerprint.size > max_bytes {
            skipped.push(PlanSkip {
                key: object.key,
                reason: format!(
                    "oversize: {} bytes exceeds the {max_bytes}-byte same-key copy limit; stays in {}",
                    snapshot.fingerprint.size, from
                ),
            });
            return Ok(());
        }
        let capabilities = engine
            .capabilities(&key, snapshot.fingerprint.size)
            .await
            .map_err(|error| {
                PlanError::InvalidInput(format!(
                    "could not read adapter class capabilities for {}: {error}",
                    object.key
                ))
            })?;
        let Some(transition) = capabilities.transition.as_ref() else {
            skipped.push(PlanSkip {
                key: object.key,
                reason: "adapter did not advertise a same-key transition capability".to_owned(),
            });
            return Ok(());
        };
        if !transition.same_key || !transition.classes.contains(&target) {
            skipped.push(PlanSkip {
                key: object.key,
                reason: format!("adapter does not support a same-key transition to {target}"),
            });
            return Ok(());
        }
        if transition
            .max_bytes
            .is_some_and(|limit| snapshot.fingerprint.size > limit)
        {
            skipped.push(PlanSkip {
                key: object.key,
                reason: format!(
                    "oversize: {} bytes exceeds the adapter transition limit",
                    snapshot.fingerprint.size
                ),
            });
            return Ok(());
        }
        moves.push(ClassMove {
            key: object.key,
            from,
            to: target,
            size: snapshot.fingerprint.size,
            etag: object.etag,
            sha256: object.sha256,
        });
        Ok(())
    }

    fn restore_candidate(
        &self,
        object: BrowseObject,
        mode: RestoreMode,
        days: u32,
        restorable: &mut Vec<RestoreCandidate>,
        skipped: &mut Vec<PlanSkip>,
        seen: &mut BTreeSet<String>,
    ) -> Result<(), PlanError> {
        if !seen.insert(object.key.clone()) {
            return Ok(());
        }
        if object.is_folder {
            return Ok(());
        }
        if !is_archive_class(object.class) {
            skipped.push(PlanSkip {
                key: object.key,
                reason: format!("{} does not require a restore", object.class),
            });
            return Ok(());
        }
        if !self.capabilities.can_restore_class(object.class) {
            skipped.push(PlanSkip {
                key: object.key,
                reason: format!(
                    "restore for {} is not supported by this adapter",
                    object.class
                ),
            });
            return Ok(());
        }
        match &object.restore {
            RestoreState::InProgress { .. } => {
                skipped.push(PlanSkip {
                    key: object.key,
                    reason: "restore already in progress; skipped rather than submitted again"
                        .to_owned(),
                });
                return Ok(());
            }
            RestoreState::Restored { .. } => {
                skipped.push(PlanSkip {
                    key: object.key,
                    reason: "object is already restored".to_owned(),
                });
                return Ok(());
            }
            RestoreState::Unknown(reason) => {
                skipped.push(PlanSkip {
                    key: object.key,
                    reason: format!("restore state is unknown: {reason}"),
                });
                return Ok(());
            }
            RestoreState::NotApplicable | RestoreState::NotRestored => {}
        }
        let policy = RestorePolicy::for_class(object.class).ok_or_else(|| {
            PlanError::Unsupported(format!("restore policy for {}", object.class))
        })?;
        policy
            .validate(days, mode.to_priority())
            .map_err(PlanError::Remote)?;
        restorable.push(RestoreCandidate {
            key: object.key,
            class: object.class,
        });
        Ok(())
    }

    fn require_in_scope(&self, key: &str) -> Result<(), PlanError> {
        if self.scope.prefix().is_empty() || key_under_prefix(key, self.scope.prefix()) {
            Ok(())
        } else {
            Err(PlanError::OutsideScope(key.to_owned()))
        }
    }
}

#[derive(Debug)]
pub struct DeleteRequest {
    pub keys: Vec<String>,
    pub recursive_folders: bool,
}

#[derive(Debug)]
pub struct RestoreRequest {
    pub keys: Vec<String>,
    pub recursive_folders: bool,
    pub mode: RestoreMode,
    pub days: u32,
}

#[derive(Debug)]
pub struct ChangeClassRequest {
    pub keys: Vec<String>,
    pub recursive_folders: bool,
    pub target_class: StorageClass,
}

#[derive(Debug)]
pub struct CreateFolderRequest {
    pub key: String,
}

#[derive(Debug)]
pub struct FragmentCleanupRequest {
    pub prefix: String,
    pub max_fragments: usize,
}

#[derive(Debug)]
pub struct DownloadRequest {
    pub prefix: String,
    pub destination_root: PathBuf,
    pub duplicate_policy: DuplicatePolicy,
    pub max_objects: usize,
}

impl Default for DownloadRequest {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            destination_root: PathBuf::new(),
            duplicate_policy: DuplicatePolicy::Skip,
            max_objects: MAX_PLAN_OBJECTS,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteObject {
    pub key: String,
    pub size: u64,
    pub class: StorageClass,
    pub etag: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanSkip {
    pub key: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FeeEstimate {
    pub requests: u64,
    /// `None` when the reference records no unit price for this operation.
    pub paper_fee_cny: Option<f64>,
    pub basis: String,
}

impl FeeEstimate {
    pub fn label(&self) -> String {
        match self.paper_fee_cny {
            Some(fee) => format!(
                "Paper estimate only, not a bill: {} request(s), CNY {fee:.6}. {}",
                self.requests, self.basis
            ),
            None => format!(
                "Request count only: {} request(s). {}",
                self.requests, self.basis
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeletePlan {
    confirmed: bool,
    scope: ScopeStamp,
    objects: Vec<DeleteObject>,
    missing: Vec<String>,
    skipped: Vec<PlanSkip>,
    fee: FeeEstimate,
}

impl DeletePlan {
    pub fn objects(&self) -> &[DeleteObject] {
        &self.objects
    }

    pub fn missing(&self) -> &[String] {
        &self.missing
    }

    pub fn skipped(&self) -> &[PlanSkip] {
        &self.skipped
    }

    pub fn fee(&self) -> &FeeEstimate {
        &self.fee
    }

    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn scope(&self) -> &ScopeStamp {
        &self.scope
    }

    pub fn confirm(mut self) -> Self {
        self.confirmed = true;
        self
    }

    pub(crate) fn validate_for_submit(&self, state: &SharedState) -> Result<(), SubmitError> {
        if !self.confirmed {
            return Err(SubmitError::Unconfirmed);
        }
        if !state.scope.matches(&self.scope) {
            return Err(SubmitError::StaleScope);
        }
        if self.objects.is_empty() {
            return Err(SubmitError::EmptyPlan);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreCandidate {
    pub key: String,
    pub class: StorageClass,
}

#[derive(Clone, Debug)]
pub struct RestorePlan {
    confirmed: bool,
    scope: ScopeStamp,
    pub mode: RestoreMode,
    pub days: u32,
    restorable: Vec<RestoreCandidate>,
    skipped: Vec<PlanSkip>,
    fee: FeeEstimate,
}

impl RestorePlan {
    pub fn restorable(&self) -> &[RestoreCandidate] {
        &self.restorable
    }

    pub fn skipped(&self) -> &[PlanSkip] {
        &self.skipped
    }

    pub fn fee(&self) -> &FeeEstimate {
        &self.fee
    }

    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn scope(&self) -> &ScopeStamp {
        &self.scope
    }

    pub fn confirm(mut self) -> Self {
        self.confirmed = true;
        self
    }

    pub(crate) fn validate_for_submit(&self, state: &SharedState) -> Result<(), SubmitError> {
        if !self.confirmed {
            return Err(SubmitError::Unconfirmed);
        }
        if !state.scope.matches(&self.scope) {
            return Err(SubmitError::StaleScope);
        }
        if self.restorable.is_empty() {
            return Err(SubmitError::EmptyPlan);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassMove {
    pub key: String,
    pub from: StorageClass,
    pub to: StorageClass,
    pub size: u64,
    pub etag: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ChangeClassPlan {
    confirmed: bool,
    scope: ScopeStamp,
    pub target_class: StorageClass,
    pub max_bytes: u64,
    moves: Vec<ClassMove>,
    skipped: Vec<PlanSkip>,
    fee: FeeEstimate,
}

impl ChangeClassPlan {
    pub fn moves(&self) -> &[ClassMove] {
        &self.moves
    }

    pub fn skipped(&self) -> &[PlanSkip] {
        &self.skipped
    }

    pub fn fee(&self) -> &FeeEstimate {
        &self.fee
    }

    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn scope(&self) -> &ScopeStamp {
        &self.scope
    }

    pub fn confirm(mut self) -> Self {
        self.confirmed = true;
        self
    }

    pub(crate) fn validate_for_submit(&self, state: &SharedState) -> Result<(), SubmitError> {
        if !self.confirmed {
            return Err(SubmitError::Unconfirmed);
        }
        if !state.scope.matches(&self.scope) {
            return Err(SubmitError::StaleScope);
        }
        if self.moves.is_empty() {
            return Err(SubmitError::EmptyPlan);
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct CreateFolderPlan {
    confirmed: bool,
    scope: ScopeStamp,
    key: String,
    fee: FeeEstimate,
}

impl CreateFolderPlan {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn fee(&self) -> &FeeEstimate {
        &self.fee
    }

    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn scope(&self) -> &ScopeStamp {
        &self.scope
    }

    pub fn confirm(mut self) -> Self {
        self.confirmed = true;
        self
    }

    pub(crate) fn validate_for_submit(&self, state: &SharedState) -> Result<(), SubmitError> {
        if !self.confirmed {
            return Err(SubmitError::Unconfirmed);
        }
        if !state.scope.matches(&self.scope) {
            return Err(SubmitError::StaleScope);
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct FragmentCleanupPlan {
    confirmed: bool,
    scope: ScopeStamp,
    fragments: Vec<FragmentInfo>,
    fee: FeeEstimate,
}

impl FragmentCleanupPlan {
    pub fn fragments(&self) -> &[FragmentInfo] {
        &self.fragments
    }

    pub fn fee(&self) -> &FeeEstimate {
        &self.fee
    }

    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn scope(&self) -> &ScopeStamp {
        &self.scope
    }

    pub fn confirm(mut self) -> Self {
        self.confirmed = true;
        self
    }

    pub(crate) fn validate_for_submit(&self, state: &SharedState) -> Result<(), SubmitError> {
        if !self.confirmed {
            return Err(SubmitError::Unconfirmed);
        }
        if !state.scope.matches(&self.scope) {
            return Err(SubmitError::StaleScope);
        }
        if self.fragments.is_empty() {
            return Err(SubmitError::EmptyPlan);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadEntry {
    pub key: String,
    pub size: u64,
    pub class: StorageClass,
    pub sha256: Option<String>,
    pub etag: Option<String>,
    pub relative_path: String,
    pub destination: PathBuf,
}

#[derive(Clone, Debug)]
pub struct DownloadPlan {
    pub(crate) scope: ScopeStamp,
    pub prefix: String,
    pub destination_root: PathBuf,
    pub(crate) entries: Vec<DownloadEntry>,
    skipped: Vec<PlanSkip>,
}

impl DownloadPlan {
    pub fn entries(&self) -> &[DownloadEntry] {
        &self.entries
    }

    pub fn skipped(&self) -> &[PlanSkip] {
        &self.skipped
    }

    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size).sum()
    }

    pub fn scope(&self) -> &ScopeStamp {
        &self.scope
    }
}

fn fee_estimate(requests: u64, operation: &str) -> FeeEstimate {
    let fee = requests as f64 / 10_000.0 * crate::estimate::STANDARD_PUT_CNY_PER_10K;
    FeeEstimate {
        requests,
        paper_fee_cny: Some(fee),
        basis: format!(
            "{operation} is a PUT-class request in the local Hangzhou reference; the actual bill may use the source-class rate. Excludes storage, retrieval, temporary copies, egress, minimum-storage charges and taxes."
        ),
    }
}

fn normalize_keys(keys: Vec<String>) -> Result<Vec<String>, PlanError> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    for key in keys {
        validate_action_key(&key).map_err(PlanError::InvalidInput)?;
        if seen.insert(key.clone()) {
            normalized.push(key);
        }
    }
    Ok(normalized)
}

fn normalize_folder_key(key: &str) -> Result<String, PlanError> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(PlanError::InvalidInput("folder name is empty".into()));
    }
    let with_slash = if trimmed.ends_with('/') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/")
    };
    validate_folder_key(&with_slash).map_err(PlanError::InvalidInput)?;
    Ok(with_slash)
}

fn normalize_list_prefix(prefix: &str) -> Result<String, PlanError> {
    if prefix.is_empty() {
        return Ok(String::new());
    }
    let base = prefix.strip_suffix('/').unwrap_or(prefix);
    crate::jobs::browse::validate_object_key(base).map_err(PlanError::InvalidInput)?;
    Ok(format!("{base}/"))
}

fn unique_destination(root: &Path, relative: &Path, physical: &BTreeSet<PathBuf>) -> PathBuf {
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let file_name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    let (stem, extension) = match file_name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (file_name, String::new()),
    };
    for number in 1..=u32::MAX {
        let candidate = root
            .join(parent)
            .join(format!("{stem} ({number}){extension}"));
        if !candidate.exists() && !physical.contains(&candidate) {
            return candidate;
        }
    }
    root.join(parent)
        .join(format!("{stem} (overflow){extension}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_estimate_is_labelled_but_never_a_bill() {
        let fee = fee_estimate(10_000, "DeleteObject");
        assert_eq!(fee.requests, 10_000);
        assert_eq!(fee.paper_fee_cny, Some(0.01));
        assert!(fee.label().contains("Paper estimate only, not a bill"));
    }

    #[test]
    fn folder_keys_are_normalized_with_trailing_slash() {
        assert_eq!(normalize_folder_key("photos/2024").unwrap(), "photos/2024/");
        assert!(normalize_folder_key("../x").is_err());
    }
}
