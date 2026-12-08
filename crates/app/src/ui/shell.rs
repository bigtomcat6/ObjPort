// SPDX-License-Identifier: Apache-2.0
//! Scheme C main window controller.
//!
//! The shell renders the VS Code-like panes and owns the operator-facing
//! state. Browsing is driven through [`crate::browser_state::BrowserState`];
//! actual list/HEAD/restore/delete calls happen on a provider handle obtained
//! from [`BrowserProvider`], never in this file's render path. Every remote
//! request runs on a Tokio runtime and the result is fed back into the
//! browser state on the GPUI foreground thread.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use async_channel::Receiver;
use gpui::{
    actions, div, prelude::*, px, size, App, AppContext, Application, AsyncApp, Bounds,
    ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyBinding, ParentElement, Styled, Subscription, Task, UniformListScrollHandle, WeakEntity,
    Window, WindowBounds, WindowOptions,
};
use gpui_component::input::{InputEvent, InputState};

use gpui_component::resizable::{h_resizable, resizable_panel};
use gpui_component::{v_flex, ActiveTheme, Root, WindowExt};

use crate::bridge::{BridgeCommand, BridgeEvent, MessageLevel, TransferBridge};
use crate::browser_state::{
    fetch_bucket_page, fetch_head_details, fetch_list_page, BrowserState, BucketId, BucketListJob,
    FolderId, HeadJob, ListJob, RowId, SelectMode, TabId, TreeNodeId, TreeRow,
};
use crate::connections::{ConnectionId as SavedConnectionId, ThemePreference};
use crate::ui::dialogs::{ConnectionTester, UnavailableConnectionTester};

use crate::model::AppModel;
use crate::settings::FileSettingsStore;
use crate::ui::assets::ObjPortAssets;
use crate::ui::session::{BrowserProvider, ShellDeps};
use crate::ui::theme::ShellColors;

use crate::{tr, Locale};

pub const WINDOW_TITLE: &str = "ObjPort";

actions!(
    objport_shell,
    [
        CloseTab,
        OpenPalette,
        RefreshFolder,
        CloseOverlay,
        TogglePanel,
        FocusFilter,
        UploadAction,
        DownloadAction,
        DeleteAction,
        RestoreAction,
        NewFolderAction,
    ]
);

/// Launch the production shell. The integrator can call this with a real
/// provider; the demo entry point builds the same state from `demo.rs`.
pub fn launch_shell(deps: ShellDeps) {
    let locale = deps.locale;
    let theme = deps.theme;
    Application::new()
        .with_assets(ObjPortAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            crate::i18n::set_component_locale(locale);
            if let Some(theme) = theme {
                let mode = match theme {
                    ThemePreference::System => {
                        gpui_component::ThemeMode::from(cx.window_appearance())
                    }
                    ThemePreference::Light => gpui_component::ThemeMode::Light,
                    ThemePreference::Dark => gpui_component::ThemeMode::Dark,
                };
                gpui_component::Theme::change(mode, None, cx);
            }
            install_bindings(cx);
            // Closing the window drops the shell, its runtime and its job
            // queues, and nothing can open it again. Quit instead of leaving a
            // windowless process that the Dock icon cannot bring back.
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            open_window(deps, cx);
        });
}

fn install_bindings(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-q", QuitObjPort, Some("ObjPortShell")),
        KeyBinding::new("cmd-w", CloseTab, Some("ObjPortShell")),
        KeyBinding::new("cmd-p", OpenPalette, Some("ObjPortShell")),
        KeyBinding::new("cmd-r", RefreshFolder, Some("ObjPortShell")),
        KeyBinding::new("cmd-f", FocusFilter, Some("ObjPortShell")),
        KeyBinding::new("cmd-shift-p", OpenPalette, Some("ObjPortShell")),
    ]);
    cx.on_action(|_: &QuitObjPort, cx: &mut App| cx.quit());
}

actions!(objport_shell_private, [QuitObjPort]);

/// Build the shell window from deps. Public for the demo bootstrap and the
/// integrator's browser/provider wiring.
pub fn open_window(deps: ShellDeps, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some(WINDOW_TITLE.into()),
                ..Default::default()
            }),
            window_min_size: Some(size(px(960.0), px(640.0))),
            app_id: Some("com.objport.app".to_owned()),
            ..Default::default()
        },
        move |window, cx| {
            window.set_window_title(WINDOW_TITLE);
            let view = cx.new(|cx| ObjPortApp::new(window, cx, deps));
            cx.new(|cx| Root::new(view, window, cx))
        },
    )
    .expect("failed to open the ObjPort window");
    cx.activate(true);
}

/// The main window view.
pub struct ObjPortApp {
    pub(crate) model: AppModel,
    pub(crate) bridge: Box<dyn TransferBridge>,
    pub(crate) browser: BrowserState,
    pub(crate) provider: Arc<dyn BrowserProvider>,
    pub(crate) connections: crate::connections::ConnectionSettings,
    pub(crate) connections_path: std::path::PathBuf,
    pub(crate) credentials: std::sync::Arc<dyn crate::credentials::CredentialStore>,
    pub(crate) settings_path: std::path::PathBuf,
    pub(crate) job_queues: Vec<QueueSlot>,
    pub(crate) profile_generation: u64,
    pub(crate) profile_updating: bool,
    pub(crate) profile_reads: Vec<tokio::task::AbortHandle>,
    pub(crate) job_rows: Vec<JobRow>,
    pub(crate) pending_upload_selection: Option<crate::jobs::LocalScanResult>,
    pub(crate) pending_connection_open: bool,
    pub(crate) pending_upload_dialog_open: bool,
    pub(crate) connection_tester: std::sync::Arc<dyn ConnectionTester>,
    pub(crate) demo_mode: bool,
    pub(crate) locale: Locale,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) filter_input: Entity<InputState>,
    pub(crate) palette_input: Entity<InputState>,
    pub(crate) folder_input: Entity<InputState>,
    pub(crate) palette_open: bool,
    pub(crate) palette_selected: usize,
    pub(crate) palette_enter_pending: bool,
    pub(crate) object_scroll: UniformListScrollHandle,
    pub(crate) tree_scroll: gpui::ScrollHandle,
    pub(crate) panel: PanelState,
    pub(crate) crumb_menu: Option<CrumbMenu>,
    pub(crate) toast: Option<Toast>,
    pub(crate) logs: VecDeque<LogLine>,
    pub(crate) transfers: Vec<JobRow>,
    pub(crate) fragments: FragmentView,
    pub(crate) favorites_view: bool,
    pub(crate) show_fragments: bool,
    pub(crate) demo_notice: Option<String>,
    /// Transient per-session review rows for uploads skipped because the
    /// remote key already exists. Never persisted; a re-upload may add again.
    pub(crate) skip_reviews: SkipReviewList,
    pub(crate) upload_batch_skips: Vec<UploadBatchSkips>,
    pub(crate) footer_account: Option<String>,
    pub(crate) footer_bucket: Option<String>,
    pub(crate) footer_policy: Option<String>,
    pub(crate) hidden_completed: bool,
    pub(crate) pending: Option<PendingModal>,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
    pub(crate) tasks: Vec<Task<()>>,
    pub(crate) subscriptions: Vec<Subscription>,
    pub(crate) event_task: Option<Task<()>>,
    pub(crate) initial_crumb_menu: Option<usize>,
    pub(crate) settings_open: bool,
    pub(crate) focus_folder_input: bool,
    /// Set when a tab switch changed the active folder's filter; the next
    /// render restores the input from the tab's own stored filter.
    pub(crate) filter_sync_needed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelTab {
    Transfers,
    Logs,
}

pub(crate) struct PanelState {
    pub open: bool,
    pub tab: PanelTab,
    pub paused: bool,
}

pub(crate) struct CrumbMenu {
    pub index: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct Toast {
    pub level: ToastLevel,
    pub text: String,
    pub at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToastLevel {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub(crate) struct LogLine {
    pub time: Option<String>,
    pub level: ToastLevel,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FragmentView {
    pub rows: Vec<FragmentRow>,
    pub loading: bool,
    pub loaded: bool,
    pub error: Option<String>,
}

pub(crate) struct QueueSlot {
    pub bucket: BucketId,
    pub prefix: String,
    pub queue: std::sync::Arc<crate::jobs::JobQueue>,
    pub speed_bps: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct JobRow {
    pub id: (usize, u64),
    pub name: String,
    pub size_bytes: u64,
    pub done_bytes: u64,
    pub phase: JobRowPhase,
    pub message: String,
    pub failure_reason: Option<crate::jobs::UploadFailureReason>,
    pub speed_bps: Option<u64>,
    pub kind: crate::jobs::JobKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobRowPhase {
    Queued,
    Preparing,
    Uploading,
    Verifying,
    Converting,
    Downloading,
    Writing,
    Paused,
    Completed,
    Skipped,
    SkippedRemoteExisting,
    Failed,
    Conflict,
    Attention,
}

/// One transient transfer-panel review row for a remote key that was skipped.
/// It is in-memory only; re-uploading the same key may add it again.
#[derive(Clone, Debug)]
pub(crate) struct SkipReviewRow {
    pub slot: usize,
    pub job: crate::jobs::JobId,
    pub key: String,
    pub local_path: Option<String>,
    pub local_size: u64,
    pub remote: crate::jobs::RemoteExistingDetails,
}

/// In-memory pending review list. Confirming a row only removes it from this
/// list; queue statistics and the durable manifest are untouched.
#[derive(Clone, Debug, Default)]
pub(crate) struct SkipReviewList {
    rows: Vec<SkipReviewRow>,
    selected: HashSet<(usize, crate::jobs::JobId)>,
}

impl SkipReviewList {
    pub(crate) fn push(&mut self, row: SkipReviewRow) {
        if !self
            .rows
            .iter()
            .any(|existing| existing.slot == row.slot && existing.job == row.job)
        {
            self.rows.push(row);
        }
    }

    pub(crate) fn confirm(&mut self, slot: usize, job: crate::jobs::JobId) -> bool {
        self.selected.remove(&(slot, job));
        let before = self.rows.len();
        self.rows
            .retain(|row| !(row.slot == slot && row.job == job));
        self.rows.len() != before
    }

    pub(crate) fn set_selected(&mut self, id: (usize, crate::jobs::JobId), selected: bool) {
        if selected {
            self.selected.insert(id);
        } else {
            self.selected.remove(&id);
        }
    }

    pub(crate) fn is_selected(&self, id: (usize, crate::jobs::JobId)) -> bool {
        self.selected.contains(&id)
    }

    pub(crate) fn has_selection(&self) -> bool {
        !self.selected.is_empty()
    }

    pub(crate) fn select_all(&mut self) {
        self.selected = self.rows.iter().map(|row| (row.slot, row.job)).collect();
    }

    pub(crate) fn confirm_selected(&mut self) {
        self.rows
            .retain(|row| !self.selected.contains(&(row.slot, row.job)));
        self.selected.clear();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn rows(&self) -> &[SkipReviewRow] {
        &self.rows
    }
}

/// Session tally from terminal queue events, independent of pending review.
pub(crate) struct UploadBatchSkips {
    slot: usize,
    not_counted: HashSet<crate::jobs::JobId>,
    pub(crate) total: usize,
    pub(crate) skipped: usize,
}

impl UploadBatchSkips {
    pub(crate) fn new(slot: usize, jobs: &[crate::jobs::JobId]) -> Self {
        Self {
            slot,
            not_counted: jobs.iter().copied().collect(),
            total: jobs.len(),
            skipped: 0,
        }
    }

    pub(crate) fn record_skip(&mut self, slot: usize, job: crate::jobs::JobId) {
        if self.slot == slot && self.not_counted.remove(&job) {
            self.skipped += 1;
        }
    }
}

/// A mutation target frozen at plan time.
pub(crate) struct FrozenTarget {
    pub bucket: BucketId,
    pub storage: objport_core::browser::BrowseStorageHandle,
    pub keys: Vec<objport_core::ObjectKey>,
    generation: u64,
}

impl FrozenTarget {
    pub(crate) fn new(
        bucket: BucketId,
        storage: objport_core::browser::BrowseStorageHandle,
        keys: Vec<objport_core::ObjectKey>,
        generation: u64,
    ) -> Self {
        Self {
            bucket,
            storage,
            keys,
            generation,
        }
    }

    async fn delete(
        &self,
    ) -> Result<objport_core::object_actions::DeleteReport, objport_core::browser::BrowseError>
    {
        objport_core::object_actions::delete_keys(self.storage.as_ref(), &self.keys).await
    }
}

pub(super) async fn freeze_keys(
    storage: &dyn objport_core::browser::BrowseStorage,
    rows: Vec<RowId>,
) -> Result<Vec<objport_core::ObjectKey>, objport_core::browser::BrowseError> {
    let mut keys = BTreeMap::new();
    for row in rows {
        match row {
            RowId::Object(key) => {
                let key = objport_core::ObjectKey::new(key)
                    .map_err(objport_core::browser::BrowseError::integrity)?;
                keys.insert(key.as_str().to_owned(), key);
            }
            RowId::Folder(prefix) => {
                objport_core::ObjectKey::folder_marker(&prefix)
                    .map_err(objport_core::browser::BrowseError::permanent)?;
                let plan =
                    objport_core::object_actions::plan_recursive_delete(storage, &prefix).await?;
                keys.extend(
                    plan.keys
                        .into_iter()
                        .map(|key| (key.as_str().to_owned(), key)),
                );
            }
        }
    }
    Ok(keys.into_values().collect())
}

#[derive(Clone, Debug)]
pub(crate) struct FragmentRow {
    pub key: String,
    pub upload_id: String,
    pub initiated: Option<String>,
    pub class: Option<String>,
    pub parts: Option<u32>,
    pub bytes: Option<u64>,
}

pub(crate) enum PendingModal {
    NewFolder {
        error: Option<String>,
    },
    ConfirmDelete {
        /// Frozen target captured before the plan/confirmation. The active tab
        /// may move to another bucket while the dialog is open; the exact
        /// storage handle and keys here are the only ones that may be mutated.
        target: FrozenTarget,
        description: String,
    },
    ConfirmRestore {
        target: FrozenTarget,
        days: u32,
        description: String,
    },
    ConfirmClass {
        queue: Arc<crate::jobs::JobQueue>,
        plan: crate::jobs::ChangeClassPlan,
        description: String,
        generation: u64,
    },
}

impl ObjPortApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, deps: ShellDeps) -> Self {
        let ShellDeps {
            bridge,
            credentials,
            settings_path,
            connections_path,
            demo_mode,
            connections,
            browser,
            provider,
            locale,
            theme: _,
            seed,
        } = deps;
        let start_connection_dialog = seed.initial_connection_dialog;
        let start_upload_dialog = seed.initial_upload_dialog;
        let initial_crumb_menu = seed.initial_crumb_menu;
        let mut model = AppModel::new(
            Box::new(FileSettingsStore::new(settings_path.clone())),
            credentials.clone(),
        );
        model.sync_bridge_info(bridge.capabilities(), bridge.backend_label());
        let focus_handle = cx.focus_handle();
        let filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(locale, "objects.filter")));
        let palette_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(locale, "palette.placeholder")));
        let folder_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(locale, "dialog.folderName")));
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("browser runtime"),
        );
        let mut transfers = Vec::new();
        for (index, transfer) in seed.transfers.iter().enumerate() {
            transfers.push(JobRow {
                id: (usize::MAX, index as u64 + 1),
                name: transfer.name.clone(),
                size_bytes: transfer.size_bytes,
                done_bytes: transfer.bytes_done,
                phase: match transfer.phase {
                    crate::ui::session::SeedPhase::Queued => JobRowPhase::Queued,
                    crate::ui::session::SeedPhase::Uploading => JobRowPhase::Uploading,
                    crate::ui::session::SeedPhase::Verifying => JobRowPhase::Verifying,
                    crate::ui::session::SeedPhase::Paused => JobRowPhase::Paused,
                    crate::ui::session::SeedPhase::Done => JobRowPhase::Completed,
                    crate::ui::session::SeedPhase::Failed => JobRowPhase::Failed,
                },
                message: transfer.message.clone(),
                failure_reason: None,
                speed_bps: transfer.speed_bps,
                kind: crate::jobs::JobKind::Upload,
            });
        }
        let mut logs = VecDeque::new();
        for line in &seed.logs {
            logs.push_back(LogLine {
                time: Some(line.time.clone()),
                level: match line.level {
                    crate::ui::session::SeedLevel::Info => ToastLevel::Info,
                    crate::ui::session::SeedLevel::Warning => ToastLevel::Warning,
                    crate::ui::session::SeedLevel::Error => ToastLevel::Error,
                },
                text: line.text.clone(),
            });
        }
        let fragments = FragmentView {
            rows: seed
                .fragments
                .iter()
                .map(|fragment| FragmentRow {
                    key: fragment.key.clone(),
                    upload_id: fragment.upload_id.clone(),
                    initiated: Some(fragment.initiated.clone()),
                    class: Some(fragment.class.clone()),
                    parts: Some(fragment.parts),
                    bytes: Some(fragment.bytes),
                })
                .collect(),
            loading: false,
            loaded: !seed.fragments.is_empty(),
            error: None,
        };
        let connection_tester: std::sync::Arc<dyn ConnectionTester> = if demo_mode {
            std::sync::Arc::new(UnavailableConnectionTester)
        } else {
            std::sync::Arc::new(crate::ui::wiring::ProviderConnectionTester {
                credentials: credentials.clone(),
                runtime: runtime.clone(),
            })
        };
        let mut app = Self {
            model,
            bridge,
            browser,
            provider,
            connections,
            settings_path: settings_path.clone(),
            job_queues: Vec::new(),
            profile_generation: 0,
            profile_updating: false,
            profile_reads: Vec::new(),
            job_rows: transfers.clone(),
            pending_upload_selection: None,
            pending_connection_open: start_connection_dialog,
            pending_upload_dialog_open: start_upload_dialog,
            connections_path,
            credentials: credentials.clone(),
            connection_tester,
            demo_mode,
            locale,
            focus_handle,
            filter_input,
            palette_input,
            folder_input,
            palette_open: false,
            palette_selected: 0,
            palette_enter_pending: false,
            object_scroll: UniformListScrollHandle::new(),
            tree_scroll: gpui::ScrollHandle::new(),
            panel: PanelState {
                open: true,
                tab: PanelTab::Transfers,
                paused: false,
            },
            crumb_menu: None,
            toast: None,
            logs,
            transfers,
            fragments,
            favorites_view: false,
            show_fragments: false,
            demo_notice: seed.demo_notice,
            skip_reviews: SkipReviewList::default(),
            upload_batch_skips: Vec::new(),
            footer_account: seed.footer_account,
            footer_bucket: seed.footer_bucket,
            footer_policy: seed.footer_policy,
            hidden_completed: false,
            pending: None,
            runtime,
            tasks: Vec::new(),
            subscriptions: Vec::new(),
            event_task: None,
            initial_crumb_menu,
            settings_open: false,
            focus_folder_input: false,
            filter_sync_needed: false,
        };
        app.subscribe_inputs(cx);
        app.start_event_pump(cx);
        app.start_initial_browser_load(cx);
        // Dialog windows are hosted by `gpui_component::Root`, which is created
        // immediately after the shell view. Open the demo dialog after the first frame.
        if app.pending_connection_open || app.pending_upload_dialog_open {
            let weak = cx.entity().downgrade();
            window.on_next_frame(move |window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.consume_startup_dialogs(window, cx);
                });
            });
        }
        window.focus(&app.focus_handle);
        app
    }

    fn subscribe_inputs(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter_input.clone();
        self.subscriptions
            .push(cx.subscribe(&filter, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) && !this.filter_sync_needed {
                    let value = this.filter_input.read(cx).value().to_string();
                    if value != this.browser.filter() {
                        this.browser.set_filter(value);
                        this.request_selection_details(cx);
                        cx.notify();
                    }
                }
            }));
        let palette = self.palette_input.clone();
        self.subscriptions
            .push(cx.subscribe(&palette, |this, _, event, cx| match event {
                InputEvent::Change => {
                    this.palette_selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.palette_enter_pending = true;
                    cx.notify();
                }
                _ => {}
            }));
    }

    fn start_event_pump(&mut self, cx: &mut Context<Self>) {
        let receiver = self.bridge.events();
        let task = cx.spawn(async move |weak: WeakEntity<Self>, cx: &mut AsyncApp| {
            while let Ok(event) = receiver.recv().await {
                let updated = weak.update(cx, |this, cx| {
                    this.apply_bridge_event(event);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });
        self.event_task = Some(task);
    }

    fn apply_bridge_event(&mut self, event: BridgeEvent) {
        match &event {
            BridgeEvent::Message { level, text } => {
                let level = match level {
                    MessageLevel::Info => ToastLevel::Info,
                    MessageLevel::Warning => ToastLevel::Warning,
                    MessageLevel::Error => ToastLevel::Error,
                };
                self.push_log(None, level, text.clone());
                self.toast = Some(Toast {
                    level,
                    text: text.clone(),
                    at: Instant::now(),
                });
            }
            BridgeEvent::BatchStarted { .. } => {
                self.panel.open = true;
                self.panel.tab = PanelTab::Transfers;
            }
            BridgeEvent::ListingLoaded { .. } => {}
            BridgeEvent::ConnectionChanged { .. } => {}
            _ => {}
        }
        self.model.apply_bridge_event(event);
        if let Some(status) = self.model.status.take() {
            self.toast = Some(Toast {
                level: match status.level {
                    MessageLevel::Info => ToastLevel::Info,
                    MessageLevel::Warning => ToastLevel::Warning,
                    MessageLevel::Error => ToastLevel::Error,
                },
                text: status.text,
                at: Instant::now(),
            });
        }
    }

    fn start_initial_browser_load(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.initial_crumb_menu.take() {
            self.crumb_menu = Some(CrumbMenu { index });
        }
        // Production starts with saved buckets but no discovery page. The
        // demo seed already contains loaded pages; requesting again is a
        // no-op because BrowserState marks discovery Loaded.
        let connections: Vec<_> = self
            .browser
            .tree_rows()
            .into_iter()
            .filter_map(|row| match row.id {
                TreeNodeId::Connection(id) => Some(id),
                _ => None,
            })
            .collect();
        for connection in connections {
            if let Some(job) = self.browser.request_discovery(&connection) {
                self.load_bucket_page(job, cx);
            }
        }
        if let Some(folder) = self.browser.active_folder().cloned() {
            if let Some(job) = self.browser.ensure_folder_listing(&folder) {
                self.load_list_job(job, cx);
            }
        }
        self.request_selection_details(cx);
    }

    pub(crate) fn push_log(
        &mut self,
        time: Option<String>,
        level: ToastLevel,
        text: impl Into<String>,
    ) {
        self.logs.push_back(LogLine {
            time,
            level,
            text: text.into(),
        });
        while self.logs.len() > 500 {
            self.logs.pop_front();
        }
    }

    pub(crate) fn colors(&self, cx: &Context<Self>) -> ShellColors {
        if cx.theme().mode.is_dark() {
            ShellColors::dark()
        } else {
            ShellColors::light()
        }
    }

    // ------------------------------------------------------------------
    // Browser driver
    // ------------------------------------------------------------------

    pub(crate) fn spawn_profile_read<T: Send + 'static>(
        &mut self,
        future: impl std::future::Future<Output = T> + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        let task = self.runtime.spawn(future);
        self.profile_reads.retain(|read| !read.is_finished());
        self.profile_reads.push(task.abort_handle());
        task
    }

    /// Spawn a browse read whose output is the read's own result: a read that
    /// panicked arrives as an error, so a view waiting on it always leaves its
    /// loading state.
    pub(crate) fn spawn_browse_read<T: Send + 'static>(
        &mut self,
        future: impl std::future::Future<Output = Result<T, objport_core::browser::BrowseError>>
            + Send
            + 'static,
    ) -> impl std::future::Future<Output = Result<T, objport_core::browser::BrowseError>> {
        let task = self.spawn_profile_read(future);
        async move { joined_read(task.await) }
    }

    pub(crate) fn load_bucket_page(&mut self, job: BucketListJob, cx: &mut Context<Self>) {
        let generation = self.profile_generation;
        let provider = self.provider.clone();
        let connection = job.connection.as_str().to_owned();
        let request = job.clone();
        let read = self.spawn_browse_read(async move {
            match provider.discovery(&connection) {
                Some(discovery) => fetch_bucket_page(discovery.as_ref(), &request).await,
                None => Err(objport_core::browser::BrowseError::unsupported(
                    "No provider is configured for this connection.",
                )),
            }
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            let result = read.await;
            let _ = weak.update(cx, |this, cx| {
                if !this.profile_current(generation) {
                    return;
                }
                this.browser.apply_bucket_page(&job, result);
                cx.notify();
            });
        }));
    }

    pub(crate) fn load_list_job(&mut self, job: ListJob, cx: &mut Context<Self>) {
        let generation = self.profile_generation;
        let provider = self.provider.clone();
        let request = job.clone();
        let read = self.spawn_browse_read(async move {
            match super::session::resolve_bucket(provider.as_ref(), request.folder.bucket()) {
                Some(storage) => fetch_list_page(storage.as_ref(), &request).await,
                None => Err(objport_core::browser::BrowseError::unsupported(
                    "No provider is configured for this bucket.",
                )),
            }
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            let result = read.await;
            let _ = weak.update(cx, |this, cx| {
                if !this.profile_current(generation) {
                    return;
                }
                this.browser.apply_list_page(&job, result);
                this.after_list_change(cx);
                cx.notify();
            });
        }));
    }

    pub(crate) fn after_list_change(&mut self, cx: &mut Context<Self>) {
        self.request_selection_details(cx);
        self.pump_head_jobs(cx);
    }

    pub(crate) fn schedule_visible_heads(
        &mut self,
        visible: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) {
        self.browser.schedule_visible_archive_heads(visible);
        self.pump_head_jobs(cx);
    }

    pub(crate) fn request_selection_details(&mut self, cx: &mut Context<Self>) {
        if self.browser.request_selection_details() {
            self.pump_head_jobs(cx);
        }
    }

    fn pump_head_jobs(&mut self, cx: &mut Context<Self>) {
        for job in self.browser.take_head_jobs() {
            self.load_head_job(job, cx);
        }
    }

    pub(crate) fn load_head_job(&mut self, job: HeadJob, cx: &mut Context<Self>) {
        let generation = self.profile_generation;
        let provider = self.provider.clone();
        let request = job.clone();
        let read = self.spawn_browse_read(async move {
            match super::session::resolve_bucket(provider.as_ref(), &request.bucket) {
                Some(storage) => fetch_head_details(storage.as_ref(), &request).await,
                None => Err(objport_core::browser::BrowseError::unsupported(
                    "No provider is configured for this bucket.",
                )),
            }
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            let result = read.await;
            let _ = weak.update(cx, |this, cx| {
                if !this.profile_current(generation) {
                    return;
                }
                this.browser.apply_head(&job, result);
                this.pump_head_jobs(cx);
                cx.notify();
            });
        }));
    }

    pub(crate) fn activate_folder(&mut self, folder: FolderId, cx: &mut Context<Self>) {
        let open = self.browser.open_folder(folder);
        self.show_opened_tab(open, cx);
    }

    fn show_opened_tab(&mut self, open: crate::browser_state::OpenTab, cx: &mut Context<Self>) {
        self.favorites_view = false;
        self.show_fragments = false;
        self.filter_sync_needed = true;
        if let Some(job) = open.list {
            self.load_list_job(job, cx);
        }
        self.request_selection_details(cx);
        cx.notify();
    }

    pub(crate) fn focus_tab(&mut self, tab: TabId, cx: &mut Context<Self>) {
        self.favorites_view = false;
        self.show_fragments = false;
        if self.browser.focus_tab(tab) {
            if let Some(folder) = self.browser.active_folder().cloned() {
                if let Some(job) = self.browser.ensure_folder_listing(&folder) {
                    self.load_list_job(job, cx);
                }
            }
            self.filter_sync_needed = true;
            self.request_selection_details(cx);
            cx.notify();
        }
    }

    pub(crate) fn close_tab(&mut self, tab: TabId, cx: &mut Context<Self>) {
        self.browser.close_tab(tab);
        self.filter_sync_needed = true;
        if let Some(folder) = self.browser.active_folder().cloned() {
            if let Some(job) = self.browser.ensure_folder_listing(&folder) {
                self.load_list_job(job, cx);
            }
        }
        self.request_selection_details(cx);
        cx.notify();
    }

    pub(crate) fn close_active_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.browser.active_tab() {
            self.close_tab(tab, cx);
        }
    }

    pub(crate) fn toggle_tree_row(&mut self, row: &TreeRow, cx: &mut Context<Self>) {
        match &row.id {
            TreeNodeId::Connection(connection) => {
                let expanded = !row.expanded;
                self.browser.set_connection_expanded(connection, expanded);
                if expanded {
                    if let Some(job) = self.browser.request_discovery(connection) {
                        self.load_bucket_page(job, cx);
                    }
                }
            }
            TreeNodeId::Bucket(bucket) => {
                let expanded = !row.expanded;
                let job = self.browser.set_bucket_expanded(bucket, expanded);
                if let Some(job) = job {
                    self.load_list_job(job, cx);
                } else if expanded {
                    self.activate_folder(FolderId::root(bucket.clone()), cx);
                }
            }
            TreeNodeId::Folder(folder) => {
                let expanded = !row.expanded;
                let job = self.browser.set_folder_expanded(folder, expanded);
                if let Some(job) = job {
                    self.load_list_job(job, cx);
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn open_tree_row(&mut self, row: &TreeRow, cx: &mut Context<Self>) {
        match &row.id {
            TreeNodeId::Connection(connection) => {
                let expanded = !row.expanded;
                self.browser.set_connection_expanded(connection, expanded);
                if expanded {
                    if let Some(job) = self.browser.request_discovery(connection) {
                        self.load_bucket_page(job, cx);
                    }
                }
            }
            TreeNodeId::Bucket(_) | TreeNodeId::Folder(_) => {
                if let Some(open) = self.browser.open_tree_node(row) {
                    self.show_opened_tab(open, cx);
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn select_object_row(
        &mut self,
        row_id: &RowId,
        event: &gpui::ClickEvent,
        cx: &mut Context<Self>,
    ) {
        let mode = if event.modifiers().shift {
            SelectMode::Extend
        } else if event.modifiers().platform {
            SelectMode::Toggle
        } else {
            SelectMode::Replace
        };
        if self.browser.select_row(row_id, mode) {
            self.request_selection_details(cx);
            cx.notify();
        }
    }

    pub(crate) fn refresh_active(&mut self, cx: &mut Context<Self>) {
        if let Some(folder) = self.browser.active_folder().cloned() {
            if let Some(job) = self.browser.refresh_folder(&folder) {
                self.push_log(
                    None,
                    ToastLevel::Info,
                    tr(self.locale, "action.refreshStarted"),
                );
                self.load_list_job(job, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn active_bucket(&self) -> Option<&BucketId> {
        self.browser.active_folder().map(|folder| folder.bucket())
    }

    pub(crate) fn browse_for(
        &self,
        bucket: &BucketId,
    ) -> Option<objport_core::browser::BrowseStorageHandle> {
        if self.profile_updating {
            return None;
        }
        super::session::resolve_bucket(self.provider.as_ref(), bucket)
    }

    pub(crate) fn copy_text(&mut self, cx: &mut Context<Self>, text: String) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast = Some(Toast {
            level: ToastLevel::Success,
            text: tr(self.locale, "action.copied").to_owned(),
            at: Instant::now(),
        });
    }

    pub(crate) fn set_palette_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = open;
        self.palette_selected = 0;
        if open {
            self.palette_input.update(cx, |state, cx| {
                state.set_value("", window, cx);
                state.focus(window, cx);
            });
        } else {
            window.focus(&self.focus_handle);
        }
        cx.notify();
    }

    pub(crate) fn palette_entries(&self, cx: &App) -> Vec<PaletteEntry> {
        let query = self.palette_input.read(cx).value().to_lowercase();
        let mut entries = Vec::new();
        let mut command = |_id: &'static str, label: &'static str, action: PaletteAction| {
            entries.push(PaletteEntry {
                label: label.to_owned(),
                detail: String::new(),
                action,
            });
        };
        command(
            "connect",
            tr(self.locale, "palette.connecting"),
            PaletteAction::Connect,
        );
        command(
            "upload",
            tr(self.locale, "nav.upload"),
            PaletteAction::Upload,
        );
        command(
            "download",
            tr(self.locale, "nav.upload"),
            PaletteAction::Download,
        );
        command(
            "refresh",
            tr(self.locale, "menu.refresh"),
            PaletteAction::Refresh,
        );
        command(
            "folder",
            tr(self.locale, "palette.emptyFolder"),
            PaletteAction::NewFolder,
        );
        command(
            "transfers",
            tr(self.locale, "palette.showTransfers"),
            PaletteAction::ShowTransfers,
        );
        command(
            "logs",
            tr(self.locale, "palette.showLogs"),
            PaletteAction::ShowLogs,
        );
        command(
            "fragments",
            tr(self.locale, "nav.fragments"),
            PaletteAction::ShowFragments,
        );
        command(
            "favorites",
            tr(self.locale, "nav.favorites"),
            PaletteAction::ShowFavorites,
        );
        command(
            "locale",
            tr(self.locale, "palette.switchLocale"),
            PaletteAction::SwitchLocale,
        );
        command(
            "settings",
            tr(self.locale, "palette.settings"),
            PaletteAction::Settings,
        );
        for row in self.browser.tree_rows() {
            if let TreeNodeId::Bucket(bucket) = row.id {
                entries.push(PaletteEntry {
                    label: bucket.name().to_owned(),
                    detail: bucket.region().to_owned(),
                    action: PaletteAction::OpenBucket(bucket),
                });
            }
        }
        for row in self.browser.rows() {
            let detail = row
                .object_key
                .as_ref()
                .map(|key| key.as_str().to_owned())
                .unwrap_or_else(|| {
                    row.folder
                        .as_ref()
                        .map(|folder| folder.to_string())
                        .unwrap_or_default()
                });
            entries.push(PaletteEntry {
                label: row.name.clone(),
                detail,
                action: PaletteAction::OpenRow(row.id.clone()),
            });
        }
        if !query.trim().is_empty() {
            entries.retain(|entry| {
                entry.label.to_lowercase().contains(&query)
                    || entry.detail.to_lowercase().contains(&query)
            });
        }
        entries.truncate(80);
        entries
    }

    pub(crate) fn run_palette_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.palette_entries(cx);
        let Some(entry) = entries.get(self.palette_selected).cloned() else {
            return;
        };
        self.palette_open = false;
        self.palette_selected = 0;
        match entry.action {
            PaletteAction::Connect => self.connect_first(cx),
            PaletteAction::Upload => self.request_upload(window, cx),
            PaletteAction::Download => self.download_selection(window, cx),
            PaletteAction::Refresh => self.refresh_active(cx),
            PaletteAction::NewFolder => self.begin_new_folder(cx),
            PaletteAction::ShowTransfers => {
                self.panel.open = true;
                self.panel.tab = PanelTab::Transfers;
            }
            PaletteAction::ShowLogs => {
                self.panel.open = true;
                self.panel.tab = PanelTab::Logs;
            }
            PaletteAction::ShowFragments => self.open_fragments(cx),
            PaletteAction::ShowFavorites => self.open_favorites(cx),
            PaletteAction::SwitchLocale => self.switch_locale(cx),
            PaletteAction::Settings => self.settings_open = true,
            PaletteAction::OpenBucket(bucket) => {
                self.activate_folder(FolderId::root(bucket), cx);
            }
            PaletteAction::OpenRow(row) => {
                if let Some(folder) = row.as_folder_prefix() {
                    let bucket = self.active_bucket().cloned();
                    if let Some(bucket) = bucket {
                        self.activate_folder(FolderId::new(bucket, folder), cx);
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn connect_first(&mut self, cx: &mut Context<Self>) {
        self.refresh_buckets(cx);
        let connection = self
            .browser
            .tree_rows()
            .into_iter()
            .find_map(|row| match row.id {
                TreeNodeId::Connection(id) => Some((id, row.expanded)),
                _ => None,
            });
        if let Some((connection, _)) = connection {
            self.browser.set_connection_expanded(&connection, true);
            if let Some(job) = self.browser.request_discovery(&connection) {
                self.load_bucket_page(job, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn begin_new_folder(&mut self, cx: &mut Context<Self>) {
        let Some(_) = self.active_bucket() else {
            self.toast = Some(Toast {
                level: ToastLevel::Warning,
                text: tr(self.locale, "action.noTarget").to_owned(),
                at: Instant::now(),
            });
            return;
        };
        // The actual InputState is created here so the overlay only renders it.
        self.pending = Some(PendingModal::NewFolder { error: None });
        self.focus_folder_input = true;
        cx.notify();
    }

    pub(crate) fn open_fragments(&mut self, cx: &mut Context<Self>) {
        self.favorites_view = false;
        self.show_fragments = true;
        if !self.fragments.loaded {
            self.load_fragments(cx);
        }
        cx.notify();
    }

    pub(crate) fn open_favorites(&mut self, cx: &mut Context<Self>) {
        self.show_fragments = false;
        self.favorites_view = true;
        cx.notify();
    }

    pub(crate) fn load_fragments(&mut self, cx: &mut Context<Self>) {
        let Some(bucket) = self.active_bucket().cloned() else {
            return;
        };
        let Some(storage) = self.browse_for(&bucket) else {
            self.fragments.error = Some(tr(self.locale, "toolbar.reason.noBackend").to_owned());
            return;
        };
        let prefix = self
            .browser
            .active_folder()
            .map(|folder| folder.prefix().to_owned())
            .unwrap_or_default();
        self.fragments.loading = true;
        self.fragments.error = None;
        let generation = self.profile_generation;
        let read = self
            .spawn_browse_read(async move { storage.list_fragments(&prefix, None, None).await });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            let result = read.await;
            let _ = weak.update(cx, |this, cx| {
                if !this.profile_current(generation) || this.active_bucket() != Some(&bucket) {
                    return;
                }
                this.fragments.loading = false;
                this.fragments.loaded = true;
                match result {
                    Ok(page) => {
                        this.fragments.rows = page
                            .fragments
                            .into_iter()
                            .map(|fragment| FragmentRow {
                                key: fragment.key.as_str().to_owned(),
                                upload_id: fragment.upload_id,
                                initiated: fragment.initiated,
                                class: fragment.storage_class.map(|class| class.to_string()),
                                parts: None,
                                bytes: None,
                            })
                            .collect();
                    }
                    Err(error) => {
                        this.fragments.error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn switch_locale(&mut self, cx: &mut Context<Self>) {
        self.locale = match self.locale {
            Locale::En => Locale::Zh,
            Locale::Zh => Locale::En,
        };
        crate::i18n::set_component_locale(self.locale);
        let _ = cx;
    }

    pub(crate) fn live_transfer_count(&self) -> usize {
        self.job_rows
            .iter()
            .filter(|row| {
                !matches!(
                    row.phase,
                    JobRowPhase::Completed
                        | JobRowPhase::Skipped
                        | JobRowPhase::SkippedRemoteExisting
                )
            })
            .count()
    }

    pub(crate) fn transfer_speed(&self) -> u64 {
        if !self.job_queues.is_empty() {
            return self.job_queues.iter().map(|slot| slot.speed_bps).sum();
        }
        self.job_rows.iter().filter_map(|row| row.speed_bps).sum()
    }

    pub(crate) fn pause_all(&mut self, cx: &mut Context<Self>) {
        self.panel.paused = true;
        for slot in &self.job_queues {
            slot.queue.pause_all();
        }
        for row in &mut self.job_rows {
            if row.id.0 == usize::MAX
                && !matches!(
                    row.phase,
                    JobRowPhase::Completed
                        | JobRowPhase::Skipped
                        | JobRowPhase::SkippedRemoteExisting
                        | JobRowPhase::Failed
                        | JobRowPhase::Conflict
                        | JobRowPhase::Attention
                        | JobRowPhase::Paused
                )
            {
                row.phase = JobRowPhase::Paused;
            }
        }
        if self.bridge.capabilities().remote_transfer {
            let _ = self.bridge.send(BridgeCommand::Pause);
        }
        cx.notify();
    }

    pub(crate) fn resume_all(&mut self, cx: &mut Context<Self>) {
        self.panel.paused = false;
        for slot in &self.job_queues {
            slot.queue.resume_all();
        }
        for row in &mut self.job_rows {
            if row.id.0 == usize::MAX && row.phase == JobRowPhase::Paused {
                row.phase = JobRowPhase::Uploading;
            }
        }
        if self.bridge.capabilities().remote_transfer {
            let _ = self.bridge.send(BridgeCommand::Resume);
        }
        cx.notify();
    }

    pub(crate) fn clear_completed(&mut self, cx: &mut Context<Self>) {
        self.hidden_completed = true;
        for slot in &self.job_queues {
            slot.queue.clear_completed();
        }
        self.job_rows.retain(|row| {
            row.id.0 != usize::MAX
                || !matches!(
                    row.phase,
                    JobRowPhase::Completed
                        | JobRowPhase::Skipped
                        | JobRowPhase::SkippedRemoteExisting
                )
        });
        cx.notify();
    }
}

/// A background read's own result. A read that panicked becomes a failure, so
/// its view leaves the loading state instead of waiting forever. An aborted
/// read only happens on a profile change, and the caller's generation check
/// discards it.
pub(crate) fn joined_read<T>(
    joined: Result<Result<T, objport_core::browser::BrowseError>, tokio::task::JoinError>,
) -> Result<T, objport_core::browser::BrowseError> {
    joined.unwrap_or_else(|_| {
        Err(objport_core::browser::BrowseError::permanent(
            "the background request stopped before it returned a result",
        ))
    })
}

fn spawn_on_runtime<T: Send + 'static>(
    runtime: &Arc<tokio::runtime::Runtime>,
    future: impl std::future::Future<Output = T> + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = async_channel::bounded(1);
    runtime.spawn(async move {
        let value = future.await;
        let _ = tx.send(value).await;
    });
    rx
}

#[derive(Clone)]
pub(crate) struct PaletteEntry {
    pub label: String,
    pub detail: String,
    pub action: PaletteAction,
}

#[derive(Clone)]
pub(crate) enum PaletteAction {
    Connect,
    Upload,
    Download,
    Refresh,
    NewFolder,
    ShowTransfers,
    ShowLogs,
    ShowFragments,
    ShowFavorites,
    SwitchLocale,
    Settings,
    OpenBucket(BucketId),
    OpenRow(RowId),
}

impl ObjPortApp {
    // The remaining controller methods are small and deliberately synchronous:
    // they only mutate local state or hand off to the runtime.

    pub(crate) fn set_toast(&mut self, level: ToastLevel, text: impl Into<String>) {
        self.toast = Some(Toast {
            level,
            text: text.into(),
            at: Instant::now(),
        });
    }

    pub(crate) fn new_connection_shortcut(&mut self, cx: &mut Context<Self>) {
        // The connection dialog is provided by the dialogs owner. Until it is
        // registered, the shell focuses the first saved connection or explains
        // the missing provider honestly.
        self.connect_first(cx);
    }

    pub(crate) fn refresh_buckets(&mut self, cx: &mut Context<Self>) {
        if !self.profile_updating {
            self.rebuild_browser_from_profile(cx);
        }
        cx.notify();
    }

    pub(crate) fn collapse_all(&mut self, cx: &mut Context<Self>) {
        let connections: Vec<_> = self
            .browser
            .tree_rows()
            .into_iter()
            .filter_map(|row| match row.id {
                TreeNodeId::Connection(id) => Some(id),
                _ => None,
            })
            .collect();
        for connection in connections {
            self.browser.set_connection_expanded(&connection, false);
        }
        cx.notify();
    }

    pub(crate) fn load_crumb_more(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == 0 {
            if let Some(bucket) = self.active_bucket().cloned() {
                let connection = bucket.connection().clone();
                if let Some(job) = self.browser.request_more_buckets(&connection) {
                    self.load_bucket_page(job, cx);
                }
            }
        } else if let Some(job) = self.browser.load_crumb_more(index) {
            self.load_list_job(job, cx);
        }
        cx.notify();
    }

    pub(crate) fn begin_delete_selection(&mut self, cx: &mut Context<Self>) {
        self.prepare_confirmation(false, cx);
    }

    pub(crate) fn begin_restore_selection(&mut self, cx: &mut Context<Self>) {
        self.prepare_confirmation(true, cx);
    }

    fn prepare_confirmation(&mut self, restore: bool, cx: &mut Context<Self>) {
        let rows = self.browser.selected_rows();
        if rows.is_empty() {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noSelection"),
            );
            return;
        }
        let Some(folder) = self.browser.active_folder().cloned() else {
            return;
        };
        let Some(storage) = self.browse_for(folder.bucket()) else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noBackend"),
            );
            return;
        };
        let generation = self.profile_generation;
        let description = format!(
            "oss://{}/{} ({})",
            folder.bucket().name(),
            folder.prefix(),
            folder.bucket().region()
        );
        let read = self.spawn_browse_read(async move {
            let mut keys = freeze_keys(storage.as_ref(), rows).await?;
            if restore {
                keys.retain(|key| !key.as_str().ends_with('/'));
            }
            Ok::<_, objport_core::browser::BrowseError>(FrozenTarget::new(
                folder.bucket().clone(),
                storage,
                keys,
                generation,
            ))
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            let result = read.await;
            let _ = weak.update(cx, |this, cx| {
                if !this.profile_current(generation) {
                    return;
                }
                match result {
                    Ok(target) if target.keys.is_empty() => {
                        this.set_toast(ToastLevel::Info, tr(this.locale, "objects.empty"))
                    }
                    Ok(target) if this.pending.is_none() => {
                        this.pending = Some(if restore {
                            PendingModal::ConfirmRestore {
                                target,
                                days: 7,
                                description,
                            }
                        } else {
                            PendingModal::ConfirmDelete {
                                target,
                                description,
                            }
                        });
                    }
                    Ok(_) => {}
                    Err(error) => this.set_toast(ToastLevel::Error, error.to_string()),
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn confirm_delete(&mut self, cx: &mut Context<Self>) {
        let Some(PendingModal::ConfirmDelete { target, .. }) = self.pending.take() else {
            return;
        };
        if !self.profile_current(target.generation) {
            return;
        }
        let bucket = target.bucket.clone();
        let generation = target.generation;
        let rx = spawn_on_runtime(&self.runtime, async move { target.delete().await });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    match result {
                        Ok(report) => {
                            let (confirmed, failed, unconfirmed) = report.counts();
                            let unattempted = report.unattempted_count();
                            this.set_toast(
                                if confirmed == report.requested {
                                    ToastLevel::Success
                                } else {
                                    ToastLevel::Warning
                                },
                                format!(
                                    "{} | {} | {confirmed}/{} | {}: {}",
                                    tr(this.locale, "action.deleteStarted"),
                                    bucket.name(),
                                    report.requested,
                                    tr(this.locale, "panel.failed"),
                                    failed,
                                ),
                            );
                            if unconfirmed > 0 || unattempted > 0 {
                                this.push_log(
                                    None,
                                    ToastLevel::Warning,
                                    format!(
                                        "{unconfirmed} unconfirmed · {unattempted} unattempted"
                                    ),
                                );
                            }
                            if let Some(interruption) = report.interrupted {
                                this.push_log(
                                    None,
                                    ToastLevel::Error,
                                    interruption.error.to_string(),
                                );
                            }
                            if let Some(folder) = this
                                .browser
                                .active_folder()
                                .filter(|folder| {
                                    this.profile_current(generation) && folder.bucket() == &bucket
                                })
                                .cloned()
                            {
                                if let Some(job) = this.browser.refresh_folder(&folder) {
                                    this.load_list_job(job, cx);
                                }
                            }
                        }
                        Err(error) => this.set_toast(ToastLevel::Error, error.to_string()),
                    }
                    cx.notify();
                });
            }
        }));
        cx.notify();
    }

    pub(crate) fn confirm_restore(&mut self, days: u32, cx: &mut Context<Self>) {
        let Some(PendingModal::ConfirmRestore { target, .. }) = self.pending.take() else {
            return;
        };
        if !self.profile_current(target.generation) {
            return;
        }
        let FrozenTarget {
            storage,
            keys,
            bucket,
            generation,
        } = target;
        let rx = spawn_on_runtime(&self.runtime, async move {
            let mut started = 0usize;
            let mut skipped = 0usize;
            let mut errors = Vec::new();
            for key in keys {
                match objport_core::object_actions::request_restore(
                    storage.as_ref(),
                    &key,
                    days,
                    objport_core::browser::RestorePriority::Standard,
                )
                .await
                {
                    Ok(objport_core::browser::RestoreOutcome::Initiated) => started += 1,
                    Ok(_) => skipped += 1,
                    Err(error) => errors.push(error.to_string()),
                }
            }
            (started, skipped, errors)
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok((started, skipped, errors)) = rx.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    if !errors.is_empty() {
                        this.set_toast(ToastLevel::Error, errors.join(" · "));
                    } else {
                        this.set_toast(
                            ToastLevel::Success,
                            format!(
                                "{} {} · {} {}",
                                tr(this.locale, "action.restoreStarted"),
                                started,
                                tr(this.locale, "panel.jobSkipped"),
                                skipped
                            ),
                        );
                    }
                    if let Some(folder) = this
                        .browser
                        .active_folder()
                        .filter(|folder| {
                            this.profile_current(generation) && folder.bucket() == &bucket
                        })
                        .cloned()
                    {
                        if let Some(job) = this.browser.refresh_folder(&folder) {
                            this.load_list_job(job, cx);
                        }
                    }
                    cx.notify();
                });
            }
        }));
        cx.notify();
    }

    pub(crate) fn confirm_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.folder_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            if let Some(PendingModal::NewFolder { error }) = &mut self.pending {
                *error = Some(tr(self.locale, "action.prefixRequired").to_owned());
            }
            cx.notify();
            return;
        }
        let Some(bucket) = self.active_bucket().cloned() else {
            return;
        };
        let Some(storage) = self.browse_for(&bucket) else {
            self.set_toast(
                ToastLevel::Warning,
                tr(self.locale, "toolbar.reason.noBackend"),
            );
            return;
        };
        let current_prefix = self
            .browser
            .active_folder()
            .map(|folder| folder.prefix().to_owned())
            .unwrap_or_default();
        let mut prefix = String::new();
        prefix.push_str(&current_prefix);
        let trimmed = name.trim_matches('/');
        if !trimmed.is_empty() {
            prefix.push_str(trimmed);
            prefix.push('/');
        }
        self.pending = None;
        let rx = spawn_on_runtime(&self.runtime, async move {
            storage.create_folder(&prefix).await
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    match result {
                        Ok(()) => {
                            this.set_toast(
                                ToastLevel::Success,
                                tr(this.locale, "action.folderCreated"),
                            );
                            if let Some(folder) = this.browser.active_folder().cloned() {
                                if let Some(job) = this.browser.refresh_folder(&folder) {
                                    this.load_list_job(job, cx);
                                }
                            }
                        }
                        Err(error) => this.set_toast(ToastLevel::Error, error.to_string()),
                    }
                    cx.notify();
                });
            }
        }));
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub(crate) fn abort_fragment(&mut self, row: FragmentRow, cx: &mut Context<Self>) {
        let Some(bucket) = self.active_bucket().cloned() else {
            return;
        };
        let Some(storage) = self.browse_for(&bucket) else {
            return;
        };
        let key = row.key.clone();
        let upload_id = row.upload_id.clone();
        let rx = spawn_on_runtime(&self.runtime, async move {
            let Ok(key) = objport_core::ObjectKey::new(key) else {
                return Err(objport_core::browser::BrowseError::permanent(
                    "The fragment key is malformed.",
                ));
            };
            storage.abort_fragment(&key, &upload_id).await
        });
        self.tasks.push(cx.spawn(async move |weak, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    match result {
                        Ok(()) => {
                            this.fragments.rows.retain(|candidate| {
                                candidate.key != row.key || candidate.upload_id != row.upload_id
                            });
                            this.set_toast(
                                ToastLevel::Success,
                                tr(this.locale, "action.deleteStarted"),
                            );
                        }
                        Err(error) => this.set_toast(ToastLevel::Error, error.to_string()),
                    }
                    cx.notify();
                });
            }
        }));
    }

    pub(crate) fn toggle_favorite_current(&mut self, cx: &mut Context<Self>) {
        let Some(bucket) = self.active_bucket().cloned() else {
            return;
        };
        let prefix = self
            .browser
            .active_folder()
            .map(|folder| folder.prefix().trim_end_matches('/').to_owned())
            .unwrap_or_default();
        let Some(connection) =
            SavedConnectionId::from_stored(bucket.connection().as_str().to_owned())
        else {
            return;
        };
        match self
            .connections
            .toggle_favorite(&connection, bucket.name(), &prefix)
        {
            Ok(true) => {
                self.set_toast(ToastLevel::Success, tr(self.locale, "action.favoriteAdded"))
            }
            Ok(false) => self.set_toast(
                ToastLevel::Success,
                tr(self.locale, "action.favoriteRemoved"),
            ),
            Err(error) => self.set_toast(ToastLevel::Error, error.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn open_favorite(
        &mut self,
        connection: &str,
        bucket: &str,
        prefix: &str,
        cx: &mut Context<Self>,
    ) {
        let connection_id = crate::browser_state::ConnectionId::new(connection.to_owned());
        if !self
            .browser
            .tree_rows()
            .iter()
            .any(|row| matches!(&row.id, TreeNodeId::Connection(id) if id == &connection_id))
        {
            let label = self
                .connections
                .connection(
                    &SavedConnectionId::from_stored(connection.to_owned())
                        .expect("a saved connection id was validated above"),
                )
                .map(|connection| connection.label.clone())
                .unwrap_or_else(|| connection.to_owned());
            self.browser.add_connection(connection_id.clone(), label);
        }
        let Some(bucket_id) = self.browser.add_saved_bucket(
            &connection_id,
            bucket.to_owned(),
            self.connections
                .connection(
                    &SavedConnectionId::from_stored(connection.to_owned())
                        .expect("a saved connection id was validated above"),
                )
                .and_then(|candidate| candidate.bucket_region(bucket))
                .unwrap_or("cn-hangzhou")
                .to_owned(),
        ) else {
            return;
        };
        let folder = if prefix.trim().is_empty() {
            FolderId::root(bucket_id)
        } else {
            FolderId::new(bucket_id, format!("{}/", prefix.trim_matches('/')))
        };
        self.activate_folder(folder, cx);
    }

    pub(crate) fn retry_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(folder) = self.browser.active_folder().cloned() {
            if let Some(job) = self.browser.refresh_folder(&folder) {
                self.load_list_job(job, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn load_more_objects(&mut self, cx: &mut Context<Self>) {
        if let Some(folder) = self.browser.active_folder().cloned() {
            if let Some(job) = self.browser.load_more(&folder) {
                self.load_list_job(job, cx);
            }
        }
        cx.notify();
    }
}

impl RowId {
    pub(crate) fn label(&self) -> String {
        match self {
            RowId::Folder(prefix) => prefix.clone(),
            RowId::Object(key) => key.clone(),
        }
    }
}

impl ObjPortApp {
    fn sync_filter_from_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.filter_sync_needed {
            return;
        }
        self.filter_sync_needed = false;
        let filter = self.browser.filter().to_owned();
        let input = self.filter_input.clone();
        if input.read(cx).value().as_str() != filter.as_str() {
            input.update(cx, |state, cx| state.set_value(filter, window, cx));
        }
    }
}

impl ObjPortApp {
    /// Consume the demo's initial view flags after the window and Root layers
    /// exist. Called from a short deferred task, never from `new` or render.
    pub(crate) fn consume_startup_dialogs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_connection_open {
            self.pending_connection_open = false;
            self.open_connection_dialog(window, cx, None);
        } else if self.pending_upload_dialog_open {
            self.pending_upload_dialog_open = false;
            self.request_upload(window, cx);
        }
    }
}

impl Focusable for ObjPortApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ObjPortApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = self.colors(cx);
        let resizable_state = window.use_keyed_state("objport-split", cx, |_, _| {
            gpui_component::resizable::ResizableState::default()
        });
        self.sync_filter_from_active_tab(window, cx);
        // The crumb popup is deferred to paint above the whole tree so the
        // center pane cannot cover or clip it. That also lifts it over the
        // palette scrim, shell modals and native dialogs, so drop it before
        // any of those is rendered.
        if self.palette_open
            || self.pending.is_some()
            || self.settings_open
            || window.has_active_dialog(cx)
        {
            self.crumb_menu = None;
        }
        let body = h_resizable("objport-main-split")
            .with_state(&resizable_state)
            .child(
                resizable_panel()
                    .size(px(248.0))
                    .size_range(px(180.0)..px(420.0))
                    .child(
                        div()
                            .size_full()
                            .min_w_0()
                            .child(self.render_tree(window, cx)),
                    ),
            )
            .child(
                resizable_panel()
                    .size(px(720.0))
                    .size_range(px(420.0)..px(2000.0))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .bg(colors.bg)
                            .child(self.render_tab_strip(cx))
                            .child(self.render_breadcrumb(cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .child(self.render_center(window, cx)),
                            )
                            .child(self.render_panel(window, cx)),
                    ),
            )
            .child(
                resizable_panel()
                    .size(px(260.0))
                    .size_range(px(220.0)..px(400.0))
                    .child(
                        div()
                            .size_full()
                            .min_w_0()
                            .child(self.render_inspector(window, cx)),
                    ),
            );

        let palette = if self.palette_open {
            Some(self.render_palette(window, cx).into_any_element())
        } else {
            None
        };
        let overlay = self
            .render_overlay(window, cx)
            .map(|overlay| overlay.into_any_element());
        let dialogs = Root::render_dialog_layer(window, cx);

        div()
            .id("objport-shell")
            .key_context("ObjPortShell")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .text_color(colors.text)
            .font(gpui::font(".SystemUIFont"))
            .text_size(px(13.0))
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &CloseTab, window, cx| {
                    this.close_active_tab(cx);
                    window.focus(&this.focus_handle);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &OpenPalette, window, cx| {
                    this.set_palette_open(true, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &RefreshFolder, _, cx| {
                    this.refresh_active(cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &FocusFilter, window, cx| {
                    let handle = this.filter_input.focus_handle(cx);
                    window.focus(&handle);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &UploadAction, window, cx| {
                    this.request_upload(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &DownloadAction, window, cx| {
                    this.download_selection(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &DeleteAction, _, cx| {
                    this.begin_delete_selection(cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &RestoreAction, _, cx| {
                    this.begin_restore_selection(cx);
                }),
            )
            .on_action(
                cx.listener(|this: &mut ObjPortApp, _: &NewFolderAction, _, cx| {
                    this.begin_new_folder(cx);
                }),
            )
            .on_action(cx.listener(|_: &mut ObjPortApp, _: &CloseOverlay, _, cx| {
                cx.propagate();
            }))
            .on_key_down(cx.listener(
                |this: &mut ObjPortApp, event: &gpui::KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => {
                            if this.palette_open {
                                this.set_palette_open(false, window, cx);
                            } else if this.pending.is_some() {
                                this.pending = None;
                                cx.notify();
                            } else if this.settings_open {
                                this.settings_open = false;
                                cx.notify();
                            } else if this.crumb_menu.is_some() {
                                this.crumb_menu = None;
                                cx.notify();
                            }
                        }
                        "up" if this.palette_open => {
                            this.palette_selected = this.palette_selected.saturating_sub(1);
                            cx.notify();
                        }
                        "down" if this.palette_open => {
                            let count = this.palette_entries(cx).len();
                            if this.palette_selected + 1 < count {
                                this.palette_selected += 1;
                            }
                            cx.notify();
                        }
                        _ => {}
                    }
                },
            ))
            .on_drop::<gpui::ExternalPaths>(cx.listener(
                |this: &mut ObjPortApp, paths: &gpui::ExternalPaths, window, cx| {
                    this.handle_file_drop(paths, window, cx);
                },
            ))
            .child(self.render_header(cx))
            .child(div().flex_1().min_h_0().w_full().child(body))
            .child(self.render_status(cx))
            .children(palette)
            .children(overlay)
            .children(dialogs)
    }
}

impl Drop for ObjPortApp {
    fn drop(&mut self) {
        for slot in &self.job_queues {
            slot.queue.shutdown();
        }
        self.bridge.shutdown();
    }
}

#[cfg(test)]
mod hidden_target_tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use objport_core::browser::{
        BrowseError, BrowseStorage, DeleteBatchResult, DeleteFailure, DirectoryPage,
        DownloadResponse, FragmentPage, ObjectDetails, ObjectEntry, RestoreOutcome,
        RestorePriority,
    };
    use objport_core::{ObjectKey, Storage, StorageClass, Target};

    use super::{freeze_keys, BrowserState, BucketId, FolderId, FrozenTarget, RowId};

    struct MemoryBrowse {
        target: Target,
        keys: Mutex<BTreeMap<String, Option<Vec<u8>>>>,
        scan_gate: Option<(async_channel::Sender<()>, async_channel::Receiver<()>)>,
    }

    impl MemoryBrowse {
        fn new(bucket: &str, region: &str) -> Self {
            Self {
                target: Target::new("test", bucket, region).unwrap(),
                keys: Mutex::new(BTreeMap::new()),
                scan_gate: None,
            }
        }
        fn insert(&self, key: &str) {
            self.keys
                .lock()
                .unwrap()
                .insert(key.to_owned(), Some(Vec::new()));
        }
    }

    #[async_trait]
    impl Storage for MemoryBrowse {
        fn target(&self) -> &Target {
            &self.target
        }
        async fn prepare_create(
            &self,
            request: objport_core::PrepareRequest<'_>,
        ) -> Result<objport_core::PreparedCreate, objport_core::StorageError> {
            let _ = request;
            Err(objport_core::StorageError::Unsupported {
                message: "test".into(),
            })
        }
        async fn initiate_multipart(
            &self,
            request: objport_core::InitiateRequest<'_>,
        ) -> Result<objport_core::InitiateResult, objport_core::StorageError> {
            let _ = request;
            Err(objport_core::StorageError::Unsupported {
                message: "test".into(),
            })
        }
        async fn upload_part(
            &self,
            request: objport_core::UploadPartRequest<'_>,
        ) -> Result<objport_core::UploadedPart, objport_core::StorageError> {
            let _ = request;
            Err(objport_core::StorageError::Unsupported {
                message: "test".into(),
            })
        }
        async fn list_parts(
            &self,
            request: objport_core::ListPartsRequest<'_>,
        ) -> Result<objport_core::ListPartsPage, objport_core::StorageError> {
            let _ = request;
            Err(objport_core::StorageError::Unsupported {
                message: "test".into(),
            })
        }
        async fn complete_multipart(
            &self,
            request: objport_core::CompleteRequest<'_>,
        ) -> Result<objport_core::CompletedMultipart, objport_core::StorageError> {
            let _ = request;
            Err(objport_core::StorageError::Unsupported {
                message: "test".into(),
            })
        }
        async fn abort_multipart(
            &self,
            request: objport_core::AbortRequest<'_>,
        ) -> Result<(), objport_core::StorageError> {
            let _ = request;
            Ok(())
        }
        async fn head_object(
            &self,
            request: objport_core::HeadRequest<'_>,
        ) -> Result<objport_core::HeadObject, objport_core::StorageError> {
            let _ = request;
            Err(objport_core::StorageError::Unsupported {
                message: "test".into(),
            })
        }
        async fn copy_transition(
            &self,
            request: objport_core::TransitionRequest<'_>,
        ) -> Result<objport_core::TransitionResult, objport_core::StorageError> {
            let _ = request;
            Err(objport_core::StorageError::Unsupported {
                message: "test".into(),
            })
        }
    }

    #[async_trait]
    impl BrowseStorage for MemoryBrowse {
        async fn list_dir(
            &self,
            prefix: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<DirectoryPage, BrowseError> {
            let objects = self
                .keys
                .lock()
                .unwrap()
                .keys()
                .filter(|key| key.starts_with(prefix))
                .map(|key| ObjectEntry {
                    key: ObjectKey::new(key).unwrap(),
                    size: 0,
                    last_modified: None,
                    etag: Some("e".into()),
                    storage_class: StorageClass::Standard,
                    restore: None,
                })
                .collect();
            if let Some((started, resume)) = &self.scan_gate {
                started.send(()).await.unwrap();
                resume.recv().await.unwrap();
            }
            Ok(DirectoryPage {
                objects,
                ..DirectoryPage::default()
            })
        }
        async fn get_range(
            &self,
            _: &ObjectKey,
            _: u64,
            _: &str,
        ) -> Result<DownloadResponse, BrowseError> {
            Err(BrowseError::unsupported("test"))
        }
        async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
            Ok(ObjectDetails {
                key: key.clone(),
                size: 0,
                etag: Some("e".into()),
                version_id: None,
                storage_class: StorageClass::Standard,
                crc64_xz: None,
                sha256: None,
                last_modified: None,
                metadata: BTreeMap::new(),
                restore: None,
            })
        }
        async fn create_folder(&self, _: &str) -> Result<(), BrowseError> {
            Ok(())
        }
        async fn delete_object(&self, key: &ObjectKey) -> Result<(), BrowseError> {
            self.keys.lock().unwrap().remove(key.as_str());
            Ok(())
        }
        async fn delete_quiet(&self, keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError> {
            let mut result = DeleteBatchResult::default();
            for key in keys {
                if self.keys.lock().unwrap().remove(key.as_str()).is_some() {
                    result.confirmed.push(key.clone());
                } else {
                    result.failed.push(DeleteFailure {
                        key: key.clone(),
                        error: BrowseError::not_found("missing"),
                    });
                }
            }
            Ok(result)
        }
        async fn restore(
            &self,
            _: &ObjectKey,
            _: u32,
            _: RestorePriority,
        ) -> Result<RestoreOutcome, BrowseError> {
            Err(BrowseError::unsupported("test"))
        }
        async fn list_fragments(
            &self,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<FragmentPage, BrowseError> {
            Ok(FragmentPage::default())
        }
        async fn abort_fragment(&self, _: &ObjectKey, _: &str) -> Result<(), BrowseError> {
            Ok(())
        }
    }

    #[test]
    fn recursive_delete_confirms_scanned_keys_after_tab_switch() {
        let (started_tx, started_rx) = async_channel::bounded(1);
        let (resume_tx, resume_rx) = async_channel::bounded(1);
        let mut a = MemoryBrowse::new("a", "region-1");
        a.scan_gate = Some((started_tx, resume_rx));
        let a = Arc::new(a);
        let b = MemoryBrowse::new("b", "region-2");
        a.insert(" album/original.bin");
        a.insert("album/original.bin");
        b.insert(" album/original.bin");
        let connection = crate::browser_state::ConnectionId::new("c");
        let bucket_a = BucketId::new(connection.clone(), "a", "region-1");
        let bucket_b = BucketId::new(connection.clone(), "b", "region-2");
        let mut browser = BrowserState::new();
        browser.add_connection(connection.clone(), "test");
        browser.add_saved_bucket(&connection, "a", "region-1");
        browser.add_saved_bucket(&connection, "b", "region-2");
        let list = browser
            .open_folder(FolderId::root(bucket_a.clone()))
            .list
            .unwrap();
        assert!(browser.apply_list_page(
            &list,
            Ok(DirectoryPage {
                prefixes: vec![" album/".into(), "album/".into(), "//malformed/".into()],
                ..Default::default()
            })
        ));
        assert_eq!(browser.rows().len(), 2);
        assert!(browser.select_row(&RowId::Folder(" album/".into()), super::SelectMode::Replace));
        let rows = browser.selected_rows();

        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let scan = tokio::spawn({
                    let a = a.clone();
                    async move { freeze_keys(a.as_ref(), rows).await }
                });
                started_rx.recv().await.unwrap();
                let _ = browser.open_folder(FolderId::root(bucket_b.clone()));
                a.insert(" album/arrived-later.bin");
                resume_tx.send(()).await.unwrap();
                let keys = scan.await.unwrap().unwrap();
                assert_eq!(browser.active_folder().unwrap().bucket(), &bucket_b);
                let frozen = FrozenTarget::new(bucket_a, a.clone(), keys, 0);
                let report = frozen.delete().await.unwrap();
                assert_eq!(
                    report.confirmed,
                    vec![ObjectKey::new(" album/original.bin").unwrap()]
                );
                assert!(!a.keys.lock().unwrap().contains_key(" album/original.bin"));
                assert!(a.keys.lock().unwrap().contains_key("album/original.bin"));
                assert!(a
                    .keys
                    .lock()
                    .unwrap()
                    .contains_key(" album/arrived-later.bin"));
                assert!(b.keys.lock().unwrap().contains_key(" album/original.bin"));
            });
    }
}

#[cfg(test)]
mod skip_review_tests {
    use super::{SkipReviewList, SkipReviewRow, UploadBatchSkips};
    use crate::jobs::{JobId, RemoteExistingDetails};

    fn row(job: u64, key: &str, last_modified: Option<&str>) -> SkipReviewRow {
        SkipReviewRow {
            slot: 0,
            job: JobId(job),
            key: key.to_owned(),
            local_path: Some(format!("/tmp/{key}")),
            local_size: 42,
            remote: RemoteExistingDetails {
                size: Some(7),
                storage_class: Some(objport_core::StorageClass::Standard),
                last_modified: last_modified.map(str::to_owned),
            },
        }
    }

    #[test]
    fn skip_review_confirms_one_row_and_readds_on_reupload() {
        let mut list = SkipReviewList::default();
        assert!(list.is_empty());

        list.push(row(1, "photos/a.raw", Some("2024-01-01T00:00:00Z")));
        list.push(row(2, "photos/b.raw", None));
        // A repeated event for the same (slot, job) never duplicates the row.
        list.push(row(1, "photos/a.raw", Some("2024-01-01T00:00:00Z")));
        assert_eq!(list.len(), 2);

        // Per-item confirmation dismisses exactly one entry.
        assert!(list.confirm(0, JobId(1)));
        assert_eq!(list.len(), 1);
        assert_eq!(list.rows()[0].key, "photos/b.raw");
        assert_eq!(
            list.rows()[0].remote.last_modified,
            None,
            "an unknown remote field is kept unknown instead of guessed"
        );
        assert!(!list.confirm(0, JobId(1)), "a dismissed entry is gone");

        // Nothing is persisted: a re-upload may add the same key again.
        list.push(row(3, "photos/a.raw", None));
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn confirm_selected_leaves_unselected_and_newly_delivered_rows() {
        let mut list = SkipReviewList::default();
        list.push(row(1, "photos/a.raw", None));
        list.push(row(2, "photos/b.raw", None));
        list.set_selected((0, JobId(2)), true);
        list.confirm_selected();
        assert_eq!(list.rows()[0].job, JobId(1));
        assert_eq!(list.len(), 1);
        assert!(!list.has_selection());

        list.select_all();
        list.push(row(3, "photos/new.raw", None));
        list.confirm_selected();
        assert_eq!(list.len(), 1);
        assert_eq!(list.rows()[0].job, JobId(3));
        assert!(!list.has_selection());
    }

    #[test]
    fn all_skipped_batch_counts_by_submitted_job_id_not_pending_review() {
        let mut first = UploadBatchSkips::new(0, &[JobId(1), JobId(2)]);
        let mut second = UploadBatchSkips::new(1, &[JobId(1), JobId(2)]);
        let mut list = SkipReviewList::default();
        for job in [JobId(1), JobId(2), JobId(2)] {
            first.record_skip(0, job);
            second.record_skip(0, job);
            list.push(row(job.0, "a.raw", None));
        }
        second.record_skip(1, JobId(100));
        list.select_all();
        list.confirm_selected();
        assert!(list.is_empty());
        assert_eq!((first.skipped, first.total), (2, 2));
        assert_eq!((second.skipped, second.total), (0, 2));
    }
}

#[cfg(test)]
mod joined_read_tests {
    use objport_core::browser::{BrowseErrorKind, DirectoryPage};

    use super::joined_read;
    use crate::browser_state::{BrowserState, BucketId, ConnectionId, FolderId};

    /// A listing task that panicked used to be dropped without a result, so
    /// its folder stayed on "Loading objects…" forever.
    #[test]
    fn a_panicked_listing_ends_loading_with_an_error() {
        let connection = ConnectionId::new("c");
        let mut browser = BrowserState::new();
        browser.add_connection(connection.clone(), "test");
        browser
            .add_saved_bucket(&connection, "photos", "cn-shanghai")
            .expect("saved bucket");
        let root = FolderId::root(BucketId::new(connection, "photos", "cn-shanghai"));
        let job = browser
            .open_folder(root.clone())
            .list
            .expect("root listing");
        assert!(browser.folder_loading(&root));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let task = runtime.spawn(async {
            if true {
                panic!("listing parser bug");
            }
            Ok::<DirectoryPage, objport_core::browser::BrowseError>(DirectoryPage::default())
        });
        let joined = runtime.block_on(task);
        assert!(joined.is_err());
        let result = joined_read(joined);
        assert_eq!(
            result.as_ref().map_err(|error| error.kind.clone()).err(),
            Some(BrowseErrorKind::Permanent)
        );

        assert!(browser.apply_list_page(&job, result));
        assert!(!browser.folder_loading(&root));
        assert_eq!(
            browser
                .folder_error(&root)
                .map(|failure| failure.kind.clone()),
            Some(BrowseErrorKind::Permanent)
        );
    }
}
