// SPDX-License-Identifier: Apache-2.0
//! Pure browser state for the ObjPort object browser.
//!
//! This module is deliberately independent of GPUI, of any async runtime and
//! of any storage adapter. It owns the operator-facing browsing model:
//! connections, buckets, lazily loaded folders, tabs, breadcrumb sibling
//! menus, selection, the prefix filter, object rows and the inspector.
//!
//! All cloud interaction is expressed as small request/job values. The UI
//! driver calls the matching `objport_core::browser` trait method and feeds the
//! result back into [`BrowserState`]. Every job carries a token, so a result
//! from an invalidated folder or a superseded page can never repaint newer
//! state.
//!
//! The two async helpers at the bottom of this module are the only code that
//! calls the core browsing traits directly; they perform no caching and no
//! rendering.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::ops::Range;

use objport_core::browser::{
    BrowseError, BrowseErrorKind, BrowseStorage, BucketPage, DirectoryPage, Discovery,
    ObjectDetails, ObjectEntry, RestoreState,
};
use objport_core::{ObjectKey, StorageClass};

/// Default number of concurrent archive `HEAD` requests the state hands out.
pub const DEFAULT_HEAD_CONCURRENCY: usize = 4;

// ---------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------

/// Durable, caller-owned connection identifier.
///
/// The string is the identity; labels and credentials can change without
/// changing it. Nothing in this module derives it from a secret.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnectionId(String);

impl ConnectionId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConnectionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Bucket identity: connection + bucket name + region.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BucketId {
    connection: ConnectionId,
    name: String,
    region: String,
}

impl BucketId {
    pub fn new(
        connection: ConnectionId,
        name: impl Into<String>,
        region: impl Into<String>,
    ) -> Self {
        Self {
            connection,
            name: name.into(),
            region: region.into(),
        }
    }

    pub fn connection(&self) -> &ConnectionId {
        &self.connection
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// Stable string form for persistence and logs.
    pub fn stable_key(&self) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}",
            self.connection.as_str(),
            self.name,
            self.region
        )
    }
}

impl fmt::Display for BucketId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.name, self.region)
    }
}

/// A directory location inside one bucket.
///
/// The prefix is normalized once: `""` at the bucket root, otherwise it has no
/// leading slash and exactly one trailing slash. The root is the bucket
/// itself, not a synthetic folder row.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FolderId {
    bucket: BucketId,
    prefix: String,
}

impl FolderId {
    pub fn root(bucket: BucketId) -> Self {
        Self {
            bucket,
            prefix: String::new(),
        }
    }

    pub fn new(bucket: BucketId, prefix: impl AsRef<str>) -> Self {
        Self {
            bucket,
            prefix: normalize_prefix(prefix.as_ref()),
        }
    }

    pub fn bucket(&self) -> &BucketId {
        &self.bucket
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn is_root(&self) -> bool {
        self.prefix.is_empty()
    }

    /// Last path segment, or the bucket name at the root.
    pub fn name(&self) -> &str {
        self.prefix
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.bucket.name())
    }

    /// Parent folder; `None` for the bucket root.
    pub fn parent(&self) -> Option<Self> {
        if self.prefix.is_empty() {
            return None;
        }
        let trimmed = self.prefix.trim_end_matches('/');
        let cut = trimmed.rfind('/').map(|index| index + 1).unwrap_or(0);
        Some(Self {
            bucket: self.bucket.clone(),
            prefix: trimmed[..cut].to_owned(),
        })
    }

    /// Root through parent, excluding this folder.
    pub fn ancestors(&self) -> Vec<Self> {
        let mut chain = Vec::new();
        let mut current = self.parent();
        while let Some(folder) = current {
            current = folder.parent();
            chain.push(folder);
        }
        chain.reverse();
        chain
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.prefix
            .trim_end_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty())
    }
}

impl fmt::Display for FolderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.prefix.is_empty() {
            write!(formatter, "{}/", self.bucket.name)
        } else {
            write!(formatter, "{}/{}", self.bucket.name, self.prefix)
        }
    }
}

/// Opaque tab handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(u64);

impl TabId {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Identity of one selectable list row.
///
/// Object rows use the full key; folder rows use the full folder prefix.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RowId {
    Folder(String),
    Object(String),
}

impl RowId {
    pub fn folder(prefix: impl Into<String>) -> Self {
        Self::Folder(prefix.into())
    }

    pub fn object(key: &ObjectKey) -> Self {
        Self::Object(key.as_str().to_owned())
    }

    pub fn as_object_key(&self) -> Option<&str> {
        match self {
            Self::Object(key) => Some(key),
            Self::Folder(_) => None,
        }
    }

    pub fn as_folder_prefix(&self) -> Option<&str> {
        match self {
            Self::Folder(prefix) => Some(prefix),
            Self::Object(_) => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Small public model types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserError {
    UnknownConnection(ConnectionId),
    UnknownBucket(BucketId),
    DuplicateBucket(BucketId),
    InvalidBucket(String),
}

impl fmt::Display for BrowserError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownConnection(id) => write!(formatter, "unknown connection {id}"),
            Self::UnknownBucket(id) => write!(formatter, "unknown bucket {id}"),
            Self::DuplicateBucket(id) => write!(formatter, "bucket {id} is already listed"),
            Self::InvalidBucket(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for BrowserError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryFailure {
    /// Originating diagnostic type from the browse layer.
    pub kind: BrowseErrorKind,
    pub request_id: Option<String>,
    pub error_code: Option<String>,
    /// Sanitized OSS service `Code`, retained alongside `RequestId`/`EC`.
    pub service_code: Option<String>,
    /// Sanitized OSS `HostId` diagnostic.
    pub host_id: Option<String>,
    /// A caller-supplied, already-localized explanation (demo fixtures).
    pub message: Option<String>,
}

impl DiscoveryFailure {
    pub fn from_error(error: &BrowseError) -> Self {
        Self {
            kind: error.kind.clone(),
            request_id: error.request_id.clone(),
            error_code: error.error_code.clone(),
            service_code: error.service_code().map(str::to_owned),
            host_id: error.host_id().map(str::to_owned),
            message: None,
        }
    }
    pub fn provided(kind: BrowseErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            request_id: None,
            error_code: None,
            service_code: None,
            host_id: None,
            message: Some(message.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeRowError {
    /// Account-level discovery (ListBuckets) failed for a connection.
    Discovery(DiscoveryFailure),
    /// A bucket/folder listing failed.
    Listing(DiscoveryFailure),
}

/// State of the account-scoped bucket discovery for one connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryStatus {
    NotStarted,
    Loading,
    Loaded,
    Denied(DiscoveryFailure),
    Failed(DiscoveryFailure),
}

impl DiscoveryStatus {
    pub fn label(&self) -> &str {
        match self {
            Self::NotStarted => "Not discovered",
            Self::Loading => "Discovering buckets...",
            Self::Loaded => "Buckets loaded",
            Self::Denied(_) => "Bucket discovery denied",
            Self::Failed(_) => "Bucket discovery failed",
        }
    }
}

/// Which visible tree nodes a row belongs to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TreeNodeId {
    Connection(ConnectionId),
    Bucket(BucketId),
    Folder(FolderId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeRowKind {
    Connection,
    Bucket,
    Folder,
}

/// One visible row of the connection tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    pub id: TreeNodeId,
    pub kind: TreeRowKind,
    pub depth: usize,
    pub label: String,
    pub sub: Option<String>,
    pub expanded: bool,
    pub expandable: bool,
    pub selected: bool,
    pub loading: bool,
    pub manual: bool,
    pub error: Option<TreeRowError>,
}

/// Read model for one open tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabView {
    pub id: TabId,
    pub title: String,
    pub path: String,
    pub active: bool,
    pub loading: bool,
    /// Typed tab/folder listing failure retained for localized rendering.
    pub error: Option<DiscoveryFailure>,
    pub row_count: usize,
}

/// One object or folder in the current directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectRow {
    pub id: RowId,
    pub bucket: BucketId,
    pub name: String,
    pub object_key: Option<ObjectKey>,
    pub folder: Option<FolderId>,
    pub size: Option<u64>,
    pub last_modified: Option<String>,
    pub etag: Option<String>,
    pub storage_class: Option<StorageClass>,
    pub restore: Option<RestoreState>,
    pub selected: bool,
}

impl ObjectRow {
    pub fn is_folder(&self) -> bool {
        self.folder.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectMode {
    Replace,
    Toggle,
    Extend,
}

/// One breadcrumb segment for the active tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crumb {
    pub folder: FolderId,
    pub label: String,
    pub is_bucket_root: bool,
    pub current: bool,
}

/// One same-level sibling offered by a breadcrumb menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrumbChoice {
    pub folder: FolderId,
    pub label: String,
    pub current: bool,
}

/// The four restore states required by the inspector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectorRestoreState {
    Standard,
    Unrestored,
    InProgress,
    Restored { expiry: String },
}

impl InspectorRestoreState {
    pub fn label(&self) -> &str {
        match self {
            Self::Standard => "No restore needed",
            Self::Unrestored => "Not restored",
            Self::InProgress => "Restore in progress",
            Self::Restored { .. } => "Restored",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectorKind {
    Empty,
    Folder,
    Object,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectorAction {
    None,
    OpenFolder,
    Download,
    Restore,
    RestoreInProgress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailsSource {
    None,
    Listing,
    Head,
}

/// Display-only hint supplied from the app's durable manifest/manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestHint {
    pub label: String,
}

/// Read model for the property inspector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectorView {
    pub selection_count: usize,
    pub kind: InspectorKind,
    pub name: Option<String>,
    pub path: Option<String>,
    pub size: Option<u64>,
    pub last_modified: Option<String>,
    pub etag: Option<String>,
    pub crc64_xz: Option<String>,
    pub storage_class: Option<StorageClass>,
    pub restore: Option<InspectorRestoreState>,
    pub action: InspectorAction,
    pub details_source: DetailsSource,
    pub head_loading: bool,
    pub manifest_hint: Option<ManifestHint>,
    pub metadata: BTreeMap<String, String>,
}

impl InspectorView {
    fn empty() -> Self {
        Self {
            selection_count: 0,
            kind: InspectorKind::Empty,
            name: None,
            path: None,
            size: None,
            last_modified: None,
            etag: None,
            crc64_xz: None,
            storage_class: None,
            restore: None,
            action: InspectorAction::None,
            details_source: DetailsSource::None,
            head_loading: false,
            manifest_hint: None,
            metadata: BTreeMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// One page request for a folder listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListJob {
    pub token: u64,
    pub folder: FolderId,
    pub cursor: Option<String>,
    pub append: bool,
}

impl ListJob {
    pub fn prefix(&self) -> &str {
        self.folder.prefix()
    }
}

/// One account-scoped bucket discovery page request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketListJob {
    pub token: u64,
    pub connection: ConnectionId,
    pub cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadReason {
    /// Fill a missing restore state for a visible archive-class row.
    VisibleArchive,
    /// Fetch details for the current inspector selection.
    SelectionDetails,
}

/// One `HEAD` request. The driver calls `head_details` with `key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadJob {
    pub token: u64,
    pub bucket: BucketId,
    pub key: ObjectKey,
    pub etag: Option<String>,
    pub reason: HeadReason,
}

/// Result of opening or focusing a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTab {
    pub tab: TabId,
    pub list: Option<ListJob>,
}

// ---------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct BucketNode {
    manual: bool,
    expanded: bool,
}

#[derive(Clone, Debug)]
struct ConnectionNode {
    label: String,
    expanded: bool,
    discovery: DiscoveryStatus,
    discovery_job: Option<u64>,
    bucket_next: Option<String>,
    bucket_order: Vec<BucketId>,
    buckets: BTreeMap<BucketId, BucketNode>,
}

impl ConnectionNode {
    fn new(label: String) -> Self {
        Self {
            label,
            expanded: false,
            discovery: DiscoveryStatus::NotStarted,
            discovery_job: None,
            bucket_next: None,
            bucket_order: Vec::new(),
            buckets: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct FolderListing {
    objects: Vec<ObjectEntry>,
    seen_objects: BTreeSet<String>,
    prefixes: BTreeSet<String>,
    next: Option<String>,
    loaded_once: bool,
    loading: bool,
    job: Option<u64>,
    /// Typed listing failure retained for localized rendering. `None` when no
    /// error is active; demo fixtures may still supply a pre-localized message
    /// via [`DiscoveryFailure::provided`].
    error: Option<DiscoveryFailure>,
}

#[derive(Clone, Debug, Default)]
struct SelectionState {
    rows: BTreeSet<RowId>,
    anchor: Option<RowId>,
    primary: Option<RowId>,
}

impl SelectionState {
    fn clear(&mut self) {
        self.rows.clear();
        self.anchor = None;
        self.primary = None;
    }

    fn contains(&self, row: &RowId) -> bool {
        self.rows.contains(row)
    }

    fn retain_visible(&mut self, visible: &BTreeSet<RowId>) {
        self.rows.retain(|row| visible.contains(row));
        if self
            .anchor
            .as_ref()
            .is_some_and(|row| !visible.contains(row))
        {
            self.anchor = None;
        }
        if self
            .primary
            .as_ref()
            .is_some_and(|row| !visible.contains(row))
        {
            self.primary = self.rows.iter().next().cloned();
        }
    }
}

#[derive(Clone, Debug)]
struct TabState {
    id: TabId,
    folder: FolderId,
    filter: String,
    selection: SelectionState,
}

impl TabState {
    fn new(id: TabId, folder: FolderId) -> Self {
        Self {
            id,
            folder,
            filter: String::new(),
            selection: SelectionState::default(),
        }
    }
}

#[derive(Clone, Debug)]
struct CachedHead {
    etag: Option<String>,
    details: Option<ObjectDetails>,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct QueuedHead {
    bucket: BucketId,
    key: ObjectKey,
    etag: Option<String>,
    reason: HeadReason,
}

#[derive(Clone, Debug, Default)]
struct HeadCenter {
    cache: BTreeMap<String, CachedHead>,
    queued: VecDeque<QueuedHead>,
    in_flight: BTreeMap<u64, HeadJob>,
    /// In-flight tokens whose result must be discarded. The token stays in
    /// `in_flight` until the request finishes so concurrency stays bounded.
    cancelled: BTreeSet<u64>,
}

impl HeadCenter {
    fn matching(&self, bucket: &BucketId, key: &str, etag: Option<&str>) -> Option<&CachedHead> {
        self.cache
            .get(&head_key(bucket, key))
            .filter(|entry| etag_matches(etag, entry.etag.as_deref()))
    }

    fn has_current(&self, bucket: &BucketId, key: &str, etag: Option<&str>) -> bool {
        self.matching(bucket, key, etag).is_some()
            || self
                .queued
                .iter()
                .any(|job| job.bucket == *bucket && job.key.as_str() == key)
            || self.in_flight.values().any(|job| {
                job.bucket == *bucket
                    && job.key.as_str() == key
                    && !self.cancelled.contains(&job.token)
            })
    }

    fn is_busy(&self, bucket: &BucketId, key: &str) -> bool {
        self.queued
            .iter()
            .any(|job| job.bucket == *bucket && job.key.as_str() == key)
            || self.in_flight.values().any(|job| {
                job.bucket == *bucket
                    && job.key.as_str() == key
                    && !self.cancelled.contains(&job.token)
            })
    }

    fn cancel_key(&mut self, bucket: &BucketId, key: &str) {
        self.cache.remove(&head_key(bucket, key));
        self.queued
            .retain(|job| !(job.bucket == *bucket && job.key.as_str() == key));
        let tokens = self
            .in_flight
            .iter()
            .filter(|(_, job)| job.bucket == *bucket && job.key.as_str() == key)
            .map(|(token, _)| *token)
            .collect::<Vec<_>>();
        self.cancelled.extend(tokens);
    }

    fn cancel_prefix(&mut self, bucket: &BucketId, prefix: &str) {
        self.cache
            .retain(|key, _| !key_belongs_to(key, bucket, prefix));
        self.queued
            .retain(|job| !(job.bucket == *bucket && job.key.as_str().starts_with(prefix)));
        let tokens = self
            .in_flight
            .iter()
            .filter(|(_, job)| job.bucket == *bucket && job.key.as_str().starts_with(prefix))
            .map(|(token, _)| *token)
            .collect::<Vec<_>>();
        self.cancelled.extend(tokens);
    }

    fn cancel_bucket(&mut self, bucket: &BucketId) {
        let scope = bucket.stable_key();
        let marker = format!("{scope}\u{1f}");
        self.cache.retain(|key, _| !key.starts_with(&marker));
        self.queued.retain(|job| job.bucket != *bucket);
        let tokens = self
            .in_flight
            .iter()
            .filter(|(_, job)| job.bucket == *bucket)
            .map(|(token, _)| *token)
            .collect::<Vec<_>>();
        self.cancelled.extend(tokens);
    }

    fn refresh_after_head(&mut self, job: &HeadJob, result: Result<ObjectDetails, BrowseError>) {
        let key = head_key(&job.bucket, job.key.as_str());
        let previous = self.cache.remove(&key);
        match result {
            Ok(details) => {
                let etag = details.etag.clone().or_else(|| job.etag.clone());
                self.cache.insert(
                    key,
                    CachedHead {
                        etag,
                        details: Some(details),
                        error: None,
                    },
                );
            }
            Err(error) => {
                let etag = previous
                    .and_then(|entry| entry.etag)
                    .or_else(|| job.etag.clone());
                self.cache.insert(
                    key,
                    CachedHead {
                        etag,
                        details: None,
                        error: Some(error.to_string()),
                    },
                );
            }
        }
    }
}

/// The complete GPUI-free browser state.
pub struct BrowserState {
    connections: BTreeMap<ConnectionId, ConnectionNode>,
    connection_order: Vec<ConnectionId>,
    folders: BTreeMap<FolderId, FolderListing>,
    expanded_folders: BTreeSet<FolderId>,
    tabs: Vec<TabState>,
    active_tab: Option<TabId>,
    next_tab_id: u64,
    next_request_id: u64,
    heads: HeadCenter,
    head_concurrency: usize,
    manifest: BTreeMap<String, ManifestHint>,
}

impl Default for BrowserState {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserState {
    pub fn new() -> Self {
        Self {
            connections: BTreeMap::new(),
            connection_order: Vec::new(),
            folders: BTreeMap::new(),
            expanded_folders: BTreeSet::new(),
            tabs: Vec::new(),
            active_tab: None,
            next_tab_id: 1,
            next_request_id: 1,
            heads: HeadCenter::default(),
            head_concurrency: DEFAULT_HEAD_CONCURRENCY,
            manifest: BTreeMap::new(),
        }
    }

    /// Bound the number of simultaneous archive/detail `HEAD` requests.
    #[must_use]
    pub fn with_head_concurrency(mut self, concurrency: usize) -> Self {
        self.head_concurrency = concurrency.max(1);
        self
    }

    pub fn head_concurrency(&self) -> usize {
        self.head_concurrency
    }

    fn allocate_token(&mut self) -> u64 {
        let token = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        token
    }

    // -----------------------------------------------------------------------
    // Connections and discovery
    // -----------------------------------------------------------------------

    /// Add (or update the label of) a durable connection. Existing discovered
    /// buckets and manual buckets are kept.
    pub fn add_connection(&mut self, id: ConnectionId, label: impl Into<String>) -> bool {
        if let Some(connection) = self.connections.get_mut(&id) {
            connection.label = label.into();
            return false;
        }
        self.connection_order.push(id.clone());
        self.connections
            .insert(id, ConnectionNode::new(label.into()));
        true
    }

    pub fn connection_label(&self, connection: &ConnectionId) -> Option<&str> {
        self.connections
            .get(connection)
            .map(|connection| connection.label.as_str())
    }

    /// Add a bucket restored from saved settings. Idempotent.
    pub fn add_saved_bucket(
        &mut self,
        connection: &ConnectionId,
        name: impl Into<String>,
        region: impl Into<String>,
    ) -> Option<BucketId> {
        self.insert_bucket(connection, name.into(), region.into(), false)
    }

    /// Manual bucket insertion, used when account-level discovery is denied.
    /// The tree marks such buckets as manual. Duplicate entries are rejected.
    pub fn add_manual_bucket(
        &mut self,
        connection: &ConnectionId,
        name: impl Into<String>,
        region: impl Into<String>,
    ) -> Result<BucketId, BrowserError> {
        let name = name.into();
        let region = region.into();
        if name.trim().is_empty() || region.trim().is_empty() {
            return Err(BrowserError::InvalidBucket(
                "bucket name and region are required".to_owned(),
            ));
        }
        if !self.connections.contains_key(connection) {
            return Err(BrowserError::UnknownConnection(connection.clone()));
        }
        let bucket = BucketId::new(connection.clone(), name.trim(), region.trim());
        if self.bucket_exists(&bucket) {
            return Err(BrowserError::DuplicateBucket(bucket));
        }
        let node = self
            .connections
            .get_mut(connection)
            .expect("connection checked above");
        node.bucket_order.push(bucket.clone());
        node.buckets.insert(
            bucket.clone(),
            BucketNode {
                manual: true,
                expanded: false,
            },
        );
        Ok(bucket)
    }

    fn insert_bucket(
        &mut self,
        connection: &ConnectionId,
        name: String,
        region: String,
        manual: bool,
    ) -> Option<BucketId> {
        let node = self.connections.get_mut(connection)?;
        let bucket = BucketId::new(connection.clone(), name.trim(), region.trim());
        if node.buckets.contains_key(&bucket) {
            return Some(bucket);
        }
        node.bucket_order.push(bucket.clone());
        node.buckets.insert(
            bucket.clone(),
            BucketNode {
                manual,
                expanded: false,
            },
        );
        Some(bucket)
    }

    pub fn bucket_exists(&self, bucket: &BucketId) -> bool {
        self.connections
            .get(bucket.connection())
            .is_some_and(|connection| connection.buckets.contains_key(bucket))
    }

    pub fn discovery_status(&self, connection: &ConnectionId) -> Option<&DiscoveryStatus> {
        self.connections
            .get(connection)
            .map(|connection| &connection.discovery)
    }

    /// True when the UI should show the manual bucket insertion form.
    pub fn manual_bucket_allowed(&self, connection: &ConnectionId) -> bool {
        matches!(
            self.discovery_status(connection),
            Some(DiscoveryStatus::Denied(_))
        )
    }

    /// Mark account discovery as denied and enable the manual path. Any
    /// outstanding discovery page is made stale. `message` is a caller-supplied,
    /// already-localized explanation (demo fixtures); real probe failures use
    /// [`Self::apply_bucket_page`] and the typed `DiscoveryFailure`.
    pub fn discovery_denied(&mut self, connection: &ConnectionId, message: impl Into<String>) {
        if let Some(node) = self.connections.get_mut(connection) {
            node.discovery_job = None;
            node.discovery = DiscoveryStatus::Denied(DiscoveryFailure::provided(
                BrowseErrorKind::PermissionDenied,
                message,
            ));
        }
    }

    /// Start (or retry) the first bucket discovery page.
    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn request_discovery(&mut self, connection: &ConnectionId) -> Option<BucketListJob> {
        self.request_bucket_page(connection, false)
    }

    /// Request the next discovery page; `None` when there is no next page.
    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn request_more_buckets(&mut self, connection: &ConnectionId) -> Option<BucketListJob> {
        self.request_bucket_page(connection, true)
    }

    fn request_bucket_page(
        &mut self,
        connection: &ConnectionId,
        require_next: bool,
    ) -> Option<BucketListJob> {
        {
            let node = self.connections.get(connection)?;
            if node.discovery_job.is_some() {
                return None;
            }
            if require_next && node.bucket_next.is_none() {
                return None;
            }
            if !require_next
                && matches!(node.discovery, DiscoveryStatus::Loaded)
                && node.bucket_next.is_none()
            {
                return None;
            }
        }
        let token = self.allocate_token();
        let node = self.connections.get_mut(connection)?;
        let cursor = node.bucket_next.clone();
        node.discovery_job = Some(token);
        node.discovery = DiscoveryStatus::Loading;
        Some(BucketListJob {
            token,
            connection: connection.clone(),
            cursor,
        })
    }

    /// Apply one bucket discovery page. Returns false for a stale token.
    pub fn apply_bucket_page(
        &mut self,
        job: &BucketListJob,
        result: Result<BucketPage, BrowseError>,
    ) -> bool {
        let Some(node) = self.connections.get_mut(&job.connection) else {
            return false;
        };
        if node.discovery_job != Some(job.token) {
            return false;
        }
        node.discovery_job = None;
        match result {
            Ok(page) => {
                for bucket in page.buckets {
                    if bucket.name.trim().is_empty() || bucket.region.trim().is_empty() {
                        continue;
                    }
                    let id = BucketId::new(
                        job.connection.clone(),
                        bucket.name.trim(),
                        bucket.region.trim(),
                    );
                    if node.buckets.contains_key(&id) {
                        if let Some(existing) = node.buckets.get_mut(&id) {
                            existing.manual = false;
                        }
                    } else {
                        node.bucket_order.push(id.clone());
                        node.buckets.insert(
                            id,
                            BucketNode {
                                manual: false,
                                expanded: false,
                            },
                        );
                    }
                }
                node.bucket_next = page.next;
                node.discovery = DiscoveryStatus::Loaded;
                true
            }
            Err(error) => {
                node.bucket_next = job.cursor.clone();
                let failure = DiscoveryFailure::from_error(&error);
                node.discovery = if error.kind() == &BrowseErrorKind::PermissionDenied {
                    DiscoveryStatus::Denied(failure)
                } else {
                    DiscoveryStatus::Failed(failure)
                };
                true
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tree expansion
    // -----------------------------------------------------------------------

    pub fn set_connection_expanded(&mut self, connection: &ConnectionId, expanded: bool) -> bool {
        let Some(node) = self.connections.get_mut(connection) else {
            return false;
        };
        node.expanded = expanded;
        true
    }

    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn set_bucket_expanded(&mut self, bucket: &BucketId, expanded: bool) -> Option<ListJob> {
        {
            let node = self
                .connections
                .get_mut(bucket.connection())?
                .buckets
                .get_mut(bucket)?;
            node.expanded = expanded;
        }
        if expanded {
            self.ensure_folder_listing(&FolderId::root(bucket.clone()))
        } else {
            None
        }
    }

    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn set_folder_expanded(&mut self, folder: &FolderId, expanded: bool) -> Option<ListJob> {
        if expanded {
            // A folder that is not under a known bucket is not browsable.
            if !self.bucket_exists(folder.bucket()) {
                return None;
            }
            self.expanded_folders.insert(folder.clone());
            self.ensure_folder_listing(folder)
        } else {
            self.expanded_folders.remove(folder);
            None
        }
    }

    pub fn tree_rows(&self) -> Vec<TreeRow> {
        let active = self.active_folder();
        let mut rows = Vec::new();
        for connection_id in &self.connection_order {
            let Some(connection) = self.connections.get(connection_id) else {
                continue;
            };
            rows.push(TreeRow {
                id: TreeNodeId::Connection(connection_id.clone()),
                kind: TreeRowKind::Connection,
                depth: 0,
                label: connection.label.clone(),
                sub: Some(connection.discovery.label().to_owned()),
                expanded: connection.expanded,
                expandable: true,
                selected: false,
                loading: matches!(connection.discovery, DiscoveryStatus::Loading),
                manual: false,
                error: match &connection.discovery {
                    DiscoveryStatus::Denied(failure) | DiscoveryStatus::Failed(failure) => {
                        Some(TreeRowError::Discovery(failure.clone()))
                    }
                    _ => None,
                },
            });
            if !connection.expanded {
                continue;
            }
            for bucket_id in &connection.bucket_order {
                let Some(bucket_node) = connection.buckets.get(bucket_id) else {
                    continue;
                };
                let root = FolderId::root(bucket_id.clone());
                let listing = self.folders.get(&root);
                rows.push(TreeRow {
                    id: TreeNodeId::Bucket(bucket_id.clone()),
                    kind: TreeRowKind::Bucket,
                    depth: 1,
                    label: bucket_id.name().to_owned(),
                    sub: Some(bucket_id.region().to_owned()),
                    expanded: bucket_node.expanded,
                    expandable: true,
                    selected: active == Some(&root),
                    loading: listing.is_some_and(|listing| listing.loading),
                    manual: bucket_node.manual,
                    error: listing
                        .and_then(|listing| listing.error.clone())
                        .map(TreeRowError::Listing),
                });
                if bucket_node.expanded {
                    let mut visited = BTreeSet::new();
                    self.push_folder_tree_rows(&root, 2, active, &mut visited, &mut rows);
                }
            }
        }
        rows
    }

    fn push_folder_tree_rows(
        &self,
        parent: &FolderId,
        depth: usize,
        active: Option<&FolderId>,
        visited: &mut BTreeSet<FolderId>,
        rows: &mut Vec<TreeRow>,
    ) {
        let Some(listing) = self.folders.get(parent) else {
            return;
        };
        for prefix in &listing.prefixes {
            let folder = FolderId::new(
                parent.bucket().clone(),
                canonical_prefix(parent.prefix(), prefix),
            );
            if folder == *parent || !visited.insert(folder.clone()) {
                continue;
            }
            let expanded = self.expanded_folders.contains(&folder);
            let folder_listing = self.folders.get(&folder);
            rows.push(TreeRow {
                id: TreeNodeId::Folder(folder.clone()),
                kind: TreeRowKind::Folder,
                depth,
                label: folder.name().to_owned(),
                sub: None,
                expanded,
                expandable: true,
                selected: active == Some(&folder),
                loading: folder_listing.is_some_and(|listing| listing.loading),
                manual: false,
                error: folder_listing
                    .and_then(|listing| listing.error.clone())
                    .map(TreeRowError::Listing),
            });
            if expanded {
                self.push_folder_tree_rows(&folder, depth + 1, active, visited, rows);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Folder listings
    // -----------------------------------------------------------------------

    pub fn folder_loaded(&self, folder: &FolderId) -> bool {
        self.folders
            .get(folder)
            .is_some_and(|listing| listing.loaded_once)
    }

    pub fn folder_loading(&self, folder: &FolderId) -> bool {
        self.folders
            .get(folder)
            .is_some_and(|listing| listing.loading)
    }

    pub fn folder_has_more(&self, folder: &FolderId) -> bool {
        self.folders
            .get(folder)
            .is_some_and(|listing| listing.next.is_some())
    }

    pub fn folder_error(&self, folder: &FolderId) -> Option<&DiscoveryFailure> {
        self.folders
            .get(folder)
            .and_then(|listing| listing.error.as_ref())
    }

    /// Ensure the first page of a folder is loaded. Returns a job only when a
    /// request is actually needed. Re-expanding a loaded folder is free.
    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn ensure_folder_listing(&mut self, folder: &FolderId) -> Option<ListJob> {
        {
            let listing = self.folders.entry(folder.clone()).or_default();
            if listing.loading || listing.loaded_once {
                return None;
            }
        }
        self.start_folder_page(folder, None, false)
    }

    /// Request one more page of an already loaded folder.
    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn load_more(&mut self, folder: &FolderId) -> Option<ListJob> {
        let loaded_once = {
            let listing = self.folders.entry(folder.clone()).or_default();
            if listing.loading {
                return None;
            }
            listing.loaded_once
        };
        if !loaded_once {
            return self.ensure_folder_listing(folder);
        }
        let cursor = self.folders.get(folder)?.next.clone()?;
        self.start_folder_page(folder, Some(cursor), true)
    }

    /// Drop all cached pages for a folder and start a fresh first page.
    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn refresh_folder(&mut self, folder: &FolderId) -> Option<ListJob> {
        self.folders.remove(folder);
        self.ensure_folder_listing(folder)
    }

    fn start_folder_page(
        &mut self,
        folder: &FolderId,
        cursor: Option<String>,
        append: bool,
    ) -> Option<ListJob> {
        let token = self.allocate_token();
        let listing = self.folders.entry(folder.clone()).or_default();
        listing.loading = true;
        listing.job = Some(token);
        listing.error = None;
        Some(ListJob {
            token,
            folder: folder.clone(),
            cursor,
            append,
        })
    }

    /// Apply one directory page. Returns false for a stale/superseded job.
    pub fn apply_list_page(
        &mut self,
        job: &ListJob,
        result: Result<DirectoryPage, BrowseError>,
    ) -> bool {
        let Some(listing) = self.folders.get_mut(&job.folder) else {
            return false;
        };
        if listing.job != Some(job.token) {
            return false;
        }
        listing.job = None;
        listing.loading = false;
        match result {
            Ok(page) => {
                if !job.append {
                    listing.objects.clear();
                    listing.seen_objects.clear();
                    listing.prefixes.clear();
                }
                for entry in page.objects {
                    if !entry.key.as_str().starts_with(job.folder.prefix()) {
                        continue;
                    }
                    let key = entry.key.as_str().to_owned();
                    if listing.seen_objects.insert(key) {
                        listing.objects.push(entry);
                    }
                }
                for prefix in page.prefixes {
                    // Only accept full, valid provider prefixes. Rewriting an
                    // invalid prefix can make a destructive action hit a sibling.
                    if ObjectKey::folder_marker(&prefix).is_ok()
                        && prefix != job.folder.prefix()
                        && folder_parent(&prefix) == job.folder.prefix()
                    {
                        listing.prefixes.insert(prefix);
                    }
                }
                listing.next = page.next;
                listing.loaded_once = true;
                listing.error = None;
                true
            }
            Err(error) => {
                listing.error = Some(DiscoveryFailure::from_error(&error));
                true
            }
        }
    }

    /// Drop a folder's pages and cached HEAD evidence for its subtree.
    pub fn invalidate_folder(&mut self, folder: &FolderId) {
        self.folders.remove(folder);
        self.heads.cancel_prefix(folder.bucket(), folder.prefix());
    }

    /// Drop every folder page and HEAD result for a bucket.
    pub fn invalidate_bucket(&mut self, bucket: &BucketId) {
        self.folders.retain(|folder, _| folder.bucket() != bucket);
        self.expanded_folders
            .retain(|folder| folder.bucket() != bucket);
        self.heads.cancel_bucket(bucket);
    }

    /// Drop one object's cached HEAD evidence and make in-flight results stale.
    pub fn invalidate_object(&mut self, bucket: &BucketId, key: &ObjectKey) {
        self.heads.cancel_key(bucket, key.as_str());
    }

    // -----------------------------------------------------------------------
    // Tabs
    // -----------------------------------------------------------------------

    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn open_folder(&mut self, folder: FolderId) -> OpenTab {
        if let Some(index) = self.tabs.iter().position(|tab| tab.folder == folder) {
            let id = self.tabs[index].id;
            self.active_tab = Some(id);
            let list = self.ensure_folder_listing(&folder);
            return OpenTab { tab: id, list };
        }
        let id = TabId(self.next_tab_id);
        self.next_tab_id = self.next_tab_id.wrapping_add(1).max(1);
        self.tabs.push(TabState::new(id, folder.clone()));
        self.active_tab = Some(id);
        self.reveal_in_tree(&folder);
        let list = self.ensure_folder_listing(&folder);
        OpenTab { tab: id, list }
    }

    /// Click on a bucket or folder row's label: a bucket row toggles its
    /// expansion and a folder row expands, then the folder opens in a tab.
    ///
    /// Expanding can already start the folder's first page; that request is
    /// returned here as `list`, because the later `open_folder` sees the folder
    /// loading and creates none. Returns `None` for a connection row.
    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn open_tree_node(&mut self, row: &TreeRow) -> Option<OpenTab> {
        let (folder, expand) = match &row.id {
            TreeNodeId::Connection(_) => return None,
            TreeNodeId::Bucket(bucket) => {
                let folder = FolderId::root(bucket.clone());
                let expand = self.set_bucket_expanded(bucket, !row.expanded);
                (folder, expand)
            }
            TreeNodeId::Folder(folder) => (folder.clone(), self.set_folder_expanded(folder, true)),
        };
        let open = self.open_folder(folder);
        debug_assert!(
            expand.is_none() || open.list.is_none(),
            "one folder listing must not start twice"
        );
        Some(OpenTab {
            tab: open.tab,
            list: expand.or(open.list),
        })
    }

    fn reveal_in_tree(&mut self, folder: &FolderId) {
        if let Some(connection) = self.connections.get_mut(folder.bucket().connection()) {
            connection.expanded = true;
            if let Some(bucket) = connection.buckets.get_mut(folder.bucket()) {
                bucket.expanded = true;
            }
        }
        for ancestor in folder.ancestors() {
            if !ancestor.is_root() {
                self.expanded_folders.insert(ancestor);
            }
        }
    }

    pub fn focus_tab(&mut self, tab: TabId) -> bool {
        if self.tabs.iter().any(|candidate| candidate.id == tab) {
            self.active_tab = Some(tab);
            true
        } else {
            false
        }
    }

    /// Close a tab. Returns the new active tab, if any. Closing the active tab
    /// selects the tab on its right, else the tab on its left.
    pub fn close_tab(&mut self, tab: TabId) -> Option<TabId> {
        let Some(index) = self.tabs.iter().position(|candidate| candidate.id == tab) else {
            return self.active_tab;
        };
        self.tabs.remove(index);
        if self.active_tab == Some(tab) {
            self.active_tab = if self.tabs.is_empty() {
                None
            } else {
                Some(self.tabs[index.min(self.tabs.len() - 1)].id)
            };
        }
        self.active_tab
    }

    pub fn active_tab(&self) -> Option<TabId> {
        self.active_tab
    }

    pub fn active_folder(&self) -> Option<&FolderId> {
        self.active_tab
            .and_then(|id| self.tabs.iter().find(|tab| tab.id == id))
            .map(|tab| &tab.folder)
    }

    pub fn tabs(&self) -> Vec<TabView> {
        let active = self.active_tab;
        self.tabs
            .iter()
            .map(|tab| {
                let listing = self.folders.get(&tab.folder);
                TabView {
                    id: tab.id,
                    title: tab.folder.name().to_owned(),
                    path: tab.folder.to_string(),
                    active: active == Some(tab.id),
                    loading: listing.is_some_and(|listing| listing.loading),
                    error: listing.and_then(|listing| listing.error.clone()),
                    row_count: self.rows_for(tab).len(),
                }
            })
            .collect()
    }

    pub fn set_filter(&mut self, filter: impl Into<String>) {
        let Some(tab_id) = self.active_tab else {
            return;
        };
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) else {
            return;
        };
        tab.filter = filter.into();
        self.prune_selection();
    }

    pub fn filter(&self) -> &str {
        self.active_tab
            .and_then(|id| self.tabs.iter().find(|tab| tab.id == id))
            .map(|tab| tab.filter.as_str())
            .unwrap_or("")
    }

    fn prune_selection(&mut self) {
        let visible: BTreeSet<RowId> = self.rows().into_iter().map(|row| row.id).collect();
        let Some(tab_id) = self.active_tab else {
            return;
        };
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            tab.selection.retain_visible(&visible);
        }
    }

    // -----------------------------------------------------------------------
    // Rows
    // -----------------------------------------------------------------------

    pub fn rows(&self) -> Vec<ObjectRow> {
        let Some(tab_id) = self.active_tab else {
            return Vec::new();
        };
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) else {
            return Vec::new();
        };
        self.rows_for(tab)
    }

    fn rows_for(&self, tab: &TabState) -> Vec<ObjectRow> {
        let Some(listing) = self.folders.get(&tab.folder) else {
            return Vec::new();
        };
        let filter = tab.filter.to_lowercase();
        let mut rows = Vec::new();
        for prefix in &listing.prefixes {
            let folder = FolderId::new(
                tab.folder.bucket().clone(),
                canonical_prefix(tab.folder.prefix(), prefix),
            );
            if folder == tab.folder {
                continue;
            }
            let Some(name) = relative_name(tab.folder.prefix(), folder.prefix()) else {
                continue;
            };
            if !filter.is_empty() && !name.to_lowercase().starts_with(&filter) {
                continue;
            }
            rows.push(ObjectRow {
                id: RowId::folder(folder.prefix().to_owned()),
                bucket: tab.folder.bucket().clone(),
                name,
                object_key: None,
                folder: Some(folder),
                size: None,
                last_modified: None,
                etag: None,
                storage_class: None,
                restore: None,
                selected: false,
            });
        }
        for entry in &listing.objects {
            let Some(name) = relative_name(tab.folder.prefix(), entry.key.as_str()) else {
                continue;
            };
            if !filter.is_empty() && !name.to_lowercase().starts_with(&filter) {
                continue;
            }
            let head = self.heads.matching(
                tab.folder.bucket(),
                entry.key.as_str(),
                entry.etag.as_deref(),
            );
            let storage_class = head
                .and_then(|head| head.details.as_ref())
                .map(|details| details.storage_class)
                .unwrap_or(entry.storage_class);
            let restore = head
                .and_then(|head| head.details.as_ref())
                .and_then(|details| details.restore.clone())
                .or_else(|| entry.restore.clone());
            rows.push(ObjectRow {
                id: RowId::object(&entry.key),
                bucket: tab.folder.bucket().clone(),
                name,
                object_key: Some(entry.key.clone()),
                folder: None,
                size: Some(entry.size),
                last_modified: entry.last_modified.clone(),
                etag: entry.etag.clone(),
                storage_class: Some(storage_class),
                restore,
                selected: false,
            });
        }
        let selection = &tab.selection;
        for row in &mut rows {
            row.selected = selection.contains(&row.id);
        }
        rows
    }

    pub fn visible_row_ids(&self) -> Vec<RowId> {
        self.rows().into_iter().map(|row| row.id).collect()
    }

    pub fn select_row(&mut self, row: &RowId, mode: SelectMode) -> bool {
        let visible: Vec<RowId> = self.rows().into_iter().map(|row| row.id).collect();
        let Some(index) = visible.iter().position(|visible| visible == row) else {
            return false;
        };
        let Some(tab_id) = self.active_tab else {
            return false;
        };
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) else {
            return false;
        };
        match mode {
            SelectMode::Replace => {
                tab.selection.rows.clear();
                tab.selection.rows.insert(row.clone());
                tab.selection.anchor = Some(row.clone());
                tab.selection.primary = Some(row.clone());
            }
            SelectMode::Toggle => {
                if tab.selection.rows.remove(row) {
                    if tab.selection.primary.as_ref() == Some(row) {
                        tab.selection.primary = visible
                            .iter()
                            .find(|visible| tab.selection.rows.contains(*visible))
                            .cloned();
                    }
                } else {
                    tab.selection.rows.insert(row.clone());
                    tab.selection.primary = Some(row.clone());
                }
                tab.selection.anchor = Some(row.clone());
            }
            SelectMode::Extend => {
                let anchor = tab
                    .selection
                    .anchor
                    .clone()
                    .filter(|anchor| visible.contains(anchor))
                    .unwrap_or_else(|| row.clone());
                let anchor_index = visible
                    .iter()
                    .position(|visible| visible == &anchor)
                    .unwrap_or(index);
                let (start, end) = if anchor_index <= index {
                    (anchor_index, index)
                } else {
                    (index, anchor_index)
                };
                tab.selection.rows.clear();
                for selected in &visible[start..=end] {
                    tab.selection.rows.insert(selected.clone());
                }
                tab.selection.anchor = Some(anchor);
                tab.selection.primary = Some(row.clone());
            }
        }
        true
    }

    pub fn clear_selection(&mut self) {
        if let Some(tab_id) = self.active_tab {
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                tab.selection.clear();
            }
        }
    }

    pub fn selection_count(&self) -> usize {
        self.active_tab
            .and_then(|id| self.tabs.iter().find(|tab| tab.id == id))
            .map(|tab| tab.selection.rows.len())
            .unwrap_or(0)
    }

    pub fn selected_rows(&self) -> Vec<RowId> {
        let Some(tab_id) = self.active_tab else {
            return Vec::new();
        };
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) else {
            return Vec::new();
        };
        self.rows()
            .into_iter()
            .filter(|row| tab.selection.contains(&row.id))
            .map(|row| row.id)
            .collect()
    }

    fn primary_row(&self) -> Option<ObjectRow> {
        let tab_id = self.active_tab?;
        let tab = self.tabs.iter().find(|tab| tab.id == tab_id)?;
        let primary = tab.selection.primary.as_ref()?;
        self.rows().into_iter().find(|row| &row.id == primary)
    }

    // -----------------------------------------------------------------------
    // Breadcrumbs
    // -----------------------------------------------------------------------

    pub fn breadcrumbs(&self) -> Vec<Crumb> {
        let Some(folder) = self.active_folder() else {
            return Vec::new();
        };
        let mut crumbs = Vec::new();
        let root = FolderId::root(folder.bucket().clone());
        crumbs.push(Crumb {
            folder: root.clone(),
            label: folder.bucket().name().to_owned(),
            is_bucket_root: true,
            current: *folder == root,
        });
        let mut prefix = String::new();
        for segment in folder.segments() {
            prefix.push_str(segment);
            prefix.push('/');
            let crumb_folder = FolderId::new(folder.bucket().clone(), &prefix);
            crumbs.push(Crumb {
                folder: crumb_folder.clone(),
                label: segment.to_owned(),
                is_bucket_root: false,
                current: crumb_folder == *folder,
            });
        }
        crumbs
    }

    /// Already-loaded same-level siblings for one breadcrumb. `index == 0`
    /// lists the connection's buckets; later indexes list the parent folder's
    /// child prefixes. Objects are never siblings.
    pub fn crumb_siblings(&self, index: usize) -> Vec<CrumbChoice> {
        let crumbs = self.breadcrumbs();
        let Some(crumb) = crumbs.get(index) else {
            return Vec::new();
        };
        if index == 0 {
            let Some(connection) = self.connections.get(crumb.folder.bucket().connection()) else {
                return Vec::new();
            };
            return connection
                .bucket_order
                .iter()
                .map(|bucket| CrumbChoice {
                    current: bucket == crumb.folder.bucket(),
                    folder: FolderId::root(bucket.clone()),
                    label: bucket.name().to_owned(),
                })
                .collect();
        }
        let Some(parent) = crumbs.get(index - 1) else {
            return Vec::new();
        };
        let Some(listing) = self.folders.get(&parent.folder) else {
            return Vec::new();
        };
        listing
            .prefixes
            .iter()
            .filter_map(|prefix| {
                let folder = FolderId::new(
                    parent.folder.bucket().clone(),
                    canonical_prefix(parent.folder.prefix(), prefix),
                );
                let name = relative_name(parent.folder.prefix(), folder.prefix())?;
                Some(CrumbChoice {
                    current: folder == crumb.folder,
                    folder,
                    label: name,
                })
            })
            .collect()
    }

    pub fn crumb_has_more(&self, index: usize) -> bool {
        let crumbs = self.breadcrumbs();
        let Some(crumb) = crumbs.get(index) else {
            return false;
        };
        if index == 0 {
            return self
                .connections
                .get(crumb.folder.bucket().connection())
                .is_some_and(|connection| connection.bucket_next.is_some());
        }
        let Some(parent) = crumbs.get(index - 1) else {
            return false;
        };
        self.folder_has_more(&parent.folder)
    }

    /// Page the parent folder for a breadcrumb menu. Index 0 uses bucket
    /// discovery instead, so it returns `None`; call `request_more_buckets`.
    #[must_use = "the returned request is the only one created; drop it and the node stays loading forever"]
    pub fn load_crumb_more(&mut self, index: usize) -> Option<ListJob> {
        if index == 0 {
            return None;
        }
        let crumbs = self.breadcrumbs();
        let parent = crumbs.get(index - 1)?;
        self.load_more(&parent.folder)
    }

    // -----------------------------------------------------------------------
    // Inspector and HEAD policy
    // -----------------------------------------------------------------------

    pub fn inspector(&self) -> InspectorView {
        let Some(row) = self.primary_row() else {
            return InspectorView::empty();
        };
        let selection_count = self.selection_count();
        if let Some(folder) = &row.folder {
            return InspectorView {
                selection_count,
                kind: InspectorKind::Folder,
                name: Some(row.name.clone()),
                path: Some(folder.to_string()),
                size: None,
                last_modified: None,
                etag: None,
                crc64_xz: None,
                storage_class: None,
                restore: None,
                action: InspectorAction::OpenFolder,
                details_source: DetailsSource::None,
                head_loading: false,
                manifest_hint: None,
                metadata: BTreeMap::new(),
            };
        }
        let Some(object_key) = &row.object_key else {
            return InspectorView::empty();
        };
        let cached = self
            .heads
            .matching(&row.bucket, object_key.as_str(), row.etag.as_deref());
        let details = cached.and_then(|entry| entry.details.as_ref());
        let storage_class = details
            .map(|details| details.storage_class)
            .or(row.storage_class);
        let restore = restore_state(
            storage_class,
            details
                .and_then(|details| details.restore.clone())
                .or(row.restore.clone()),
        );
        let action = match &restore {
            Some(InspectorRestoreState::Unrestored) => InspectorAction::Restore,
            Some(InspectorRestoreState::InProgress) => InspectorAction::RestoreInProgress,
            Some(InspectorRestoreState::Standard)
            | Some(InspectorRestoreState::Restored { .. }) => InspectorAction::Download,
            None => InspectorAction::None,
        };
        let manifest_hint = self
            .manifest
            .get(&head_key(&row.bucket, object_key.as_str()))
            .cloned();
        let path = Some(object_key.as_str().to_owned());
        InspectorView {
            selection_count,
            kind: InspectorKind::Object,
            name: Some(row.name.clone()),
            path,
            size: Some(
                details
                    .map(|details| details.size)
                    .unwrap_or_else(|| row.size.unwrap_or_default()),
            ),
            last_modified: details
                .and_then(|details| details.last_modified.clone())
                .or_else(|| row.last_modified.clone()),
            etag: details
                .and_then(|details| details.etag.clone())
                .or_else(|| row.etag.clone()),
            crc64_xz: details
                .and_then(|details| details.crc64_xz.as_ref())
                .map(|checksum| checksum.value().to_owned()),
            storage_class,
            restore,
            action,
            details_source: if details.is_some() {
                DetailsSource::Head
            } else {
                DetailsSource::Listing
            },
            head_loading: self.heads.is_busy(&row.bucket, object_key.as_str()),
            manifest_hint,
            metadata: details
                .map(|details| details.metadata.clone())
                .unwrap_or_default(),
        }
    }

    pub fn set_manifest_hint(
        &mut self,
        bucket: &BucketId,
        key: &ObjectKey,
        hint: Option<ManifestHint>,
    ) {
        let cache_key = head_key(bucket, key.as_str());
        match hint {
            Some(hint) => {
                self.manifest.insert(cache_key, hint);
            }
            None => {
                self.manifest.remove(&cache_key);
            }
        }
    }

    /// Queue HEAD requests for visible archive-class objects whose listing did
    /// not supply restore state. Call after a page is applied and whenever the
    /// visible viewport changes.
    pub fn schedule_visible_archive_heads(&mut self, visible: Range<usize>) {
        let rows = self.rows();
        let end = visible.end.min(rows.len());
        if visible.start >= end {
            return;
        }
        for row in &rows[visible.start..end] {
            let (Some(key), Some(class)) = (row.object_key.as_ref(), row.storage_class) else {
                continue;
            };
            if !is_archive_class(class) || row.restore.is_some() {
                continue;
            }
            self.queue_head(
                row.bucket.clone(),
                key,
                row.etag.clone(),
                HeadReason::VisibleArchive,
            );
        }
    }

    /// Queue details for the selected object even if the list already supplied
    /// restore state. Returns true when a request was newly queued.
    pub fn request_selection_details(&mut self) -> bool {
        let Some(row) = self.primary_row() else {
            return false;
        };
        let Some(key) = row.object_key.as_ref() else {
            return false;
        };
        self.queue_head(
            row.bucket.clone(),
            key,
            row.etag.clone(),
            HeadReason::SelectionDetails,
        )
    }

    fn queue_head(
        &mut self,
        bucket: BucketId,
        key: &ObjectKey,
        etag: Option<String>,
        reason: HeadReason,
    ) -> bool {
        if self
            .heads
            .has_current(&bucket, key.as_str(), etag.as_deref())
        {
            return false;
        }
        self.heads.queued.push_back(QueuedHead {
            bucket,
            key: key.clone(),
            etag,
            reason,
        });
        true
    }

    /// Hand out up to the remaining concurrency budget. Bounded by
    /// [`BrowserState::head_concurrency`].
    pub fn take_head_jobs(&mut self) -> Vec<HeadJob> {
        let budget = self
            .head_concurrency
            .saturating_sub(self.heads.in_flight.len());
        let mut jobs = Vec::new();
        for _ in 0..budget {
            let Some(spec) = self.heads.queued.pop_front() else {
                break;
            };
            if self
                .heads
                .has_current(&spec.bucket, spec.key.as_str(), spec.etag.as_deref())
            {
                continue;
            }
            let token = self.allocate_token();
            let job = HeadJob {
                token,
                bucket: spec.bucket,
                key: spec.key,
                etag: spec.etag,
                reason: spec.reason,
            };
            self.heads.in_flight.insert(token, job.clone());
            jobs.push(job);
        }
        jobs
    }

    /// Apply one HEAD result. Returns false when the token was invalidated or
    /// already completed. Details are cached by key and ETag.
    pub fn apply_head(
        &mut self,
        job: &HeadJob,
        result: Result<ObjectDetails, BrowseError>,
    ) -> bool {
        if !self.heads.in_flight.contains_key(&job.token) {
            return false;
        }
        self.heads.in_flight.remove(&job.token);
        if self.heads.cancelled.remove(&job.token) {
            return false;
        }
        if let Ok(details) = &result {
            if details.key != job.key {
                return false;
            }
        }
        self.heads.refresh_after_head(job, result);
        true
    }

    pub fn head_error(
        &self,
        bucket: &BucketId,
        key: &ObjectKey,
        etag: Option<&str>,
    ) -> Option<&str> {
        self.heads
            .matching(bucket, key.as_str(), etag)
            .and_then(|entry| entry.error.as_deref())
    }

    pub fn head_details(
        &self,
        bucket: &BucketId,
        key: &ObjectKey,
        etag: Option<&str>,
    ) -> Option<&ObjectDetails> {
        self.heads
            .matching(bucket, key.as_str(), etag)
            .and_then(|entry| entry.details.as_ref())
    }
}

// ---------------------------------------------------------------------------
// Async adapters over `objport_core::browser`
// ---------------------------------------------------------------------------

/// Drive one [`ListJob`] through the core browsing trait.
pub async fn fetch_list_page<S>(storage: &S, job: &ListJob) -> Result<DirectoryPage, BrowseError>
where
    S: BrowseStorage + ?Sized,
{
    storage
        .list_dir(&job.folder.prefix, Some("/"), job.cursor.as_deref())
        .await
}

/// Drive one [`BucketListJob`] through the core account discovery trait.
pub async fn fetch_bucket_page<D>(
    discovery: &D,
    job: &BucketListJob,
) -> Result<BucketPage, BrowseError>
where
    D: Discovery + ?Sized,
{
    discovery.list_buckets(job.cursor.as_deref()).await
}

/// Drive one [`HeadJob`] through the core browsing trait.
pub async fn fetch_head_details<S>(storage: &S, job: &HeadJob) -> Result<ObjectDetails, BrowseError>
where
    S: BrowseStorage + ?Sized,
{
    storage.head_details(&job.key).await
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn normalize_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        let mut normalized = String::with_capacity(trimmed.len() + 1);
        normalized.push_str(trimmed);
        normalized.push('/');
        normalized
    }
}

/// Accept both provider-style full prefixes and folder-relative prefixes.
fn canonical_prefix(parent: &str, prefix: &str) -> String {
    let normalized = normalize_prefix(prefix);
    if normalized.is_empty() || parent.is_empty() || normalized.starts_with(parent) {
        normalized
    } else {
        normalize_prefix(&format!("{parent}{normalized}"))
    }
}

/// Immediate parent of a normalized folder prefix; `""` for a root child.
fn folder_parent(prefix: &str) -> &str {
    let trimmed = prefix.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(index) => &prefix[..=index],
        None => "",
    }
}

fn relative_name(prefix: &str, full: &str) -> Option<String> {
    let rest = full.strip_prefix(prefix).unwrap_or(full);
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_owned())
    }
}

fn etag_matches(list_etag: Option<&str>, cached_etag: Option<&str>) -> bool {
    match (list_etag, cached_etag) {
        (Some(list), Some(cached)) => list == cached,
        (None, _) => true,
        (Some(_), None) => false,
    }
}

fn head_key(bucket: &BucketId, key: &str) -> String {
    format!("{}\u{1f}{}", bucket.stable_key(), key)
}

fn key_belongs_to(composite_key: &str, bucket: &BucketId, prefix: &str) -> bool {
    let scope = format!("{}\u{1f}", bucket.stable_key());
    composite_key
        .strip_prefix(&scope)
        .is_some_and(|key| key.starts_with(prefix))
}

fn is_archive_class(class: StorageClass) -> bool {
    matches!(
        class,
        StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive
    )
}

fn restore_state(
    class: Option<StorageClass>,
    restore: Option<RestoreState>,
) -> Option<InspectorRestoreState> {
    let class = class?;
    if !is_archive_class(class) {
        return Some(InspectorRestoreState::Standard);
    }
    Some(match restore {
        Some(RestoreState::Pending) => InspectorRestoreState::InProgress,
        Some(RestoreState::Ready { expiry }) => InspectorRestoreState::Restored { expiry },
        Some(RestoreState::Unrestored) | None => InspectorRestoreState::Unrestored,
    })
}

#[cfg(test)]
mod tests;
