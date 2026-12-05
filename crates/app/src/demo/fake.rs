// SPDX-License-Identifier: Apache-2.0
//! In-memory provider implementations for the developer demo.
//!
//! These types implement the real `objport_core` traits, but every value comes
//! from the synthetic [`DemoCatalog`]. They never construct an OSS client, read
//! the Keychain, or perform I/O outside the process.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use objport_core::browser::{
    BrowseError, BrowseStorage, Bucket, BucketPage, DeleteBatchResult, DeleteFailure,
    DirectoryPage, Discovery, DownloadResponse, FragmentEntry, FragmentPage, ObjectDetails,
    ObjectEntry, RestoreOutcome, RestorePriority, RestoreState,
};
use objport_core::{
    AbortRequest, Checksum, ChecksumAlgorithm, ChecksumSupport, CompleteRequest,
    CompletedMultipart, CreateEligibility, ExistingObject, HeadObject, HeadRequest,
    InitiateRequest, InitiateResult, ListPartsPage, ListPartsRequest, ObjectIdentity, ObjectKey,
    PartInfo, PortableMetadata, PrepareRequest, PreparedCreate, Storage, StorageCapabilities,
    StorageClass, StorageError, Target, TransitionCapability, TransitionRequest, TransitionResult,
    UploadPartRequest, UploadedPart,
};

use crate::connections::{ConnectionsProfile, ConnectionsStore, ConnectionsStoreError};
use crate::credentials::{CredentialError, CredentialStore, SecretString};
use crate::settings::{AppSettings, SettingsStore, SettingsStoreError};

use super::data::{
    DemoBucket, DemoCatalog, DemoLocale, DemoObject, DEMO_ACCESS_KEY_1, DEMO_ACCESS_KEY_2,
    DEMO_ACCESS_KEY_3, DEMO_SECRET_SENTINEL, MANY_DEMO,
};

const DEMO_PROVIDER: &str = "demo-oss";

/// Shared, mutable fixture state. One instance is held by [`super::DemoWorld`]
/// and shared by every discovery/browse/storage handle it creates.
pub struct DemoStore {
    catalog: DemoCatalog,
    page_size: usize,
    locale: DemoLocale,
    many_enabled: bool,
    state: Mutex<StoreState>,
}

struct StoreState {
    objects: BTreeMap<(String, String, String), DemoObject>,
    extra_folders: BTreeMap<(String, String), BTreeSet<String>>,
    fragments: BTreeMap<(String, String, String, String), super::DemoFragment>,
    uploads: BTreeMap<String, FakeUpload>,
    next_upload: u64,
    next_version: u64,
}

struct FakeUpload {
    account: String,
    bucket: String,
    key: String,
    class: StorageClass,
    #[allow(dead_code)]
    metadata: PortableMetadata,
    parts: BTreeMap<u32, UploadedPart>,
    data: BTreeMap<u32, Vec<u8>>,
}

impl DemoStore {
    pub fn new(
        catalog: DemoCatalog,
        page_size: usize,
        locale: DemoLocale,
        many_enabled: bool,
    ) -> Self {
        let mut objects = BTreeMap::new();
        let mut fragments = BTreeMap::new();
        let mut extra_folders = BTreeMap::new();
        for account in &catalog.accounts {
            for bucket in &account.buckets {
                extra_folders.insert(
                    (account.id.clone(), bucket.name.clone()),
                    bucket.folders().into_iter().collect::<BTreeSet<_>>(),
                );
                for object in bucket.objects() {
                    objects.insert(
                        (account.id.clone(), bucket.name.clone(), object.key.clone()),
                        object,
                    );
                }
                for fragment in &bucket.fragments {
                    fragments.insert(
                        (
                            account.id.clone(),
                            bucket.name.clone(),
                            fragment.key.clone(),
                            fragment.upload_id.clone(),
                        ),
                        fragment.clone(),
                    );
                }
            }
        }
        Self {
            catalog,
            page_size: page_size.max(1),
            locale,
            many_enabled,
            state: Mutex::new(StoreState {
                objects,
                extra_folders,
                fragments,
                uploads: BTreeMap::new(),
                next_upload: 0,
                next_version: 0,
            }),
        }
    }

    pub fn locale(&self) -> DemoLocale {
        self.locale
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn account_denied(&self, account: &str) -> bool {
        self.catalog
            .account(account)
            .is_some_and(|account| matches!(account.status, super::DemoConnectionStatus::Denied))
    }

    pub fn buckets(&self, account: &str) -> Option<Vec<DemoBucket>> {
        self.catalog.account(account).map(|account| {
            account
                .buckets
                .iter()
                .filter(|bucket| !matches!(bucket.origin, super::DemoBucketOrigin::Manual))
                .cloned()
                .collect()
        })
    }

    pub fn region(&self, account: &str, bucket: &str) -> Option<String> {
        self.catalog
            .bucket(account, bucket)
            .map(|bucket| bucket.region.clone())
    }

    pub fn objects_for(&self, account: &str, bucket: &str) -> Vec<DemoObject> {
        let state = self.state.lock().unwrap();
        let mut objects: Vec<DemoObject> = state
            .objects
            .iter()
            .filter(|((object_account, object_bucket, _), _)| {
                object_account == account && object_bucket == bucket
            })
            .map(|(_, object)| object.clone())
            .collect();
        drop(state);
        if self.many_enabled && bucket == MANY_DEMO {
            objects.extend(many_objects(&self.catalog, self.locale));
        }
        objects.sort_by(|left, right| left.key.cmp(&right.key));
        objects
    }

    pub fn list_dir(
        &self,
        account: &str,
        bucket: &str,
        prefix: &str,
        delimiter: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<DirectoryPage, BrowseError> {
        if self.account_denied(account) {
            return Err(BrowseError::permission_denied()
                .with_detail("demo account is denied ListObjects; this is synthetic"));
        }
        if self.catalog.bucket(account, bucket).is_none() {
            return Err(BrowseError::not_found("demo bucket does not exist"));
        }
        let normalized = normalize_prefix(prefix);
        let offset = parse_cursor(cursor)?;
        let objects = self.objects_for(account, bucket);
        let mut folder_names = BTreeSet::new();
        if let Some(known) = self
            .state
            .lock()
            .unwrap()
            .extra_folders
            .get(&(account.to_owned(), bucket.to_owned()))
            .cloned()
        {
            for folder in known {
                if folder == normalized || !folder.starts_with(&normalized) {
                    continue;
                }
                let rest = &folder[normalized.len()..];
                if let Some(index) = rest.find('/') {
                    folder_names.insert(format!("{normalized}{}/", &rest[..index]));
                }
            }
        }
        let mut entries: Vec<ObjectEntry> = Vec::new();
        for object in objects {
            let Some(relative) = object.key.strip_prefix(&normalized) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            if delimiter.is_some() {
                if let Some(index) = relative.find('/') {
                    folder_names.insert(format!("{normalized}{}/", &relative[..index]));
                    continue;
                }
            }
            entries.push(object_entry(&object));
        }
        let prefixes = folder_names.into_iter().collect::<Vec<_>>();
        let total = entries.len();
        let end = offset.saturating_add(self.page_size).min(total);
        let objects = if offset < total {
            entries.drain(offset..end).collect()
        } else {
            Vec::new()
        };
        let next = if end < total {
            Some(format!("demo-page-{end}"))
        } else {
            None
        };
        Ok(DirectoryPage {
            objects,
            prefixes: if offset == 0 { prefixes } else { Vec::new() },
            next,
        })
    }

    pub fn head_details(
        &self,
        account: &str,
        bucket: &str,
        key: &ObjectKey,
    ) -> Result<ObjectDetails, BrowseError> {
        let state = self.state.lock().unwrap();
        let object = state.objects.get(&(
            account.to_owned(),
            bucket.to_owned(),
            key.as_str().to_owned(),
        ));
        match object {
            Some(object) => Ok(object_details(object)),
            None if bucket == MANY_DEMO => many_object(&self.catalog, self.locale, key.as_str())
                .map(|object| object_details(&object))
                .ok_or_else(|| BrowseError::not_found("demo object not found")),
            None => Err(BrowseError::not_found("demo object not found")),
        }
    }

    pub fn mark_restore(&self, account: &str, bucket: &str, key: &ObjectKey, state: RestoreState) {
        if let Some(object) = self.state.lock().unwrap().objects.get_mut(&(
            account.to_owned(),
            bucket.to_owned(),
            key.as_str().to_owned(),
        )) {
            object.restore = Some(state);
        }
    }

    pub fn remove_object(&self, account: &str, bucket: &str, key: &ObjectKey) -> bool {
        self.state
            .lock()
            .unwrap()
            .objects
            .remove(&(
                account.to_owned(),
                bucket.to_owned(),
                key.as_str().to_owned(),
            ))
            .is_some()
    }

    pub fn create_folder(
        &self,
        account: &str,
        bucket: &str,
        prefix: &str,
    ) -> Result<(), BrowseError> {
        let prefix = normalize_prefix(prefix);
        if prefix.is_empty() {
            return Err(BrowseError::permanent("a folder prefix cannot be empty"));
        }
        self.state
            .lock()
            .unwrap()
            .extra_folders
            .entry((account.to_owned(), bucket.to_owned()))
            .or_default()
            .insert(prefix);
        Ok(())
    }

    pub fn fragments(
        &self,
        account: &str,
        bucket: &str,
        prefix: &str,
        key_cursor: Option<&str>,
        upload_cursor: Option<&str>,
    ) -> Result<FragmentPage, BrowseError> {
        let normalized = normalize_prefix(prefix);
        let state = self.state.lock().unwrap();
        let mut fragments: Vec<FragmentEntry> = state
            .fragments
            .iter()
            .filter(|((fragment_account, fragment_bucket, key, _), _)| {
                fragment_account == account
                    && fragment_bucket == bucket
                    && key.starts_with(&normalized)
            })
            .map(|(_, fragment)| FragmentEntry {
                key: ObjectKey::new(fragment.key.clone()).expect("fixture key is valid"),
                upload_id: fragment.upload_id.clone(),
                initiated: Some(fragment.initiated.clone()),
                storage_class: Some(fragment.class),
            })
            .collect();
        fragments.sort_by(|left, right| {
            (left.key.as_str(), left.upload_id.as_str())
                .cmp(&(right.key.as_str(), right.upload_id.as_str()))
        });
        if let Some(cursor) = key_cursor {
            fragments.retain(|fragment| fragment.key.as_str() >= cursor);
        }
        if let Some(cursor) = upload_cursor {
            fragments.retain(|fragment| fragment.upload_id.as_str() > cursor);
        }
        let end = self.page_size.min(fragments.len());
        fragments.truncate(end);
        let next_key = fragments
            .last()
            .map(|fragment| fragment.key.as_str().to_owned());
        let next_upload = fragments.last().map(|fragment| fragment.upload_id.clone());
        Ok(FragmentPage {
            fragments,
            next_key,
            next_upload,
        })
    }

    pub fn abort_fragment(
        &self,
        account: &str,
        bucket: &str,
        key: &ObjectKey,
        upload_id: &str,
    ) -> Result<(), BrowseError> {
        self.state
            .lock()
            .unwrap()
            .fragments
            .remove(&(
                account.to_owned(),
                bucket.to_owned(),
                key.as_str().to_owned(),
                upload_id.to_owned(),
            ))
            .map(|_| ())
            .ok_or_else(|| BrowseError::not_found("demo fragment not found"))
    }

    fn head_object(
        &self,
        account: &str,
        bucket: &str,
        key: &ObjectKey,
    ) -> Result<HeadObject, StorageError> {
        let state = self.state.lock().unwrap();
        if let Some(object) = state.objects.get(&(
            account.to_owned(),
            bucket.to_owned(),
            key.as_str().to_owned(),
        )) {
            return Ok(head_object(object));
        }
        drop(state);
        if self.many_enabled && bucket == MANY_DEMO {
            if let Some(object) = many_object(&self.catalog, self.locale, key.as_str()) {
                return Ok(head_object(&object));
            }
        }
        Err(StorageError::MissingObject {
            key: key.as_str().to_owned(),
        })
    }
}

fn object_entry(object: &DemoObject) -> ObjectEntry {
    ObjectEntry {
        key: ObjectKey::new(object.key.clone()).expect("fixture key is valid"),
        size: object.size_bytes,
        last_modified: Some(object.last_modified.clone()),
        etag: Some(object.etag.clone()),
        storage_class: object.class,
        restore: object.restore.clone(),
    }
}

fn object_details(object: &DemoObject) -> ObjectDetails {
    ObjectDetails {
        key: ObjectKey::new(object.key.clone()).expect("fixture key is valid"),
        size: object.size_bytes,
        etag: Some(object.etag.clone()),
        version_id: None,
        storage_class: object.class,
        crc64_xz: Some(Checksum::new(
            ChecksumAlgorithm::Crc64Xz,
            object.crc64_xz.clone(),
        )),
        sha256: object
            .sha256
            .clone()
            .map(|value| Checksum::new(ChecksumAlgorithm::Sha256, value)),
        last_modified: Some(object.last_modified.clone()),
        metadata: BTreeMap::new(),
        restore: object.restore.clone(),
    }
}

fn head_object(object: &DemoObject) -> HeadObject {
    HeadObject {
        key: ObjectKey::new(object.key.clone()).expect("fixture key is valid"),
        size: object.size_bytes,
        class: object.class,
        identity: ObjectIdentity {
            etag: Some(object.etag.clone()),
            version_id: None,
        },
        sha256: object
            .sha256
            .clone()
            .map(|value| Checksum::new(ChecksumAlgorithm::Sha256, value)),
        crc64_xz: Some(Checksum::new(
            ChecksumAlgorithm::Crc64Xz,
            object.crc64_xz.clone(),
        )),
        attempt_token: Some("demo-attempt".to_owned()),
        last_modified: Some(object.last_modified.clone()),
    }
}

fn normalize_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim_start_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.ends_with('/') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/")
    }
}

fn parse_cursor(cursor: Option<&str>) -> Result<usize, BrowseError> {
    match cursor {
        None => Ok(0),
        Some(value) => value
            .strip_prefix("demo-page-")
            .and_then(|value| value.parse::<usize>().ok())
            .ok_or_else(|| BrowseError::permanent("invalid demo listing cursor")),
    }
}

/// Deterministic 1,001-object synthetic folder. It is generated on demand so
/// the initial fixture stays small; listing still paginates exactly.
fn many_objects(catalog: &DemoCatalog, locale: DemoLocale) -> Vec<DemoObject> {
    let _ = (catalog, locale);
    (0..1001)
        .map(|index| {
            let key = format!("many/object-{index:04}.bin");
            DemoObject {
                key: key.clone(),
                display: super::DemoLabel::new(key.clone(), key.clone()),
                size_bytes: 1_024 + index as u64,
                class: if index % 7 == 0 {
                    StorageClass::DeepColdArchive
                } else {
                    StorageClass::Standard
                },
                restore: None,
                last_modified: format!("2026-11-{:02} 12:00", 1 + (index % 28)),
                etag: format!("demo-etag-many-{index:04}"),
                crc64_xz: format!("demo-crc64-many-{index:04}"),
                sha256: None,
                local: super::DemoLocalState::NotLocal,
                note: None,
                tone: super::DemoTone::Muted,
            }
        })
        .collect()
}

fn many_object(catalog: &DemoCatalog, locale: DemoLocale, key: &str) -> Option<DemoObject> {
    many_objects(catalog, locale)
        .into_iter()
        .find(|object| object.key == key)
}

/// Account-scoped bucket discovery over the synthetic accounts.
pub struct DemoDiscovery {
    store: Arc<DemoStore>,
    account: String,
    locale: DemoLocale,
}

impl DemoDiscovery {
    pub fn new(store: Arc<DemoStore>, account: String, locale: DemoLocale) -> Self {
        Self {
            store,
            account,
            locale,
        }
    }

    fn page(&self, cursor: Option<&str>) -> Result<BucketPage, BrowseError> {
        if self.store.account_denied(&self.account) {
            let detail = self
                .store
                .catalog
                .account(&self.account)
                .and_then(|account| account.status_detail.clone())
                .map(|label| label.text(self.locale).to_owned())
                .unwrap_or_else(|| "demo discovery denied".to_owned());
            return Err(BrowseError::permission_denied().with_detail(detail));
        }
        let buckets = self
            .store
            .buckets(&self.account)
            .ok_or_else(|| BrowseError::not_found("demo account not found"))?;
        let offset = parse_cursor(cursor)?;
        let end = offset
            .saturating_add(self.store.page_size())
            .min(buckets.len());
        let page = buckets
            .get(offset..end)
            .unwrap_or_default()
            .iter()
            .map(|bucket| Bucket {
                name: bucket.name.clone(),
                region: bucket.region.clone(),
            })
            .collect();
        let next = if end < buckets.len() {
            Some(format!("demo-page-{end}"))
        } else {
            None
        };
        Ok(BucketPage {
            buckets: page,
            next,
        })
    }
}

#[async_trait]
impl Discovery for DemoDiscovery {
    async fn list_buckets(&self, cursor: Option<&str>) -> Result<BucketPage, BrowseError> {
        self.page(cursor)
    }

    fn browse_target(&self, bucket: &Bucket) -> Result<Target, BrowseError> {
        if self.store.account_denied(&self.account) {
            return Err(BrowseError::permission_denied());
        }
        if !self
            .store
            .catalog
            .account(&self.account)
            .is_some_and(|account| {
                account.buckets.iter().any(|candidate| {
                    candidate.name == bucket.name && candidate.region == bucket.region
                })
            })
        {
            return Err(BrowseError::not_found("demo bucket is not in this account"));
        }
        Target::new(DEMO_PROVIDER, &bucket.name, &bucket.region).map_err(BrowseError::permanent)
    }
}

/// Target-scoped fake storage implementing both upload and browse contracts.
pub struct DemoStorage {
    target: Target,
    account: String,
    bucket: String,
    store: Arc<DemoStore>,
}

impl DemoStorage {
    pub fn new(
        store: Arc<DemoStore>,
        account: impl Into<String>,
        bucket: impl Into<String>,
    ) -> Result<Self, String> {
        let account = account.into();
        let bucket = bucket.into();
        let region = store
            .region(&account, &bucket)
            .unwrap_or_else(|| "demo-region".to_owned());
        let target = Target::new(DEMO_PROVIDER, bucket.clone(), region)?;
        Ok(Self {
            target,
            account,
            bucket,
            store,
        })
    }

    fn capabilities() -> StorageCapabilities {
        StorageCapabilities {
            create_only: true,
            checksums: ChecksumSupport {
                sha256_metadata: true,
                crc64_xz: true,
            },
            direct_classes: vec![StorageClass::Standard],
            transition: Some(TransitionCapability {
                same_key: true,
                classes: vec![
                    StorageClass::Archive,
                    StorageClass::ColdArchive,
                    StorageClass::DeepColdArchive,
                ],
                max_bytes: Some(crate::settings::ARCHIVE_COPY_MAX_BYTES),
            }),
        }
    }
}

#[async_trait]
impl Storage for DemoStorage {
    fn target(&self) -> &Target {
        &self.target
    }

    async fn prepare_create(
        &self,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        let existing = match self
            .store
            .head_object(&self.account, &self.bucket, request.key)
        {
            Ok(head) => ExistingObject::Present(head),
            Err(StorageError::MissingObject { .. }) => ExistingObject::Missing,
            Err(error) => return Err(error),
        };
        Ok(PreparedCreate {
            existing,
            capabilities: Self::capabilities(),
            eligibility: CreateEligibility::Eligible,
        })
    }

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        let mut state = self.store.state.lock().unwrap();
        state.next_upload += 1;
        let upload_id = format!("demo-upload-{}", state.next_upload);
        state.uploads.insert(
            upload_id.clone(),
            FakeUpload {
                account: self.account.clone(),
                bucket: self.bucket.clone(),
                key: request.key.as_str().to_owned(),
                class: request.class,
                metadata: request.metadata.clone(),
                parts: BTreeMap::new(),
                data: BTreeMap::new(),
            },
        );
        Ok(InitiateResult { upload_id })
    }

    async fn upload_part(
        &self,
        request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        let mut state = self.store.state.lock().unwrap();
        let upload = state.uploads.get_mut(request.upload_id).ok_or_else(|| {
            StorageError::MissingUpload {
                upload_id: request.upload_id.to_owned(),
            }
        })?;
        let part = UploadedPart {
            number: request.number,
            size: request.data.len() as u64,
            checksum: Some(Checksum::crc64_xz(request.data)),
            opaque: Some(format!(
                "demo-part-{}-{}",
                request.number,
                request.data.len()
            )),
        };
        upload.parts.insert(request.number, part.clone());
        upload.data.insert(request.number, request.data.to_vec());
        Ok(part)
    }

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        let marker = request.marker.unwrap_or(0);
        let state = self.store.state.lock().unwrap();
        let upload =
            state
                .uploads
                .get(request.upload_id)
                .ok_or_else(|| StorageError::MissingUpload {
                    upload_id: request.upload_id.to_owned(),
                })?;
        Ok(ListPartsPage {
            parts: upload
                .parts
                .iter()
                .filter(|(number, _)| **number > marker)
                .map(|(number, part)| PartInfo {
                    number: *number,
                    size: part.size,
                    checksum: part.checksum.clone(),
                    opaque: part.opaque.clone(),
                })
                .collect(),
            next_marker: None,
        })
    }

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        if !request.create_only {
            return Err(StorageError::Unsupported {
                message: "demo only performs create-only completion".to_owned(),
            });
        }
        let mut state = self.store.state.lock().unwrap();
        if state.objects.contains_key(&(
            self.account.clone(),
            self.bucket.clone(),
            request.key.as_str().to_owned(),
        )) {
            return Err(StorageError::AlreadyExists {
                key: request.key.as_str().to_owned(),
            });
        }
        let upload =
            state
                .uploads
                .get(request.upload_id)
                .ok_or_else(|| StorageError::MissingUpload {
                    upload_id: request.upload_id.to_owned(),
                })?;
        if upload.parts.len() != request.parts.len() {
            return Err(StorageError::Conflict {
                message: "demo part count mismatch".to_owned(),
            });
        }
        let mut data = Vec::new();
        for part in request.parts {
            let stored = upload
                .parts
                .get(&part.number)
                .ok_or_else(|| StorageError::Conflict {
                    message: format!("demo part {} is missing", part.number),
                })?;
            if stored.size != part.size || stored.opaque != part.opaque {
                return Err(StorageError::Conflict {
                    message: format!("demo part {} identity mismatch", part.number),
                });
            }
            data.extend(upload.data.get(&part.number).into_iter().flatten());
        }
        let class = upload.class;
        let key = upload.key.clone();
        let account = upload.account.clone();
        let bucket = upload.bucket.clone();
        let sha = Checksum::sha256(&data);
        let crc = Checksum::crc64_xz(&data);
        let version = state.next_version + 1;
        state.next_version = version;
        let object = DemoObject {
            key: key.clone(),
            display: super::DemoLabel::new(key.clone(), key.clone()),
            size_bytes: data.len() as u64,
            class,
            restore: None,
            last_modified: "2026-12-03 15:00".to_owned(),
            etag: format!("demo-uploaded-etag-{version}"),
            crc64_xz: crc.value().to_owned(),
            sha256: Some(sha.value().to_owned()),
            local: super::DemoLocalState::Uploaded,
            note: None,
            tone: super::DemoTone::Muted,
        };
        state.objects.insert((account, bucket, key.clone()), object);
        state.uploads.remove(request.upload_id);
        Ok(CompletedMultipart {
            identity: ObjectIdentity {
                etag: Some(format!("demo-uploaded-etag-{version}")),
                version_id: Some(format!("demo-v{version}")),
            },
        })
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        self.store
            .state
            .lock()
            .unwrap()
            .uploads
            .remove(request.upload_id);
        Ok(())
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        self.store
            .head_object(&self.account, &self.bucket, request.key)
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        let mut state = self.store.state.lock().unwrap();
        let version = state.next_version + 1;
        state.next_version = version;
        let object = state
            .objects
            .get_mut(&(
                self.account.clone(),
                self.bucket.clone(),
                request.key.as_str().to_owned(),
            ))
            .ok_or_else(|| StorageError::MissingObject {
                key: request.key.as_str().to_owned(),
            })?;
        if let Some(expected) = request.expected.etag.as_deref() {
            if object.etag != expected {
                return Err(StorageError::Conflict {
                    message: "demo copy source identity changed".to_owned(),
                });
            }
        }
        object.class = request.class;
        object.etag = format!("demo-copy-etag-{version}");
        object.restore = match request.class {
            StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive => {
                Some(RestoreState::Unrestored)
            }
            _ => None,
        };
        Ok(TransitionResult {
            identity: ObjectIdentity {
                etag: Some(object.etag.clone()),
                version_id: Some(format!("demo-copy-{version}")),
            },
        })
    }
}

#[async_trait]
impl BrowseStorage for DemoStorage {
    async fn list_dir(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<DirectoryPage, BrowseError> {
        self.store
            .list_dir(&self.account, &self.bucket, prefix, delimiter, cursor)
    }

    async fn get_range(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadResponse, BrowseError> {
        let details = self.store.head_details(&self.account, &self.bucket, key)?;
        if details.etag.as_deref() != Some(etag) {
            return Err(BrowseError::permanent("demo ETag changed"));
        }
        let remaining = details.size.saturating_sub(offset);
        let length = remaining.min(1024 * 1024) as usize;
        let data = vec![0u8; length];
        Ok(DownloadResponse {
            crc64_xz: Some(Checksum::crc64_xz(&data)),
            etag: etag.to_owned(),
            content_length: data.len() as u64,
            content_range: (offset > 0).then(|| {
                format!(
                    "bytes {}-{}/{}",
                    offset,
                    offset + data.len() as u64 - 1,
                    details.size
                )
            }),
            object_size: Some(details.size),
            data,
        })
    }

    async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
        self.store.head_details(&self.account, &self.bucket, key)
    }

    async fn create_folder(&self, prefix: &str) -> Result<(), BrowseError> {
        self.store
            .create_folder(&self.account, &self.bucket, prefix)
    }

    async fn delete_object(&self, key: &ObjectKey) -> Result<(), BrowseError> {
        if self.store.remove_object(&self.account, &self.bucket, key) {
            Ok(())
        } else {
            Err(BrowseError::not_found("demo object not found"))
        }
    }

    async fn delete_quiet(&self, keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError> {
        let mut result = DeleteBatchResult::default();
        for key in keys {
            if self.store.remove_object(&self.account, &self.bucket, key) {
                result.confirmed.push(key.clone());
            } else {
                result.failed.push(DeleteFailure {
                    key: key.clone(),
                    error: BrowseError::not_found("demo object not found"),
                });
            }
        }
        Ok(result)
    }

    async fn restore(
        &self,
        key: &ObjectKey,
        _days: u32,
        _priority: RestorePriority,
    ) -> Result<RestoreOutcome, BrowseError> {
        let details = self.store.head_details(&self.account, &self.bucket, key)?;
        match &details.restore {
            Some(RestoreState::Ready { expiry }) => Ok(RestoreOutcome::AlreadyRestored {
                expiry: expiry.clone(),
            }),
            Some(RestoreState::Pending) => Ok(RestoreOutcome::SkippedOngoing),
            _ if matches!(
                details.storage_class,
                StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive
            ) =>
            {
                self.store
                    .mark_restore(&self.account, &self.bucket, key, RestoreState::Pending);
                Ok(RestoreOutcome::Initiated)
            }
            _ => Err(BrowseError::unsupported(
                "demo only restores archive-class objects",
            )),
        }
    }

    async fn list_fragments(
        &self,
        prefix: &str,
        key_cursor: Option<&str>,
        upload_cursor: Option<&str>,
    ) -> Result<FragmentPage, BrowseError> {
        self.store.fragments(
            &self.account,
            &self.bucket,
            prefix,
            key_cursor,
            upload_cursor,
        )
    }

    async fn abort_fragment(&self, key: &ObjectKey, upload_id: &str) -> Result<(), BrowseError> {
        self.store
            .abort_fragment(&self.account, &self.bucket, key, upload_id)
    }
}

/// In-memory credential store. It is seeded only with visibly synthetic
/// placeholder secrets and never calls the security framework.
pub struct DemoCredentialStore {
    secrets: Mutex<BTreeMap<String, String>>,
}

impl DemoCredentialStore {
    pub fn new() -> Self {
        let mut secrets = BTreeMap::new();
        for key in [DEMO_ACCESS_KEY_1, DEMO_ACCESS_KEY_2, DEMO_ACCESS_KEY_3] {
            secrets.insert(key.to_owned(), DEMO_SECRET_SENTINEL.to_owned());
        }
        Self {
            secrets: Mutex::new(secrets),
        }
    }

    /// No synthetic secret at all, used by the zero-connection first-run
    /// scenario so it cannot imply a saved account.
    pub fn empty() -> Self {
        Self {
            secrets: Mutex::new(BTreeMap::new()),
        }
    }
}

impl Default for DemoCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialStore for DemoCredentialStore {
    fn load(&self, access_key_id: &str) -> Result<Option<SecretString>, CredentialError> {
        Ok(self
            .secrets
            .lock()
            .unwrap()
            .get(access_key_id)
            .map(|secret| SecretString::new(secret.clone())))
    }

    fn save(&self, access_key_id: &str, secret: &SecretString) -> Result<(), CredentialError> {
        self.secrets
            .lock()
            .unwrap()
            .insert(access_key_id.to_owned(), secret.expose_secret().to_owned());
        Ok(())
    }

    fn delete(&self, access_key_id: &str) -> Result<bool, CredentialError> {
        Ok(self.secrets.lock().unwrap().remove(access_key_id).is_some())
    }

    fn is_available(&self) -> bool {
        true
    }

    fn backend_name(&self) -> &'static str {
        "Demo memory (no Keychain)"
    }
}

/// In-memory connection profile store used by [`super::DemoWorld::connections_settings`].
pub struct DemoConnectionsStore {
    profile: Mutex<ConnectionsProfile>,
}

impl DemoConnectionsStore {
    pub fn new(profile: ConnectionsProfile) -> Self {
        Self {
            profile: Mutex::new(profile),
        }
    }
}

impl ConnectionsStore for DemoConnectionsStore {
    fn load(&self) -> Result<Option<ConnectionsProfile>, ConnectionsStoreError> {
        Ok(Some(self.profile.lock().unwrap().clone()))
    }

    fn save(&self, profile: &ConnectionsProfile) -> Result<(), ConnectionsStoreError> {
        self.profile.lock().unwrap().clone_from(profile);
        Ok(())
    }
}

/// In-memory settings store. This exists only for callers that already accept a
/// `Box<dyn SettingsStore>`; `launch_with` still takes the temp-file path.
pub struct DemoMemorySettingsStore {
    settings: Mutex<AppSettings>,
}

impl DemoMemorySettingsStore {
    pub fn new(settings: AppSettings) -> Self {
        Self {
            settings: Mutex::new(settings),
        }
    }
}

impl SettingsStore for DemoMemorySettingsStore {
    fn load(&self) -> Result<Option<AppSettings>, SettingsStoreError> {
        Ok(Some(self.settings.lock().unwrap().clone()))
    }

    fn save(&self, settings: &AppSettings) -> Result<(), SettingsStoreError> {
        self.settings.lock().unwrap().clone_from(settings);
        Ok(())
    }
}
