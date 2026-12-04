// SPDX-License-Identifier: Apache-2.0
//! Shell control-surface wiring: the native connection/manual-bucket dialogs,
//! and the provider probe behind their "Test" button.
//!
//! Every dialog outcome that persists a profile runs on a worker thread because
//! it may touch the macOS Keychain. The demo never uses this module's
//! production worker: its bootstrap supplies an in-memory credential store and
//! a `BrowserProvider` whose probe path stays offline (the dialogs still open,
//! but the demo's tester reports unavailable rather than contacting OSS).

use std::sync::Arc;

use gpui::{AppContext, Context, Window};

use crate::connections::{Connection, ConnectionDraft};
use crate::tr;
use crate::ui::dialogs::{
    open_connection_dialog, open_manual_bucket_dialog, ConnectionDialogMode,
    ConnectionDialogOutcome, ConnectionProbeFailure, ConnectionProbeFailureKind,
    ConnectionProbeResult, ConnectionTestRequest, ConnectionTester, ManualBucketDialogOutcome,
    ManualBucketDialogRequest,
};
use crate::ui::shell::{ObjPortApp, ToastLevel};

impl ObjPortApp {
    /// Open the native connection editor. `edit` pre-fills an existing profile
    /// entry. The probe runs with explicit user intent; no credential is read
    /// until the operator presses Test or Save.
    pub(crate) fn open_connection_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        edit: Option<&Connection>,
    ) {
        let mode = match edit {
            Some(connection) => ConnectionDialogMode::Edit {
                id: connection.id.clone(),
                connection: connection.clone(),
            },
            None => ConnectionDialogMode::Create,
        };
        let secret_saved = edit.is_some();
        let tester = self.connection_tester.clone();
        let locale = self.locale;
        let generation = self.profile_generation;
        let receiver = open_connection_dialog(
            window,
            cx,
            locale,
            crate::ui::dialogs::ConnectionDialogRequest {
                mode,
                secret_saved,
                tester,
            },
        );
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok(outcome) = receiver.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    if !this.profile_current(generation) {
                        return;
                    }
                    this.apply_connection_outcome(outcome, cx);
                    cx.notify();
                });
            }
        }));
    }

    fn apply_connection_outcome(
        &mut self,
        outcome: ConnectionDialogOutcome,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            ConnectionDialogOutcome::Save { id, draft, secret } => {
                let mode = if id.is_some() { "edit" } else { "create" };
                let target = id.clone();
                self.persist_connection(mode, target, draft, secret, cx);
            }
            ConnectionDialogOutcome::Delete { id } => {
                self.delete_connection(&id, cx);
            }
            ConnectionDialogOutcome::Cancelled => {}
        }
    }

    fn persist_connection(
        &mut self,
        mode: &'static str,
        id: Option<crate::connections::ConnectionId>,
        draft: ConnectionDraft,
        secret: Option<crate::credentials::SecretString>,
        cx: &mut Context<Self>,
    ) {
        // The demo path uses an in-memory profile/credential store. Keep the
        // mutation on the foreground so it can never touch disk or Keychain.
        if self.demo_mode {
            let result = if let Some(target) = id.clone() {
                self.connections
                    .update_connection(&target, &draft, secret)
                    .map(|update| update.connection)
            } else {
                self.connections.create_connection(&draft, secret)
            };
            match result {
                Ok(connection) => {
                    self.after_connection_saved(connection, cx);
                    self.set_toast(
                        ToastLevel::Success,
                        tr(self.locale, "action.connectionSaved"),
                    );
                }
                Err(error) => self.set_toast(
                    ToastLevel::Error,
                    tr(self.locale, connections_error_key(&error)),
                ),
            }
            return;
        }
        // Production: create a fresh settings object on a worker thread so the
        // Keychain write never runs on the GUI thread. The path is the same
        // one `launch_with` loaded from.
        if !self.begin_profile_update(cx) {
            return;
        }
        let path = self.connections_path.clone();
        let credentials = self.credentials.clone();
        let worker = std::thread::Builder::new()
            .name("objport-connection-save".to_owned())
            .spawn(move || {
                let mut settings =
                    crate::connections::ConnectionSettings::load_file(path.clone(), credentials);
                let result = if let Some(target) = id {
                    settings
                        .update_connection(&target, &draft, secret)
                        .map(|update| update.connection)
                } else {
                    settings.create_connection(&draft, secret)
                };
                (result, path)
            });
        match worker {
            Ok(handle) => {
                let task = cx.background_spawn(async move { handle.join().ok() });
                self.tasks.push(cx.spawn(async move |weak, cx| {
                    let result = task.await;
                    let _ = weak.update(cx, |this, cx| {
                        this.profile_updating = false;
                        match result {
                            Some((Ok(connection), path)) => {
                                this.connections =
                                    crate::connections::ConnectionSettings::load_file(
                                        path,
                                        this.credentials.clone(),
                                    );
                                this.after_connection_saved(connection, cx);
                                this.set_toast(
                                    ToastLevel::Success,
                                    tr(this.locale, "action.connectionSaved"),
                                );
                            }
                            Some((Err(error), _)) => {
                                this.rebuild_browser_from_profile(cx);
                                this.set_toast(
                                    ToastLevel::Error,
                                    tr(this.locale, connections_error_key(&error)),
                                );
                            }
                            None => {
                                this.rebuild_browser_from_profile(cx);
                                this.set_toast(
                                    ToastLevel::Error,
                                    tr(this.locale, "connection.error.saveWorker"),
                                );
                            }
                        }
                        let _ = mode;
                        cx.notify();
                    });
                }));
            }
            Err(_error) => {
                self.profile_updating = false;
                self.rebuild_browser_from_profile(cx);
                self.set_toast(
                    ToastLevel::Error,
                    tr(self.locale, "connection.error.workerStart"),
                );
            }
        }
    }

    fn after_connection_saved(&mut self, _connection: Connection, cx: &mut Context<Self>) {
        self.rebuild_browser_from_profile(cx);
    }

    fn delete_connection(&mut self, id: &crate::connections::ConnectionId, cx: &mut Context<Self>) {
        if self.demo_mode {
            match self.connections.delete_connection(id) {
                Ok(_) => {
                    self.rebuild_browser_from_profile(cx);
                    self.set_toast(
                        ToastLevel::Success,
                        tr(self.locale, "action.connectionDeleted"),
                    );
                }
                Err(error) => self.set_toast(
                    ToastLevel::Error,
                    tr(self.locale, connections_error_key(&error)),
                ),
            }
            return;
        }
        if !self.begin_profile_update(cx) {
            return;
        }
        let path = self.connections_path.clone();
        let credentials = self.credentials.clone();
        let target = id.clone();
        let worker = std::thread::Builder::new()
            .name("objport-connection-delete".to_owned())
            .spawn(move || {
                let mut settings =
                    crate::connections::ConnectionSettings::load_file(path.clone(), credentials);
                let result = settings.delete_connection(&target);
                (result, path)
            });
        match worker {
            Ok(handle) => {
                let task = cx.background_spawn(async move { handle.join().ok() });
                self.tasks.push(cx.spawn(async move |weak, cx| {
                    let result = task.await;
                    let _ = weak.update(cx, |this, cx| {
                        this.profile_updating = false;
                        match result {
                            Some((Ok(_), path)) => {
                                this.connections =
                                    crate::connections::ConnectionSettings::load_file(
                                        path,
                                        this.credentials.clone(),
                                    );
                                this.rebuild_browser_from_profile(cx);
                                this.set_toast(
                                    ToastLevel::Success,
                                    tr(this.locale, "action.connectionDeleted"),
                                );
                            }
                            Some((Err(error), _)) => {
                                this.rebuild_browser_from_profile(cx);
                                this.set_toast(
                                    ToastLevel::Error,
                                    tr(this.locale, connections_error_key(&error)),
                                );
                            }
                            None => {
                                this.rebuild_browser_from_profile(cx);
                                this.set_toast(
                                    ToastLevel::Error,
                                    tr(this.locale, "connection.error.deleteWorker"),
                                );
                            }
                        }
                        cx.notify();
                    });
                }));
            }
            Err(_error) => {
                self.profile_updating = false;
                self.rebuild_browser_from_profile(cx);
                self.set_toast(
                    ToastLevel::Error,
                    tr(self.locale, "connection.error.workerStart"),
                );
            }
        }
    }

    pub(crate) fn profile_current(&self, generation: u64) -> bool {
        !self.profile_updating && generation == self.profile_generation
    }

    fn begin_profile_update(&mut self, cx: &mut Context<Self>) -> bool {
        if self.profile_updating {
            return false;
        }
        self.profile_updating = true;
        self.invalidate_profile_work();
        cx.notify();
        true
    }

    fn invalidate_profile_work(&mut self) {
        self.profile_generation += 1;
        for read in self.profile_reads.drain(..) {
            read.abort();
        }
        for slot in &self.job_queues {
            slot.queue.retire();
        }
        self.pending = None;
        self.pending_upload_selection = None;
        self.crumb_menu = None;
        self.fragments = Default::default();
        self.show_fragments = false;
        self.browser = crate::browser_state::BrowserState::new();
        self.filter_sync_needed = true;
    }

    /// Replace the tree with the current profile. Open tabs and local caches
    /// are intentionally dropped: a deleted connection must not leave stale
    /// object rows pointing at an identity that no longer exists.
    pub(crate) fn rebuild_browser_from_profile(&mut self, cx: &mut Context<Self>) {
        self.invalidate_profile_work();
        let mut browser = crate::browser_state::BrowserState::new();
        let mut jobs = Vec::new();
        for connection in self.connections.connections() {
            let id = crate::browser_state::ConnectionId::new(connection.id.as_str().to_owned());
            browser.add_connection(id.clone(), connection.label.clone());
            for bucket in &connection.buckets {
                browser.add_saved_bucket(&id, bucket.name.clone(), bucket.region.clone());
            }
            if let Some(job) = browser.request_discovery(&id) {
                jobs.push(job);
            }
        }
        self.browser = browser;
        self.filter_sync_needed = true;
        self.provider
            .refresh_connections(self.connections.connections());
        for job in jobs {
            self.load_bucket_page(job, cx);
        }
        cx.notify();
    }

    /// Open the manual bucket dialog for the connection that owns the active
    /// bucket (or the first saved connection).
    ///
    /// This toolbar fallback is only for the global toolbar button. A
    /// connection row's own Add Bucket action calls
    /// [`Self::open_manual_bucket_dialog_for`] with that exact connection so a
    /// second profile never inherits the active bucket or first saved profile.
    pub(crate) fn open_manual_bucket_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connection = self
            .active_bucket()
            .map(|bucket| bucket.connection().clone())
            .or_else(|| {
                self.browser
                    .tree_rows()
                    .into_iter()
                    .find_map(|row| match row.id {
                        crate::browser_state::TreeNodeId::Connection(id) => Some(id),
                        _ => None,
                    })
            });
        let Some(connection) = connection else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noWorkspace"),
            );
            cx.notify();
            return;
        };
        self.open_manual_bucket_dialog_for(connection, window, cx);
    }

    /// Open the manual bucket dialog for one explicit connection. This adds a
    /// local list entry only; it never creates or changes a remote bucket.
    pub(crate) fn open_manual_bucket_dialog_for(
        &mut self,
        connection: crate::browser_state::ConnectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = self
            .browser
            .connection_label(&connection)
            .unwrap_or(connection.as_str())
            .to_owned();
        let locale = self.locale;
        let generation = self.profile_generation;
        let receiver = open_manual_bucket_dialog(
            window,
            cx,
            locale,
            ManualBucketDialogRequest {
                connection_label: label,
            },
        );
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok(outcome) = receiver.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    if !this.profile_current(generation) {
                        return;
                    }
                    match outcome {
                        ManualBucketDialogOutcome::Add { name, region } => {
                            match this.browser.add_manual_bucket(
                                &connection,
                                name.clone(),
                                region.clone(),
                            ) {
                                Ok(bucket) => {
                                    this.persist_manual_bucket(
                                        connection.as_str().to_owned(),
                                        name,
                                        region,
                                        cx,
                                    );
                                    this.activate_folder(
                                        crate::browser_state::FolderId::root(bucket),
                                        cx,
                                    );
                                }
                                Err(error) => this.set_toast(
                                    ToastLevel::Error,
                                    tr(this.locale, browser_error_key(&error)),
                                ),
                            }
                        }
                        ManualBucketDialogOutcome::Cancelled => {}
                    }
                    cx.notify();
                });
            }
        }));
    }

    fn persist_manual_bucket(
        &mut self,
        connection: String,
        name: String,
        region: String,
        cx: &mut Context<Self>,
    ) {
        let Some(connection) = self
            .connections
            .connections()
            .iter()
            .find(|candidate| candidate.id.as_str() == connection)
            .cloned()
        else {
            return;
        };
        let mut draft = connection.draft();
        if !draft
            .buckets
            .iter()
            .any(|bucket| bucket.name == name && bucket.region == region)
        {
            draft.buckets.push(crate::connections::BucketEntry::new(
                name.clone(),
                region.clone(),
            ));
        }
        if self.demo_mode {
            let _ = self
                .connections
                .update_connection(&connection.id, &draft, None);
            return;
        }
        let path = self.connections_path.clone();
        let credentials = self.credentials.clone();
        let id = connection.id.clone();
        let generation = self.profile_generation;
        let task = cx.background_spawn(async move {
            let mut settings = crate::connections::ConnectionSettings::load_file(path, credentials);
            // Build from the latest disk profile to preserve any earlier manual adds.
            let connection = settings
                .connections()
                .iter()
                .find(|connection| connection.id == id)?;
            let mut draft = connection.draft();
            if !draft
                .buckets
                .iter()
                .any(|bucket| bucket.name == name && bucket.region == region)
            {
                draft
                    .buckets
                    .push(crate::connections::BucketEntry::new(name, region));
            }
            Some(
                settings
                    .update_connection(&id, &draft, None)
                    .map(|update| (settings, update.connection)),
            )
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if !this.profile_current(generation) {
                    return;
                }
                match result {
                    Some(Ok((settings, saved_connection))) => {
                        this.connections = settings;
                        // Publish exactly the entry just persisted so the live
                        // registry resolves the saved bucket without a full
                        // profile refresh. This invalidates only that
                        // connection's cached session/regions. Already-frozen
                        // write handles keep the endpoint and credentials they
                        // were built with, and the generation guard above
                        // rejects a completion from an older profile.
                        this.provider.replace_connection(&saved_connection);
                    }
                    Some(Err(error)) => this.set_toast(
                        ToastLevel::Error,
                        tr(this.locale, connections_error_key(&error)),
                    ),
                    None => this.set_toast(
                        ToastLevel::Warning,
                        tr(this.locale, "toolbar.reason.noWorkspace"),
                    ),
                }
                cx.notify();
            });
        }));
    }

    /// Open the editor for the connection that owns the active bucket.
    pub(crate) fn edit_active_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self
            .active_bucket()
            .map(|bucket| bucket.connection().as_str().to_owned())
            .or_else(|| {
                self.browser
                    .tree_rows()
                    .into_iter()
                    .find_map(|row| match row.id {
                        crate::browser_state::TreeNodeId::Connection(id) => {
                            Some(id.as_str().to_owned())
                        }
                        _ => None,
                    })
            });
        let Some(connection) = connection else {
            self.open_connection_dialog(window, cx, None);
            return;
        };
        let saved = self
            .connections
            .connections()
            .iter()
            .find(|candidate| candidate.id.as_str() == connection)
            .cloned();
        match saved {
            Some(connection) => self.open_connection_dialog(window, cx, Some(&connection)),
            None => self.open_connection_dialog(window, cx, None),
        }
    }
}

/// A tester that uses the real provider factory only when explicitly invoked
/// by the connection dialog. It runs on a short-lived Tokio current-thread
/// runtime so a network probe never blocks GPUI.
pub struct ProviderConnectionTester {
    pub credentials: Arc<dyn crate::credentials::CredentialStore>,
    pub runtime: Arc<tokio::runtime::Runtime>,
}

impl ConnectionTester for ProviderConnectionTester {
    fn test_connection(
        &self,
        request: ConnectionTestRequest,
    ) -> async_channel::Receiver<ConnectionProbeResult> {
        let (sender, receiver) = async_channel::bounded(1);
        let credentials = self.credentials.clone();
        let connection = request.connection;
        let provided_secret = request.secret;
        let runtime = self.runtime.clone();
        let error_sender = sender.clone();
        std::thread::Builder::new()
            .name("objport-connection-probe".to_owned())
            .spawn(move || {
                let outcome = runtime.block_on(async move {
                    let secret = match provided_secret {
                        Some(secret) => Some(secret),
                        None => credentials.load(&connection.access_key_id).ok().flatten(),
                    };
                    match secret {
                        Some(secret) => {
                            crate::provider::test_connection(&connection, &secret).await
                        }
                        None => crate::provider::ConnectionTest::Unusable(
                            crate::provider::ProviderFailure {
                                kind: crate::provider::ProviderFailureKind::MissingSecret,
                                request_id: None,
                                ec: None,
                                service_code: None,
                                host_id: None,
                                region: None,
                            },
                        ),
                    }
                });
                let result = map_probe(outcome);
                let _ = sender.try_send(result);
            })
            .map_err(move |_| {
                let _ = error_sender.try_send(ConnectionProbeResult::Unusable(
                    ConnectionProbeFailure {
                        kind: ConnectionProbeFailureKind::Unavailable,
                        request_id: None,
                        ec: None,
                        service_code: None,
                        host_id: None,
                        region: None,
                    },
                ));
            })
            .ok();
        receiver
    }
}

fn map_probe(test: crate::provider::ConnectionTest) -> ConnectionProbeResult {
    use crate::provider::{ConnectionTest, ProviderFailureKind};
    match test {
        ConnectionTest::Usable { buckets, truncated } => {
            ConnectionProbeResult::Usable { buckets, truncated }
        }
        ConnectionTest::RestrictedListAccess {
            request_id,
            ec,
            service_code,
            host_id,
        } => ConnectionProbeResult::RestrictedListAccess {
            request_id,
            ec,
            service_code,
            host_id,
        },
        ConnectionTest::Unusable(failure) => {
            let kind = match failure.kind {
                ProviderFailureKind::MissingSecret => ConnectionProbeFailureKind::MissingSecret,
                ProviderFailureKind::InvalidAccessKey => {
                    ConnectionProbeFailureKind::InvalidAccessKey
                }
                ProviderFailureKind::SignatureMismatch => {
                    ConnectionProbeFailureKind::SignatureMismatch
                }
                ProviderFailureKind::PermissionDenied => {
                    ConnectionProbeFailureKind::PermissionDenied
                }
                ProviderFailureKind::Timeout => ConnectionProbeFailureKind::Timeout,
                ProviderFailureKind::RegionMismatch => ConnectionProbeFailureKind::RegionMismatch,
                ProviderFailureKind::NotFound => ConnectionProbeFailureKind::NotFound,
                ProviderFailureKind::Unsupported => ConnectionProbeFailureKind::Unsupported,
                ProviderFailureKind::Permanent => ConnectionProbeFailureKind::Permanent,
                ProviderFailureKind::Transient => ConnectionProbeFailureKind::Transient,
                ProviderFailureKind::Configuration => ConnectionProbeFailureKind::Configuration,
            };
            ConnectionProbeResult::Unusable(ConnectionProbeFailure {
                kind,
                request_id: failure.request_id,
                ec: failure.ec,
                service_code: failure.service_code,
                host_id: failure.host_id,
                region: failure.region,
            })
        }
    }
}

/// Locale key for a connection-profile mutation failure. The typed error
/// variant selects the message; raw `Display`/adapter text is never shown.
fn connections_error_key(error: &crate::connections::ConnectionsError) -> &'static str {
    use crate::connections::ConnectionsError;
    match error {
        ConnectionsError::Invalid(_) => "connection.error.generic",
        ConnectionsError::NotFound(_) => "connection.error.notFound",
        ConnectionsError::EmptySecret => "connection.error.secret",
        ConnectionsError::Store(_) => "connection.error.store",
        ConnectionsError::Credential(_) => "connection.error.credential",
        ConnectionsError::SaveAndRollback { .. } => "connection.error.rollback",
    }
}

/// Locale key for a local bucket-list mutation failure.
fn browser_error_key(error: &crate::browser_state::BrowserError) -> &'static str {
    use crate::browser_state::BrowserError;
    match error {
        BrowserError::UnknownConnection(_) | BrowserError::UnknownBucket(_) => {
            "bucket.error.unknownConnection"
        }
        BrowserError::DuplicateBucket(_) => "bucket.error.duplicate",
        BrowserError::InvalidBucket(_) => "bucket.invalid",
    }
}
