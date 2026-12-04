// SPDX-License-Identifier: Apache-2.0
//! Backend factory for the layout-C UI.
//!
//! One saved [`Connection`] supplies the non-secret endpoint, region and access
//! key id; a [`SecretString`] or [`CredentialStore`] supplies the secret. This
//! module turns those into target-scoped `objport_oss` browsing/upload handles
//! and account-scoped bucket discovery. It never reads the legacy settings file
//! and never assumes an account UID or an owner element in ListBuckets.
//!
//! Endpoint rules:
//!
//! * account discovery and the pre-save probe use the connection's regional or
//!   custom endpoint, never transfer acceleration;
//! * every bucket operation uses that bucket's own region for the regional
//!   endpoint and V4 scope, with transfer acceleration winning when enabled.
//!
//! A wrong-region or redirect error is surfaced as a typed failure. The
//! adapter never extracts an endpoint from an error to route credentials.
//!
//! [`ProviderRegistry`] is a replaceable non-secret profile snapshot. A manual
//! bucket path carries its operator-entered region on the first listing
//! ([`ProviderRegistry::remember_bucket`] or
//! [`ProviderRegistry::browse_with_region`]); a successful profile save is
//! published through [`ProviderRegistry::replace_connection`] or
//! [`ProviderRegistry::replace_connections`] so the running shell needs no
//! restart. Cached sessions and learned/manual bucket regions are
//! revision-scoped and are discarded whenever a connection snapshot is
//! replaced or its credential material is invalidated.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use objport_core::browser::{
    BrowseError, BrowseErrorKind, BrowseStorageHandle, Bucket, BucketPage, Discovery,
    DiscoveryHandle, RegionMismatchDetails,
};
use objport_core::Target;
use thiserror::Error;

use crate::connections::{
    BucketEntry, Connection, ConnectionSettings, EndpointMode, Provider, ACCELERATED_ENDPOINT,
};
use crate::credentials::{CredentialError, CredentialStore, SecretString};
use objport_oss::browser::{OssBrowseStorage, OssDiscovery};
use objport_oss::{Credentials, OssConfig, OssConfigError};

/// Re-exported so the UI can show storage-class support without depending on
/// `objport_oss` directly.
pub use objport_oss::browser::{OssBrowseCapabilities, OSS_BROWSE_CAPABILITIES};

/// Static storage-class/browse capabilities for an OSS target.
pub const fn oss_browse_capabilities() -> OssBrowseCapabilities {
    OSS_BROWSE_CAPABILITIES
}

/// Construction or credential-lookup problem for a provider handle.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("the connection is not a supported OSS connection")]
    UnsupportedProvider,
    #[error("the connection has no access key id")]
    MissingAccessKeyId,
    #[error("no secret access key is saved for this connection")]
    MissingSecret,
    #[error("{0}")]
    Configuration(String),
    #[error(transparent)]
    Credential(#[from] CredentialError),
}

/// One endpoint/region pair used to build a client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointTarget {
    /// Endpoint host or explicit URL accepted by the OSS SDK (non-secret).
    pub endpoint: String,
    /// Region used in the V4 credential scope.
    pub region: String,
    /// Whether this is the transfer-acceleration endpoint.
    pub accelerated: bool,
}

/// A network probe result that is safe to show before the profile is saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionTest {
    /// Signed `ListBuckets` succeeded. Counts describe only the first page.
    Usable { buckets: usize, truncated: bool },
    /// The credentials were accepted but this identity may not list buckets.
    /// A bucket-scoped policy can still work, so the profile remains saveable.
    RestrictedListAccess {
        request_id: Option<String>,
        ec: Option<String>,
        service_code: Option<String>,
        host_id: Option<String>,
    },
    /// The connection cannot be used as supplied.
    Unusable(ProviderFailure),
}

impl ConnectionTest {
    /// True when the operator may save this connection and expect to use it.
    pub fn can_save(&self) -> bool {
        !matches!(self, Self::Unusable(_))
    }

    /// True when the probe succeeded but with reduced account permissions.
    pub fn has_restricted_list_access(&self) -> bool {
        matches!(self, Self::RestrictedListAccess { .. })
    }

    pub fn failure(&self) -> Option<&ProviderFailure> {
        match self {
            Self::Unusable(failure) => Some(failure),
            Self::Usable { .. } | Self::RestrictedListAccess { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderFailureKind {
    MissingSecret,
    InvalidAccessKey,
    SignatureMismatch,
    PermissionDenied,
    Timeout,
    RegionMismatch,
    NotFound,
    Unsupported,
    Permanent,
    Transient,
    Configuration,
}

/// Localized-facing failure data. It contains no provider message, signed URL
/// or credential material; `request_id`/`ec`/`service_code`/`host_id` are
/// opaque diagnostics. The only structured provider text retained is a
/// wrong-region triple, which the UI renders from locale strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderFailure {
    pub kind: ProviderFailureKind,
    pub request_id: Option<String>,
    pub ec: Option<String>,
    pub service_code: Option<String>,
    pub host_id: Option<String>,
    /// Present for a wrong-region response; never used to route credentials.
    pub region: Option<RegionMismatchDetails>,
}

/// Build discovery for the connection's regional/custom endpoint. No request is
/// made here.
pub fn discovery_for(
    connection: &Connection,
    secret: &SecretString,
) -> Result<DiscoveryHandle, ProviderError> {
    ProviderSession::new(connection, secret)?.discovery()
}

/// Build discovery from a secret loaded by the caller-supplied store.
pub fn discovery_from_store(
    connection: &Connection,
    store: &dyn CredentialStore,
) -> Result<DiscoveryHandle, ProviderError> {
    let secret = load_secret(connection, store)?;
    discovery_for(connection, &secret)
}

/// Build a bucket-scoped browse/upload adapter. `bucket` supplies the region
/// for the bucket-specific endpoint; the connection supplies credentials and
/// custom/acceleration policy.
pub fn browse_for(
    connection: &Connection,
    bucket: &BucketEntry,
    secret: &SecretString,
) -> Result<BrowseStorageHandle, ProviderError> {
    ProviderSession::new(connection, secret)?.browse(bucket)
}

/// Build a bucket-scoped adapter from a secret loaded by the store.
pub fn browse_from_store(
    connection: &Connection,
    bucket: &BucketEntry,
    store: &dyn CredentialStore,
) -> Result<BrowseStorageHandle, ProviderError> {
    let secret = load_secret(connection, store)?;
    browse_for(connection, bucket, &secret)
}

/// Discover a bucket target from its own reported region.
pub fn bucket_target_for_discovered(
    connection: &Connection,
    bucket: &objport_core::browser::Bucket,
) -> Result<EndpointTarget, ProviderError> {
    bucket_target(
        connection,
        &BucketEntry::new(bucket.name.clone(), bucket.region.clone()),
    )
}

/// The signed pre-save probe. It sends exactly one `ListBuckets` page and never
/// requires an account UID or an Owner element. `AccessDenied` is reported
/// separately because a connection may still be usable with bucket-scoped
/// permissions.
pub async fn test_connection(connection: &Connection, secret: &SecretString) -> ConnectionTest {
    let discovery = match discovery_for(connection, secret) {
        Ok(discovery) => discovery,
        Err(error) => {
            return ConnectionTest::Unusable(configuration_failure(error));
        }
    };
    classify_probe(discovery.list_buckets(None).await)
}

/// Load the stored secret and run the signed pre-save probe.
pub async fn test_connection_from_store(
    connection: &Connection,
    store: &dyn CredentialStore,
) -> ConnectionTest {
    let secret = match load_secret(connection, store) {
        Ok(secret) => secret,
        Err(error) => return ConnectionTest::Unusable(configuration_failure(error)),
    };
    test_connection(connection, &secret).await
}

/// A connection plus an already-constructed credential value. It keeps the
/// secret inside the SDK's redacting credential type and can build several
/// bucket clients without asking the caller to re-expose the secret.
pub struct ProviderSession {
    connection: Connection,
    credentials: Credentials,
}

impl fmt::Debug for ProviderSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderSession")
            .field("connection", &self.connection.id)
            .field("credentials", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl ProviderSession {
    /// Build the session from a supplied secret. No request is made.
    pub fn new(connection: &Connection, secret: &SecretString) -> Result<Self, ProviderError> {
        require_oss(connection)?;
        let credentials = credentials(connection, secret)?;
        Ok(Self {
            connection: connection.clone(),
            credentials,
        })
    }

    /// Load the secret from a credential store and build the session.
    pub fn from_store(
        connection: &Connection,
        store: &dyn CredentialStore,
    ) -> Result<Self, ProviderError> {
        let secret = load_secret(connection, store)?;
        Self::new(connection, &secret)
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub const fn browse_capabilities(&self) -> OssBrowseCapabilities {
        OSS_BROWSE_CAPABILITIES
    }

    /// Account-scoped discovery using the regional/custom endpoint.
    pub fn discovery(&self) -> Result<DiscoveryHandle, ProviderError> {
        let target = discovery_target(&self.connection)?;
        let discovery = OssDiscovery::new(target.endpoint, target.region, self.credentials.clone())
            .map_err(config_error)?;
        Ok(std::sync::Arc::new(discovery))
    }

    /// Bucket-scoped browse/upload adapter using the bucket's own region and
    /// the connection's acceleration/custom-endpoint policy.
    pub fn browse(&self, bucket: &BucketEntry) -> Result<BrowseStorageHandle, ProviderError> {
        let target = bucket_target(&self.connection, bucket)?;
        let config = OssConfig::new(bucket.name.trim(), target.region.clone())
            .with_endpoint(target.endpoint.clone());
        let storage =
            OssBrowseStorage::new(config, self.credentials.clone()).map_err(config_error)?;
        Ok(std::sync::Arc::new(storage))
    }

    /// Build a bucket handle from a discovered bucket's reported region.
    pub fn browse_discovered(
        &self,
        bucket: &objport_core::browser::Bucket,
    ) -> Result<BrowseStorageHandle, ProviderError> {
        self.browse(&BucketEntry::new(
            bucket.name.clone(),
            bucket.region.clone(),
        ))
    }

    /// Signed pre-save probe using the account-level endpoint.
    pub async fn test(&self) -> ConnectionTest {
        let discovery = match self.discovery() {
            Ok(discovery) => discovery,
            Err(error) => return ConnectionTest::Unusable(configuration_failure(error)),
        };
        classify_probe(discovery.list_buckets(None).await)
    }
}

/// A small snapshot registry for the Shell. It maps a saved connection id and
/// bucket name to provider handles, loading the shared secret lazily from the
/// supplied store and caching the session. Construct a new registry (or call
/// [`Self::replace_connections`] / [`Self::replace_connection`]) when the
/// saved profile changes.
pub struct ProviderRegistry {
    state: Arc<Mutex<RegistryState>>,
    credentials: Arc<dyn CredentialStore>,
}

/// One connection snapshot plus the caches derived from it.
///
/// `revision` is bumped whenever a connection snapshot is installed or its
/// credential material is invalidated. Cached sessions and bucket regions
/// carry the revision they were built under, so a result from an in-flight
/// request that started before an edit is never reused for the new profile.
#[derive(Default)]
struct RegistryState {
    connections: BTreeMap<String, Connection>,
    revisions: BTreeMap<String, u64>,
    sessions: BTreeMap<String, CachedSession>,
    /// Regions learned from `ListBuckets` or entered manually, keyed by
    /// connection id and bucket name. This makes discovered buckets usable
    /// without requiring the operator to add every bucket to the profile first.
    discovered: BTreeMap<(String, String), DiscoveredRegion>,
    next_revision: u64,
}

impl RegistryState {
    fn bump_revision(&mut self) -> u64 {
        self.next_revision = self.next_revision.wrapping_add(1).max(1);
        self.next_revision
    }

    fn invalidate_connection(&mut self, connection_id: &str) {
        self.sessions.remove(connection_id);
        self.discovered
            .retain(|(current, _), _| current != connection_id);
        let revision = self.bump_revision();
        self.revisions.insert(connection_id.to_owned(), revision);
    }
}

struct CachedSession {
    revision: u64,
    session: Arc<ProviderSession>,
}

struct DiscoveredRegion {
    region: String,
    revision: u64,
}

struct TrackingDiscovery {
    inner: DiscoveryHandle,
    connection_id: String,
    revision: u64,
    state: Arc<Mutex<RegistryState>>,
}

impl TrackingDiscovery {
    fn remember(&self, buckets: &[Bucket]) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        // A discovery request that started before a profile/credential change
        // must not write a stale region into the new snapshot's cache.
        if state.revisions.get(&self.connection_id).copied() != Some(self.revision) {
            return;
        }
        for bucket in buckets {
            if !bucket.name.trim().is_empty() && !bucket.region.trim().is_empty() {
                state.discovered.insert(
                    (self.connection_id.clone(), bucket.name.clone()),
                    DiscoveredRegion {
                        region: bucket.region.clone(),
                        revision: self.revision,
                    },
                );
            }
        }
    }
}

#[async_trait]
impl Discovery for TrackingDiscovery {
    async fn list_buckets(&self, cursor: Option<&str>) -> Result<BucketPage, BrowseError> {
        let page = self.inner.list_buckets(cursor).await?;
        self.remember(&page.buckets);
        Ok(page)
    }

    fn browse_target(&self, bucket: &Bucket) -> Result<Target, BrowseError> {
        self.remember(std::slice::from_ref(bucket));
        self.inner.browse_target(bucket)
    }
}

impl fmt::Debug for ProviderRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRegistry")
            .field(
                "connections",
                &self
                    .state
                    .lock()
                    .map(|state| state.connections.keys().cloned().collect::<Vec<String>>())
                    .unwrap_or_default(),
            )
            .field("credentials", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl ProviderRegistry {
    pub fn new(
        connections: impl IntoIterator<Item = Connection>,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        let mut state = RegistryState::default();
        for connection in connections {
            let id = connection.id.as_str().to_owned();
            let revision = state.bump_revision();
            state.revisions.insert(id.clone(), revision);
            state.connections.insert(id, connection);
        }
        Self {
            state: Arc::new(Mutex::new(state)),
            credentials,
        }
    }

    /// Snapshot the saved profile. The registry does not observe later edits to
    /// the profile unless the caller replaces the snapshot.
    pub fn from_settings(
        settings: &ConnectionSettings,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        Self::new(settings.connections().iter().cloned(), credentials)
    }

    /// Replace the complete profile snapshot and invalidate every cached
    /// session and learned/manual bucket region. This works through `&self`,
    /// so an `Arc<dyn BrowserProvider>` can observe saved profile edits without
    /// rebuilding the shell.
    ///
    /// The new snapshot is installed even if a caller holds an older registry
    /// handle; sessions built before this call carry an older revision and are
    /// never reused for the new profile.
    pub fn replace_connections(&self, connections: impl IntoIterator<Item = Connection>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let next = connections
            .into_iter()
            .map(|connection| (connection.id.as_str().to_owned(), connection))
            .collect::<BTreeMap<_, _>>();
        state.connections = next;
        state.sessions.clear();
        state.discovered.clear();
        // Retain only the new profile's ids and rotate each revision so
        // in-flight discovery results from the previous snapshot cannot
        // populate the fresh cache.
        let ids = state.connections.keys().cloned().collect::<Vec<_>>();
        state.revisions.clear();
        for id in ids {
            let revision = state.bump_revision();
            state.revisions.insert(id, revision);
        }
    }

    /// Atomically replace one connection snapshot while keeping the other
    /// connections and their cached sessions intact. The session and all
    /// learned/manual bucket regions for this connection are invalidated, so
    /// the next lookup reloads the secret and resolves buckets from the new
    /// profile bucket list. A bucket that is not in the new list must be
    /// [`Self::remember_bucket`] (or [`Self::browse_with_region`]) again.
    ///
    /// Call this with the *persisted* [`Connection`] after adding a manual
    /// bucket, or after editing endpoint/region/access-key settings. This is
    /// the post-save half of the denied-discovery flow; see
    /// [`Self::remember_bucket`] for the pre-save first listing.
    pub fn replace_connection(&self, connection: Connection) {
        let connection_id = connection.id.as_str().to_owned();
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.invalidate_connection(&connection_id);
        state.connections.insert(connection_id, connection);
    }

    /// Drop the cached session and learned/manual regions for every connection
    /// that uses `access_key_id`. Use this after a Keychain secret is rotated
    /// for the same access key ID, where the non-secret profile is unchanged.
    /// Other access keys keep their sessions entirely.
    pub fn invalidate_credentials(&self, access_key_id: &str) {
        let access_key_id = access_key_id.trim();
        if access_key_id.is_empty() {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let ids = state
            .connections
            .iter()
            .filter(|(_, connection)| connection.access_key_id.trim() == access_key_id)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            state.sessions.remove(&id);
            state
                .discovered
                .retain(|(connection, _), _| connection != &id);
            let revision = state.bump_revision();
            state.revisions.insert(id.clone(), revision);
        }
    }

    pub fn connection(&self, connection_id: &str) -> Option<Connection> {
        self.state
            .lock()
            .ok()?
            .connections
            .get(connection_id)
            .cloned()
    }

    /// Build or reuse a session for the connection. A missing secret or invalid
    /// configuration yields `None`; the UI shows the connection as unavailable
    /// and can call [`test_connection_from_store`] for a typed explanation.
    pub fn session(&self, connection_id: &str) -> Option<Arc<ProviderSession>> {
        let revision = self
            .state
            .lock()
            .ok()?
            .revisions
            .get(connection_id)
            .copied()?;
        let session = self.session_at(connection_id, revision)?;
        self.revision_is_current(connection_id, revision)
            .then_some(session)
    }

    /// Build or reuse a session for an exact snapshot revision. Returns `None`
    /// when a newer profile snapshot has been installed, so a caller that
    /// resolved a bucket region under an older revision cannot silently pair it
    /// with newer settings.
    fn session_at(&self, connection_id: &str, revision: u64) -> Option<Arc<ProviderSession>> {
        if let Some(cached) = self.cached_session_at(connection_id, revision) {
            return Some(cached);
        }
        let connection = {
            let state = self.state.lock().ok()?;
            if state.revisions.get(connection_id).copied() != Some(revision) {
                return None;
            }
            state.connections.get(connection_id)?.clone()
        };
        let session =
            Arc::new(ProviderSession::from_store(&connection, self.credentials.as_ref()).ok()?);
        if let Ok(mut state) = self.state.lock() {
            // A concurrent profile edit won the race: insert only when the
            // snapshot this session was built from is still current.
            if state.revisions.get(connection_id).copied() != Some(revision) {
                return None;
            }
            state.sessions.insert(
                connection_id.to_owned(),
                CachedSession {
                    revision,
                    session: Arc::clone(&session),
                },
            );
        }
        Some(session)
    }

    fn cached_session_at(
        &self,
        connection_id: &str,
        revision: u64,
    ) -> Option<Arc<ProviderSession>> {
        let state = self.state.lock().ok()?;
        if state.revisions.get(connection_id).copied() != Some(revision) {
            return None;
        }
        state
            .sessions
            .get(connection_id)
            .filter(|cached| cached.revision == revision)
            .map(|cached| Arc::clone(&cached.session))
    }

    fn session_entry(&self, connection_id: &str) -> Option<(u64, Arc<ProviderSession>)> {
        let revision = self
            .state
            .lock()
            .ok()?
            .revisions
            .get(connection_id)
            .copied()?;
        let session = self.session_at(connection_id, revision)?;
        if self
            .state
            .lock()
            .ok()?
            .revisions
            .get(connection_id)
            .copied()
            != Some(revision)
        {
            return None;
        }
        Some((revision, session))
    }

    fn revision_is_current(&self, connection_id: &str, revision: u64) -> bool {
        self.state
            .lock()
            .map(|state| state.revisions.get(connection_id).copied() == Some(revision))
            .unwrap_or(false)
    }

    fn remember_region(
        &self,
        connection_id: &str,
        bucket_name: &str,
        region: &str,
        revision: u64,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.revisions.get(connection_id).copied() != Some(revision) {
            return false;
        }
        state.discovered.insert(
            (connection_id.to_owned(), bucket_name.to_owned()),
            DiscoveredRegion {
                region: region.to_owned(),
                revision,
            },
        );
        true
    }

    /// Account-scoped discovery for a saved connection. The returned handle
    /// records the bucket regions it observes so [`Self::browse`] can open a
    /// discovered bucket that is not in the saved bucket list.
    pub fn discovery(&self, connection_id: &str) -> Option<DiscoveryHandle> {
        let (revision, session) = self.session_entry(connection_id)?;
        let inner = session.discovery().ok()?;
        if !self.revision_is_current(connection_id, revision) {
            return None;
        }
        Some(Arc::new(TrackingDiscovery {
            inner,
            connection_id: connection_id.to_owned(),
            revision,
            state: Arc::clone(&self.state),
        }))
    }

    /// Record a bucket region entered manually (for example after a denied
    /// `ListBuckets`). The shell's quick manual-bucket path can call this so
    /// later [`Self::browse`] calls can open that bucket before the profile is
    /// saved. Returns the ready-to-use handle for the first listing; the result
    /// is `None` when the connection is unknown/unavailable or the region is
    /// empty.
    pub fn remember_bucket(
        &self,
        connection_id: &str,
        bucket_name: &str,
        region: &str,
    ) -> Option<BrowseStorageHandle> {
        let bucket_name = bucket_name.trim();
        let region = region.trim();
        if bucket_name.is_empty() || region.is_empty() {
            return None;
        }
        let (revision, session) = self.session_entry(connection_id)?;
        let handle = session
            .browse(&BucketEntry::new(bucket_name, region))
            .ok()?;
        if !self.remember_region(connection_id, bucket_name, region, revision) {
            return None;
        }
        self.revision_is_current(connection_id, revision)
            .then_some(handle)
    }

    /// Bucket-scoped handle with an explicitly supplied region. This is the
    /// unrestricted form for a manually entered bucket that is not in the
    /// saved profile; the region still comes from the operator, never from an
    /// error response. It is also safe for every ordinary listing when the
    /// caller already holds a `BucketId`/region, including before any profile
    /// save.
    pub fn browse_with_region(
        &self,
        connection_id: &str,
        bucket_name: &str,
        region: &str,
    ) -> Option<BrowseStorageHandle> {
        let bucket_name = bucket_name.trim();
        let region = region.trim();
        if bucket_name.is_empty() || region.is_empty() {
            return None;
        }
        let (revision, session) = self.session_entry(connection_id)?;
        let handle = session
            .browse(&BucketEntry::new(bucket_name, region))
            .ok()?;
        self.revision_is_current(connection_id, revision)
            .then_some(handle)
    }

    /// Signed `ListBuckets` probe using the saved connection's secret.
    pub async fn test(&self, connection_id: &str) -> ConnectionTest {
        match self.session(connection_id) {
            Some(session) => session.test().await,
            None => match self.connection(connection_id) {
                Some(connection) => {
                    test_connection_from_store(&connection, self.credentials.as_ref()).await
                }
                None => ConnectionTest::Unusable(ProviderFailure {
                    kind: ProviderFailureKind::Configuration,
                    request_id: None,
                    ec: None,
                    service_code: None,
                    host_id: None,
                    region: None,
                }),
            },
        }
    }

    /// Bucket-scoped browse/upload handle. The bucket's region is resolved from
    /// the saved connection's bucket list first, then from a region learned by
    /// discovery or supplied through [`Self::remember_bucket`]. For a manual
    /// bucket, call [`Self::remember_bucket`] (or [`Self::browse_with_region`])
    /// on the first listing instead of relying on an unconfigured snapshot.
    pub fn browse(&self, connection_id: &str, bucket_name: &str) -> Option<BrowseStorageHandle> {
        let bucket_name = bucket_name.trim();
        if bucket_name.is_empty() {
            return None;
        }
        // Read the snapshot, its revision and the bucket region while holding
        // one lock so a concurrent profile replacement cannot mix them.
        let (revision, region) = {
            let state = self.state.lock().ok()?;
            let revision = state.revisions.get(connection_id).copied()?;
            let saved_region = state
                .connections
                .get(connection_id)?
                .buckets
                .iter()
                .find(|bucket| bucket.name == bucket_name)
                .map(|bucket| bucket.region.clone());
            let region = match saved_region {
                Some(region) => region,
                None => state
                    .discovered
                    .get(&(connection_id.to_owned(), bucket_name.to_owned()))
                    .filter(|entry| entry.revision == revision)
                    .map(|entry| entry.region.clone())?,
            };
            (revision, region)
        };
        // Pair the region with the exact snapshot revision it came from; a
        // concurrent profile change must not mix old region with new credentials.
        let session = self.session_at(connection_id, revision)?;
        let handle = session
            .browse(&BucketEntry::new(bucket_name, region))
            .ok()?;
        self.revision_is_current(connection_id, revision)
            .then_some(handle)
    }
}

impl crate::ui::BrowserProvider for ProviderRegistry {
    fn discovery(&self, connection: &str) -> Option<DiscoveryHandle> {
        ProviderRegistry::discovery(self, connection)
    }

    fn browse(&self, connection: &str, bucket: &str) -> Option<BrowseStorageHandle> {
        ProviderRegistry::browse(self, connection, bucket)
    }

    fn browse_with_region(
        &self,
        connection: &str,
        bucket: &str,
        region: &str,
    ) -> Option<BrowseStorageHandle> {
        ProviderRegistry::browse_with_region(self, connection, bucket, region)
    }

    fn replace_connection(&self, connection: &Connection) {
        ProviderRegistry::replace_connection(self, connection.clone());
    }

    fn refresh_connections(&self, connections: &[Connection]) {
        self.replace_connections(connections.iter().cloned());
    }
}

/// Regional/custom endpoint used by discovery and the pre-save probe.
/// Transfer acceleration deliberately does not apply to account-level requests.
pub fn discovery_target(connection: &Connection) -> Result<EndpointTarget, ProviderError> {
    require_oss(connection)?;
    let region = normalize_region(&connection.default_region)
        .ok_or_else(|| ProviderError::Configuration("default region is invalid".into()))?;
    let endpoint = match &connection.endpoint {
        EndpointMode::Custom { endpoint } => endpoint.clone(),
        EndpointMode::Auto => format!("oss-{region}.aliyuncs.com"),
    };
    Ok(EndpointTarget {
        endpoint,
        region,
        accelerated: false,
    })
}

/// Bucket-specific endpoint. Acceleration wins; otherwise a custom endpoint is
/// honored; otherwise the host is derived from the bucket's own region.
pub fn bucket_target(
    connection: &Connection,
    bucket: &BucketEntry,
) -> Result<EndpointTarget, ProviderError> {
    require_oss(connection)?;
    let region = normalize_region(&bucket.region)
        .ok_or_else(|| ProviderError::Configuration("bucket region is invalid".into()))?;
    let bucket_name = bucket.name.trim();
    if bucket_name.is_empty() {
        return Err(ProviderError::Configuration("bucket name is empty".into()));
    }
    if connection.transfer_acceleration {
        return Ok(EndpointTarget {
            endpoint: ACCELERATED_ENDPOINT.to_owned(),
            region,
            accelerated: true,
        });
    }
    let endpoint = match &connection.endpoint {
        EndpointMode::Custom { endpoint } => endpoint.clone(),
        EndpointMode::Auto => format!("oss-{region}.aliyuncs.com"),
    };
    Ok(EndpointTarget {
        endpoint,
        region,
        accelerated: false,
    })
}

fn require_oss(connection: &Connection) -> Result<(), ProviderError> {
    if matches!(connection.provider, Provider::AlibabaOss) {
        Ok(())
    } else {
        Err(ProviderError::UnsupportedProvider)
    }
}

fn credentials(
    connection: &Connection,
    secret: &SecretString,
) -> Result<Credentials, ProviderError> {
    let access_key_id = connection.access_key_id.trim();
    if access_key_id.is_empty() {
        return Err(ProviderError::MissingAccessKeyId);
    }
    if secret.is_empty() {
        return Err(ProviderError::MissingSecret);
    }
    Ok(Credentials::new(
        access_key_id.to_owned(),
        secret.expose_secret().to_owned(),
    ))
}

fn load_secret(
    connection: &Connection,
    store: &dyn CredentialStore,
) -> Result<SecretString, ProviderError> {
    if connection.access_key_id.trim().is_empty() {
        return Err(ProviderError::MissingAccessKeyId);
    }
    match store.load(connection.access_key_id.trim())? {
        Some(secret) if !secret.is_empty() => Ok(secret),
        Some(_) | None => Err(ProviderError::MissingSecret),
    }
}

fn config_error(error: OssConfigError) -> ProviderError {
    // The SDK configuration error text is local and non-secret. It is retained
    // for a better construction message, but never includes credential values.
    ProviderError::Configuration(error.to_string())
}

fn classify_probe(
    result: Result<objport_core::browser::BucketPage, BrowseError>,
) -> ConnectionTest {
    match result {
        Ok(page) => ConnectionTest::Usable {
            buckets: page.buckets.len(),
            truncated: page.next.is_some(),
        },
        Err(error) if matches!(&error.kind, BrowseErrorKind::PermissionDenied) => {
            let service_code = error.service_code().map(str::to_owned);
            let host_id = error.host_id().map(str::to_owned);
            ConnectionTest::RestrictedListAccess {
                request_id: error.request_id,
                ec: error.error_code,
                service_code,
                host_id,
            }
        }
        Err(error) => ConnectionTest::Unusable(failure_from_browse(error)),
    }
}

fn failure_from_browse(error: BrowseError) -> ProviderFailure {
    let kind = match &error.kind {
        BrowseErrorKind::InvalidAccessKey => ProviderFailureKind::InvalidAccessKey,
        BrowseErrorKind::SignatureMismatch => ProviderFailureKind::SignatureMismatch,
        BrowseErrorKind::PermissionDenied => ProviderFailureKind::PermissionDenied,
        BrowseErrorKind::Timeout => ProviderFailureKind::Timeout,
        BrowseErrorKind::RegionMismatch(_) => ProviderFailureKind::RegionMismatch,
        BrowseErrorKind::Versioning => ProviderFailureKind::Permanent,
        BrowseErrorKind::NotRestored => ProviderFailureKind::Permanent,
        BrowseErrorKind::AlreadyExists => ProviderFailureKind::Permanent,
        BrowseErrorKind::NotFound => ProviderFailureKind::NotFound,
        BrowseErrorKind::RangeInvalid => ProviderFailureKind::Permanent,
        BrowseErrorKind::Integrity => ProviderFailureKind::Permanent,
        BrowseErrorKind::Unsupported => ProviderFailureKind::Unsupported,
        BrowseErrorKind::Transient => ProviderFailureKind::Transient,
        BrowseErrorKind::Permanent => ProviderFailureKind::Permanent,
    };
    let region = match &error.kind {
        BrowseErrorKind::RegionMismatch(details) => Some((**details).clone()),
        _ => None,
    };
    let service_code = error.service_code().map(str::to_owned);
    let host_id = error.host_id().map(str::to_owned);
    ProviderFailure {
        kind,
        request_id: error.request_id,
        ec: error.error_code,
        service_code,
        host_id,
        region,
    }
}

fn configuration_failure(error: ProviderError) -> ProviderFailure {
    let kind = match &error {
        ProviderError::MissingSecret => ProviderFailureKind::MissingSecret,
        ProviderError::MissingAccessKeyId => ProviderFailureKind::Configuration,
        ProviderError::UnsupportedProvider => ProviderFailureKind::Unsupported,
        ProviderError::Configuration(_) | ProviderError::Credential(_) => {
            ProviderFailureKind::Configuration
        }
    };
    // The Display/Debug text of a configuration or credential error is English
    // adapter prose and may quote local details. Keep only the originating
    // typed kind; the dialog renders a localized message for it.
    ProviderFailure {
        kind,
        request_id: None,
        ec: None,
        service_code: None,
        host_id: None,
        region: None,
    }
}

fn normalize_region(raw: &str) -> Option<String> {
    let mut value = raw.trim().to_ascii_lowercase();
    if let Some(rest) = value.strip_suffix(".aliyuncs.com") {
        value = rest.to_owned();
    }
    if let Some(rest) = value.strip_prefix("oss-") {
        value = rest.to_owned();
    }
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return None;
    }
    Some(value)
}

impl fmt::Display for ProviderFailureKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MissingSecret => "missing_secret",
            Self::InvalidAccessKey => "invalid_access_key",
            Self::SignatureMismatch => "signature_mismatch",
            Self::PermissionDenied => "permission_denied",
            Self::Timeout => "timeout",
            Self::RegionMismatch => "region_mismatch",
            Self::NotFound => "not_found",
            Self::Unsupported => "unsupported",
            Self::Permanent => "permanent",
            Self::Transient => "transient",
            Self::Configuration => "configuration",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::{
        ConnectionId, ConnectionSettings, ConnectionsProfile, ConnectionsStore,
        ConnectionsStoreError, DEFAULT_CONNECTION_REGION,
    };
    use crate::credentials::memory::MemoryCredentialStore;

    fn connection(acceleration: bool) -> Connection {
        Connection {
            id: ConnectionId::from_stored("conn-test").unwrap(),
            label: "Test".into(),
            provider: Provider::AlibabaOss,
            access_key_id: "AK-EXAMPLE".into(),
            default_region: "cn-hangzhou".into(),
            endpoint: EndpointMode::Auto,
            transfer_acceleration: acceleration,
            buckets: vec![BucketEntry::new("photos", "ap-southeast-1")],
        }
    }

    #[test]
    fn account_discovery_uses_default_region_not_bucket_or_acceleration() {
        let mut saved = connection(true);
        saved.default_region = "cn-shanghai".into();
        let target = discovery_target(&saved).unwrap();
        assert_eq!(target.region, "cn-shanghai");
        assert_eq!(target.endpoint, "oss-cn-shanghai.aliyuncs.com");
        assert!(!target.accelerated);
    }

    #[test]
    fn bucket_endpoint_uses_the_bucket_region_and_acceleration_wins() {
        let saved = connection(false);
        let target = bucket_target(&saved, &saved.buckets[0]).unwrap();
        assert_eq!(target.region, "ap-southeast-1");
        assert_eq!(target.endpoint, "oss-ap-southeast-1.aliyuncs.com");
        assert!(!target.accelerated);

        let accelerated = bucket_target(&connection(true), &connection(true).buckets[0]).unwrap();
        assert_eq!(accelerated.region, "ap-southeast-1");
        assert_eq!(accelerated.endpoint, ACCELERATED_ENDPOINT);
        assert!(accelerated.accelerated);
    }

    #[test]
    fn custom_endpoint_is_used_without_rewriting_the_bucket_region() {
        let mut saved = connection(false);
        saved.endpoint = EndpointMode::custom("https://proxy.example.test");
        let target = bucket_target(&saved, &saved.buckets[0]).unwrap();
        assert_eq!(target.endpoint, "https://proxy.example.test");
        assert_eq!(target.region, "ap-southeast-1");
    }

    #[test]
    fn regions_with_an_oss_prefix_or_endpoint_suffix_are_normalized() {
        assert_eq!(
            normalize_region("oss-cn-hangzhou").as_deref(),
            Some("cn-hangzhou")
        );
        assert_eq!(
            normalize_region("oss-cn-hangzhou.aliyuncs.com").as_deref(),
            Some("cn-hangzhou")
        );
        assert_eq!(normalize_region("").as_deref(), None);
        assert_eq!(normalize_region("Bad Region").as_deref(), None);
    }

    #[test]
    fn session_from_store_loads_the_secret_without_network() {
        let saved = connection(false);
        let store = MemoryCredentialStore::new();
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let session = ProviderSession::from_store(&saved, &store).unwrap();
        assert!(session.discovery().is_ok());
        assert!(session.browse(&saved.buckets[0]).is_ok());
        assert!(session
            .browse_discovered(
                &objport_core::browser::Bucket::new("photos", "cn-hangzhou").unwrap()
            )
            .is_ok());
    }

    #[test]
    fn registry_maps_saved_connection_and_bucket_without_network() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        assert!(registry.discovery(saved.id.as_str()).is_some());
        assert!(registry.browse(saved.id.as_str(), "photos").is_some());
        assert!(registry
            .browse(saved.id.as_str(), "not-configured")
            .is_none());
        assert!(registry.discovery("missing").is_none());
        let first = registry.session(saved.id.as_str()).unwrap();
        let second = registry.session(saved.id.as_str()).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn registry_can_be_passed_to_the_shell_as_a_browser_provider() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry: Arc<dyn crate::ui::BrowserProvider> =
            Arc::new(ProviderRegistry::new(vec![saved.clone()], store));
        assert!(registry.discovery(saved.id.as_str()).is_some());
        assert!(registry.browse(saved.id.as_str(), "photos").is_some());
    }

    #[derive(Clone, Default)]
    struct MemoryProfileStore {
        state: Arc<Mutex<Option<ConnectionsProfile>>>,
    }

    impl ConnectionsStore for MemoryProfileStore {
        fn load(&self) -> Result<Option<ConnectionsProfile>, ConnectionsStoreError> {
            Ok(self.state.lock().unwrap().clone())
        }

        fn save(&self, profile: &ConnectionsProfile) -> Result<(), ConnectionsStoreError> {
            *self.state.lock().unwrap() = Some(profile.clone());
            Ok(())
        }
    }

    #[test]
    fn persisted_manual_bucket_update_reaches_the_runtime_provider() {
        let mut saved = connection(false);
        saved.buckets.clear();
        let credentials = Arc::new(MemoryCredentialStore::new());
        credentials
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let profile_store = MemoryProfileStore::default();
        profile_store
            .save(&ConnectionsProfile {
                connections: vec![saved.clone()],
                ..ConnectionsProfile::default()
            })
            .unwrap();
        let mut settings =
            ConnectionSettings::new(Box::new(profile_store.clone()), credentials.clone());
        let registry = ProviderRegistry::from_settings(&settings, credentials);
        assert!(registry.browse(saved.id.as_str(), "manual-sg").is_none());

        // This is the persistence call the shell's manual-bucket worker makes.
        let current = settings.connection(&saved.id).unwrap().clone();
        let mut draft = current.draft();
        draft
            .buckets
            .push(BucketEntry::new("manual-sg", "ap-southeast-1"));
        let update = settings
            .update_connection(&saved.id, &draft, None)
            .expect("in-memory profile save");
        assert!(update.connection.bucket_entry("manual-sg").is_some());

        // Publish the returned saved Connection to the running provider; this
        // is the missing post-save step that used to require a restart.
        registry.replace_connection(update.connection);
        assert!(registry.browse(saved.id.as_str(), "manual-sg").is_some());

        // The profile itself is durable in this fake store, and a later load
        // also contains the bucket.
        let reloaded = ConnectionSettings::new(
            Box::new(profile_store),
            Arc::new(MemoryCredentialStore::new()),
        );
        assert!(reloaded
            .connection(&saved.id)
            .unwrap()
            .bucket_entry("manual-sg")
            .is_some());
    }

    #[test]
    fn bucket_list_only_update_invalidates_regions_and_rebuilds_session() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        let session = registry.session(saved.id.as_str()).unwrap();
        assert!(registry
            .remember_bucket(saved.id.as_str(), "unsaved", "ap-southeast-1")
            .is_some());
        let mut updated = saved.clone();
        updated
            .buckets
            .push(BucketEntry::new("persisted", "cn-shanghai"));
        registry.replace_connection(updated);
        assert!(!Arc::ptr_eq(
            &session,
            &registry.session(saved.id.as_str()).unwrap()
        ));
        assert!(registry.browse(saved.id.as_str(), "unsaved").is_none());
        assert!(registry.browse(saved.id.as_str(), "persisted").is_some());
        assert!(registry.browse(saved.id.as_str(), "photos").is_some());
    }

    #[test]
    fn full_profile_refresh_makes_a_saved_bucket_visible_without_a_restart() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        let old_session = registry.session(saved.id.as_str()).unwrap();
        assert!(registry
            .remember_bucket(saved.id.as_str(), "unsaved", "ap-southeast-1")
            .is_some());
        let mut updated = saved.clone();
        updated
            .buckets
            .push(BucketEntry::new("persisted", "cn-shanghai"));
        registry.replace_connections(vec![updated]);
        let refreshed = registry.session(saved.id.as_str()).unwrap();
        assert!(!Arc::ptr_eq(&old_session, &refreshed));
        assert!(registry.browse(saved.id.as_str(), "persisted").is_some());
        assert!(registry.browse(saved.id.as_str(), "unsaved").is_none());
    }

    #[test]
    fn registry_replace_connections_clears_the_session_cache() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        assert!(registry.session(saved.id.as_str()).is_some());
        registry.replace_connections(Vec::new());
        assert!(registry.connection(saved.id.as_str()).is_none());
        assert!(registry.session(saved.id.as_str()).is_none());
    }

    #[test]
    fn registry_probe_uses_the_saved_secret_and_signed_list_buckets() {
        let (endpoint, worker) = one_shot(
            "200 OK",
            "<ListAllMyBucketsResult><Buckets/></ListAllMyBucketsResult>",
        );
        let mut saved = connection(false);
        saved.endpoint = EndpointMode::custom(endpoint);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(registry.test(saved.id.as_str()));
        let request = worker.join().unwrap();
        assert_eq!(
            result,
            ConnectionTest::Usable {
                buckets: 0,
                truncated: false
            }
        );
        assert!(request.starts_with("GET /?max-keys=1000 HTTP/1.1"));
    }

    #[test]
    fn session_debug_never_renders_the_secret_or_access_key() {
        let saved = connection(false);
        let secret = SecretString::new("synthetic-secret");
        let session = ProviderSession::new(&saved, &secret).unwrap();
        let rendered = format!("{session:?}");
        assert!(rendered.contains("ProviderSession"));
        assert!(!rendered.contains("synthetic-secret"));
        assert!(!rendered.contains("AK-EXAMPLE"));
    }

    #[test]
    fn registry_can_open_a_manually_entered_bucket_region() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        assert!(registry
            .browse(saved.id.as_str(), "manual-bucket")
            .is_none());
        registry.remember_bucket(saved.id.as_str(), "manual-bucket", "ap-southeast-1");
        assert!(registry
            .browse(saved.id.as_str(), "manual-bucket")
            .is_some());
        assert!(registry
            .browse_with_region(saved.id.as_str(), "other-bucket", "cn-shanghai")
            .is_some());
    }

    #[test]
    fn registry_without_a_saved_secret_is_unavailable() {
        let saved = connection(false);
        let registry =
            ProviderRegistry::new(vec![saved.clone()], Arc::new(MemoryCredentialStore::new()));
        assert!(registry.discovery(saved.id.as_str()).is_none());
        assert!(registry.browse(saved.id.as_str(), "photos").is_none());
    }

    #[test]
    fn denied_discovery_then_manual_region_lists_without_restart() {
        let denied = "<Error><Code>AccessDenied</Code><Message>reflected secret</Message>\
                      <RequestId>request-denied</RequestId><EC>ec-denied</EC></Error>";
        let listing = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                       <ListBucketResult><Name>manual-sg</Name>\
                       <IsTruncated>false</IsTruncated>\
                       <Contents><Key>manual.txt</Key><LastModified>\
                       2026-12-03T10:00:00.000Z</LastModified><ETag>\"ETAG\"</ETag>\
                       <Size>12</Size><StorageClass>Standard</StorageClass></Contents>\
                       </ListBucketResult>";
        let (endpoint, worker) =
            scripted_server(vec![("403 Forbidden", denied), ("200 OK", listing)]);

        let mut saved = connection(false);
        saved.endpoint = EndpointMode::custom(endpoint);
        saved.buckets.clear();
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = Arc::new(ProviderRegistry::new(vec![saved.clone()], store));
        let provider: Arc<dyn crate::ui::BrowserProvider> = registry.clone();

        let connection_id = crate::browser_state::ConnectionId::new(saved.id.as_str().to_owned());
        let mut browser = crate::browser_state::BrowserState::new();
        browser.add_connection(connection_id.clone(), "Test");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let discovery = registry.discovery(saved.id.as_str()).expect("discovery");
        let job = browser
            .request_discovery(&connection_id)
            .expect("initial discovery job");
        let result = runtime.block_on(crate::browser_state::fetch_bucket_page(
            discovery.as_ref(),
            &job,
        ));
        assert!(browser.apply_bucket_page(&job, result));
        assert!(matches!(
            browser.discovery_status(&connection_id),
            Some(crate::browser_state::DiscoveryStatus::Denied(_))
        ));
        assert!(browser.manual_bucket_allowed(&connection_id));

        // The profile still has no bucket. The shell adds the manual bucket,
        // then asks the provider for its first listing with the chosen region
        // through the BrowserProvider seam (`resolve_bucket`).
        let manual = browser
            .add_manual_bucket(&connection_id, "manual-sg", "ap-southeast-1")
            .expect("manual bucket");
        assert!(provider.browse(saved.id.as_str(), "manual-sg").is_none());
        let handle = provider
            .browse_with_region(saved.id.as_str(), "manual-sg", "ap-southeast-1")
            .expect("region-aware provider seam");
        assert_eq!(
            handle.target().scope(),
            "provider=oss\u{1f}bucket=manual-sg\u{1f}region=ap-southeast-1"
        );
        let folder = crate::browser_state::FolderId::root(manual.clone());
        let open = browser.open_folder(folder);
        let list_job = open.list.expect("first folder listing");
        let page = runtime
            .block_on(crate::browser_state::fetch_list_page(
                handle.as_ref(),
                &list_job,
            ))
            .expect("manual bucket lists immediately");
        assert_eq!(page.objects.len(), 1);
        assert_eq!(page.objects[0].key.as_str(), "manual.txt");

        // The explicit remember path additionally supports older name-only
        // call sites until a profile snapshot is published.
        assert!(registry
            .remember_bucket(saved.id.as_str(), "manual-sg", "ap-southeast-1")
            .is_some());
        assert!(provider.browse(saved.id.as_str(), "manual-sg").is_some());

        // The saved profile now contains the bucket. Replacing this one
        // snapshot is the post-save provider update; no restart is needed.
        let mut persisted = saved.clone();
        persisted
            .buckets
            .push(BucketEntry::new("manual-sg", "ap-southeast-1"));
        registry.replace_connection(persisted);
        let after_save = registry
            .browse(saved.id.as_str(), "manual-sg")
            .expect("the persisted bucket is visible without a restart");
        assert_eq!(
            after_save.target().scope(),
            "provider=oss\u{1f}bucket=manual-sg\u{1f}region=ap-southeast-1"
        );

        let requests = worker.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /?max-keys=1000 HTTP/1.1"));
        assert!(requests[1].starts_with("GET /manual-sg/?"));
        assert!(requests[1].contains("list-type=2"));
        assert!(
            requests[1].contains("/ap-southeast-1/oss/"),
            "the manually chosen region must scope the V4 signature"
        );
    }

    #[test]
    fn replacing_one_connection_invalidates_only_its_session_and_remote_regions() {
        // Construction and handle building make no request, so a closed loopback
        // port is enough; this test must not contact even a synthetic server.
        let mut first = connection(false);
        first.endpoint = EndpointMode::custom("http://127.0.0.1:1");
        let mut second = connection(false);
        second.id = ConnectionId::from_stored("conn-other").unwrap();
        second.access_key_id = "AK-OTHER".into();
        second.endpoint = EndpointMode::custom("http://127.0.0.1:2");

        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&first.access_key_id, &SecretString::new("first-secret"))
            .unwrap();
        store
            .save(&second.access_key_id, &SecretString::new("second-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![first.clone(), second.clone()], store);
        let first_session = registry.session(first.id.as_str()).unwrap();
        let first_handle = registry
            .remember_bucket(first.id.as_str(), "first-bucket", "cn-beijing")
            .unwrap();
        registry
            .discovery(first.id.as_str())
            .unwrap()
            .browse_target(&Bucket::new("first-remote", "cn-shanghai").unwrap())
            .unwrap();
        assert!(registry.browse(first.id.as_str(), "first-remote").is_some());
        let second_session = registry.session(second.id.as_str()).unwrap();
        let second_handle = registry
            .remember_bucket(second.id.as_str(), "other-bucket", "cn-shanghai")
            .unwrap();

        let mut changed = first.clone();
        changed.endpoint = EndpointMode::custom("https://new-proxy.example.test");
        registry.replace_connection(changed);

        // The changed connection keeps its saved "photos" bucket and reloads
        // the still-present secret, but its cached regions are gone until the
        // caller passes a fully specified region again. The untouched
        // connection keeps both its cached session and manual region.
        assert!(registry.session(first.id.as_str()).is_some());
        assert!(registry.browse(first.id.as_str(), "photos").is_some());
        assert!(registry.browse(first.id.as_str(), "first-bucket").is_none());
        assert!(registry.browse(first.id.as_str(), "first-remote").is_none());
        assert!(!Arc::ptr_eq(
            &first_session,
            &registry.session(first.id.as_str()).unwrap()
        ));
        assert!(Arc::ptr_eq(
            &second_session,
            &registry.session(second.id.as_str()).unwrap()
        ));
        assert!(second_handle
            .target()
            .scope()
            .contains("region=cn-shanghai"));
        assert!(first_handle.target().scope().contains("region=cn-beijing"));
        assert!(registry
            .browse(second.id.as_str(), "other-bucket")
            .is_some());
        let _ = first_session;

        // No synthetic server was needed: replacement and invalidation are
        // entirely local operations.
    }

    #[test]
    fn stale_discovery_results_cannot_populate_the_new_cache() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        // Build a discovery handle under the first snapshot, then change the
        // connection scope before its page would be consumed.
        let old_discovery = registry.discovery(saved.id.as_str()).unwrap();
        let mut changed = saved.clone();
        changed.endpoint = EndpointMode::custom("https://new-proxy.example.test");
        registry.replace_connection(changed);
        let page = BucketPage {
            buckets: vec![Bucket::new("old-bucket", "cn-beijing").unwrap()],
            next: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // Drive only the tracker's remember path without a server: its
            // browse_target wrapper records the region the same way a page
            // response would.
            let target = old_discovery
                .browse_target(&page.buckets[0])
                .expect("valid target");
            assert_eq!(
                target.scope(),
                "provider=oss\u{1f}bucket=old-bucket\u{1f}region=cn-beijing"
            );
        });
        assert!(registry.browse(saved.id.as_str(), "old-bucket").is_none());
    }

    #[test]
    fn credential_invalidation_drops_the_session_and_remote_regions() {
        let saved = connection(false);
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![saved.clone()], store);
        let session = registry.session(saved.id.as_str()).unwrap();
        assert!(registry
            .remember_bucket(saved.id.as_str(), "manual-cn", "cn-shanghai")
            .is_some());
        let discovery = registry.discovery(saved.id.as_str()).unwrap();
        discovery
            .browse_target(&Bucket::new("remote-cn", "cn-shanghai").unwrap())
            .unwrap();
        assert!(registry.browse(saved.id.as_str(), "remote-cn").is_some());
        registry.invalidate_credentials(&saved.access_key_id);
        let refreshed = registry.session(saved.id.as_str()).unwrap();
        assert!(!Arc::ptr_eq(&session, &refreshed));
        assert!(registry.browse(saved.id.as_str(), "manual-cn").is_none());
        assert!(registry.browse(saved.id.as_str(), "remote-cn").is_none());
        assert!(registry.browse(saved.id.as_str(), "photos").is_some());
    }

    #[test]
    fn credential_invalidation_never_crosses_access_keys() {
        let mut first = connection(false);
        first.endpoint = EndpointMode::custom("http://127.0.0.1:1");
        let mut second = connection(false);
        second.id = ConnectionId::from_stored("conn-other").unwrap();
        second.access_key_id = "AK-OTHER".into();
        second.endpoint = EndpointMode::custom("http://127.0.0.1:2");
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&first.access_key_id, &SecretString::new("first-secret"))
            .unwrap();
        store
            .save(&second.access_key_id, &SecretString::new("second-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![first.clone(), second.clone()], store);
        let first_session = registry.session(first.id.as_str()).unwrap();
        let second_session = registry.session(second.id.as_str()).unwrap();
        registry.invalidate_credentials(&first.access_key_id);
        assert!(!Arc::ptr_eq(
            &first_session,
            &registry.session(first.id.as_str()).unwrap()
        ));
        assert!(Arc::ptr_eq(
            &second_session,
            &registry.session(second.id.as_str()).unwrap()
        ));
    }

    #[test]
    fn shared_access_key_invalidation_drops_every_connection_using_it() {
        let mut first = connection(false);
        first.endpoint = EndpointMode::custom("http://127.0.0.1:1");
        let mut second = connection(false);
        second.id = ConnectionId::from_stored("conn-other").unwrap();
        second.endpoint = EndpointMode::custom("http://127.0.0.1:2");
        let store = Arc::new(MemoryCredentialStore::new());
        store
            .save(&first.access_key_id, &SecretString::new("shared-secret"))
            .unwrap();
        let registry = ProviderRegistry::new(vec![first.clone(), second.clone()], store);
        let first_session = registry.session(first.id.as_str()).unwrap();
        let second_session = registry.session(second.id.as_str()).unwrap();
        registry.invalidate_credentials(&first.access_key_id);
        assert!(!Arc::ptr_eq(
            &first_session,
            &registry.session(first.id.as_str()).unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &second_session,
            &registry.session(second.id.as_str()).unwrap()
        ));
    }

    #[test]
    fn slow_old_credential_load_is_not_cached_after_connection_replacement() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct BlockingStore {
            inner: MemoryCredentialStore,
            entered: Mutex<Option<mpsc::Sender<()>>>,
            release: Mutex<Option<mpsc::Receiver<()>>>,
        }

        impl BlockingStore {
            fn new() -> Self {
                Self {
                    inner: MemoryCredentialStore::new(),
                    entered: Mutex::new(None),
                    release: Mutex::new(None),
                }
            }

            fn block_next_load(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
                let (entered, entered_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                *self.entered.lock().unwrap() = Some(entered);
                *self.release.lock().unwrap() = Some(release_rx);
                (entered_rx, release_tx)
            }
        }

        impl CredentialStore for BlockingStore {
            fn load(&self, access_key_id: &str) -> Result<Option<SecretString>, CredentialError> {
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    let _ = entered.send(());
                    let release = self.release.lock().unwrap().take().unwrap();
                    let _ = release.recv();
                }
                self.inner.load(access_key_id)
            }

            fn save(
                &self,
                access_key_id: &str,
                secret: &SecretString,
            ) -> Result<(), CredentialError> {
                self.inner.save(access_key_id, secret)
            }

            fn delete(&self, access_key_id: &str) -> Result<bool, CredentialError> {
                self.inner.delete(access_key_id)
            }

            fn is_available(&self) -> bool {
                true
            }

            fn backend_name(&self) -> &'static str {
                "blocking in-memory credential store"
            }
        }

        let saved = connection(false);
        let store = Arc::new(BlockingStore::new());
        store
            .inner
            .save(&saved.access_key_id, &SecretString::new("synthetic-secret"))
            .unwrap();
        let registry = Arc::new(ProviderRegistry::new(vec![saved.clone()], store.clone()));
        let (entered, release) = store.block_next_load();
        let worker_registry = Arc::clone(&registry);
        let connection_id = saved.id.as_str().to_owned();
        let worker = std::thread::spawn(move || worker_registry.session(&connection_id));
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("the old load started");

        let mut changed = saved.clone();
        changed.access_key_id = "AK-NEW".into();
        store
            .inner
            .save("AK-NEW", &SecretString::new("new-secret"))
            .unwrap();
        registry.replace_connection(changed);
        release.send(()).expect("release the old load");

        // The old load finished under the previous revision and must not be
        // inserted into the new snapshot's session cache.
        assert!(worker.join().unwrap().is_none());
        let current = registry.session(saved.id.as_str()).unwrap();
        assert_eq!(current.connection().access_key_id, "AK-NEW");
    }

    #[test]
    fn factory_construction_makes_no_request_and_accepts_region_only_config() {
        let saved = connection(false);
        let secret = SecretString::new("synthetic-secret");
        let discovery = discovery_for(&saved, &secret).unwrap();
        let browse = browse_for(&saved, &saved.buckets[0], &secret).unwrap();
        assert_eq!(
            browse.target().scope(),
            "provider=oss\u{1f}bucket=photos\u{1f}region=ap-southeast-1"
        );
        // Both handles were constructed without any OSS request.
        let _ = discovery;
    }

    #[test]
    fn access_denied_is_a_saveable_restricted_probe() {
        let result = classify_probe(Err(BrowseError::permission_denied()
            .with_request_id("request-1")
            .with_error_code("ec-1")
            .with_service_diagnostics(Some("AccessDenied".into()), Some("host-1".into()))));
        match result {
            ConnectionTest::RestrictedListAccess {
                request_id,
                ec,
                service_code,
                host_id,
            } => {
                assert_eq!(request_id.as_deref(), Some("request-1"));
                assert_eq!(ec.as_deref(), Some("ec-1"));
                assert_eq!(service_code.as_deref(), Some("AccessDenied"));
                assert_eq!(host_id.as_deref(), Some("host-1"));
            }
            other => panic!("expected restricted access, got {other:?}"),
        }
        assert!(ConnectionTest::RestrictedListAccess {
            request_id: None,
            ec: None,
            service_code: None,
            host_id: None
        }
        .can_save());
    }

    #[test]
    fn invalid_key_and_timeout_are_unusable_and_keep_diagnostics() {
        let failure = failure_from_browse(
            BrowseError::invalid_access_key()
                .with_request_id("request-2")
                .with_error_code("ec-2"),
        );
        assert_eq!(failure.kind, ProviderFailureKind::InvalidAccessKey);
        assert_eq!(failure.request_id.as_deref(), Some("request-2"));
        assert_eq!(failure.ec.as_deref(), Some("ec-2"));
        let test = classify_probe(Err(BrowseError::timeout()));
        assert!(!test.can_save());
        assert_eq!(test.failure().unwrap().kind, ProviderFailureKind::Timeout);
    }

    #[test]
    fn wrong_region_probe_keeps_structured_region_and_no_raw_detail() {
        let failure = failure_from_browse(
            BrowseError::region_mismatch(
                "cn-hangzhou",
                "different region",
                Some("oss-cn-beijing.aliyuncs.com".to_owned()),
            )
            .with_request_id("request-3")
            .with_error_code("ec-3"),
        );
        assert_eq!(failure.kind, ProviderFailureKind::RegionMismatch);
        let region = failure.region.expect("structured region retained");
        assert_eq!(region.expected, "cn-hangzhou");
        assert_eq!(
            region.endpoint.as_deref(),
            Some("oss-cn-beijing.aliyuncs.com")
        );
        assert_eq!(failure.request_id.as_deref(), Some("request-3"));
        assert_eq!(failure.ec.as_deref(), Some("ec-3"));
    }

    #[test]
    fn configuration_failure_keeps_only_the_typed_kind() {
        let failure = configuration_failure(ProviderError::MissingSecret);
        assert_eq!(failure.kind, ProviderFailureKind::MissingSecret);
        assert!(failure.region.is_none());
        assert!(failure.request_id.is_none());
        assert!(failure.ec.is_none());
    }

    #[test]
    fn missing_store_secret_reports_a_safe_configuration_failure() {
        let saved = connection(false);
        let store = MemoryCredentialStore::new();
        let result = discovery_from_store(&saved, &store);
        assert!(matches!(result, Err(ProviderError::MissingSecret)));
    }

    #[test]
    fn signed_list_buckets_probe_does_not_require_an_owner() {
        let (endpoint, worker) = one_shot(
            "200 OK",
            "<ListAllMyBucketsResult><Buckets><Bucket><Name>photos</Name>\
             <Location>oss-cn-hangzhou</Location><Region>cn-hangzhou</Region>\
             </Bucket></Buckets></ListAllMyBucketsResult>",
        );
        let mut saved = connection(false);
        saved.endpoint = EndpointMode::custom(endpoint);
        let secret = SecretString::new("synthetic-secret");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(test_connection(&saved, &secret));
        let request = worker.join().unwrap();
        assert_eq!(
            result,
            ConnectionTest::Usable {
                buckets: 1,
                truncated: false
            }
        );
        assert!(request.starts_with("GET /?max-keys=1000 HTTP/1.1"));
        assert!(request.to_ascii_lowercase().contains("authorization:"));
    }

    #[test]
    fn access_denied_probe_is_restricted_and_keeps_request_diagnostics() {
        let (endpoint, worker) = one_shot(
            "403 Forbidden",
            "<Error><Code>AccessDenied</Code><Message>reflected secret</Message>\
             <RequestId>request-1</RequestId><HostId>host-1</HostId><EC>ec-1</EC></Error>",
        );
        let mut saved = connection(false);
        saved.endpoint = EndpointMode::custom(endpoint);
        let secret = SecretString::new("synthetic-secret");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(test_connection(&saved, &secret));
        let _ = worker.join().unwrap();
        match result {
            ConnectionTest::RestrictedListAccess {
                request_id,
                ec,
                service_code,
                host_id,
            } => {
                assert_eq!(request_id.as_deref(), Some("request-1"));
                assert_eq!(ec.as_deref(), Some("ec-1"));
                assert_eq!(service_code.as_deref(), Some("AccessDenied"));
                assert_eq!(host_id.as_deref(), Some("host-1"));
            }
            other => panic!("expected restricted access, got {other:?}"),
        }
    }

    #[test]
    fn default_region_constant_is_a_bare_region() {
        assert_eq!(
            normalize_region(DEFAULT_CONNECTION_REGION).as_deref(),
            Some(DEFAULT_CONNECTION_REGION)
        );
    }

    /// One-shot synthetic HTTP server used by the pre-save probe tests.
    fn one_shot(
        status: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let (endpoint, worker) = scripted_server(vec![(status, body)]);
        let one_request = std::thread::spawn(move || {
            worker
                .join()
                .unwrap()
                .into_iter()
                .next()
                .expect("one scripted response")
        });
        (endpoint, one_request)
    }

    /// Counted loopback server for the manual-bucket flow. It answers exactly
    /// the configured responses in order and records each request's head. Tests
    /// pass an empty script and then drop the returned endpoint to stop it.
    fn scripted_server(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let (mut socket, _) = listener.accept().unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let read = socket.read(&mut chunk).unwrap();
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                socket.write_all(response.as_bytes()).unwrap();
                socket.flush().unwrap();
                requests.push(String::from_utf8(buffer).unwrap());
            }
            requests
        });
        (endpoint, worker)
    }
}
