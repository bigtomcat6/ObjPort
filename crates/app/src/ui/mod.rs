// SPDX-License-Identifier: Apache-2.0
//! GPUI presentation layer.
//!
//! The view is intentionally thin: it renders [`crate::model::AppModel`] state
//! and forwards user intent. All non-GPUI behavior lives in the model so it can
//! be tested in CI without a window server or a Metal toolchain.

use std::path::PathBuf;

use gpui::{
    actions, div, prelude::*, px, size, App, AppContext, Application, AsyncApp, Bounds, Context,
    Entity, FocusHandle, Focusable, KeyBinding, ParentElement, PathPromptOptions, Styled,
    Subscription, Task, WeakEntity, Window, WindowBounds, WindowOptions,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::progress::Progress;
use gpui_component::{v_flex, ActiveTheme, Disableable, Root, Selectable, StyledExt};

use crate::bridge::{
    BridgeCommand, BridgeEvent, DescribedBridge, ListRequest, TransferBridge, UnavailableBridge,
};
use crate::credentials::{CredentialStore, SecretString};
use crate::model::{
    build_settings_form, run_scan, AppModel, ScanPhase, Screen, SettingsFieldError,
    SettingsFormInput, StatusMessage,
};
use crate::scan::{ScanError, ScanOutcome, ScanProgress};
use crate::settings::{default_settings_path, FileSettingsStore};

const WINDOW_TITLE: &str = "ObjPort";

actions!(objport, [Quit, ChooseFolder, SaveSettings]);

pub fn launch() {
    let bridge: Box<dyn TransferBridge> = match crate::engine_bridge::EngineBridge::start(
        crate::engine_bridge::EngineBridgeOptions::production(),
    ) {
        Ok(bridge) => Box::new(bridge),
        Err(error) => Box::new(DescribedBridge::new(UnavailableBridge::start_unavailable(
            format!("The local engine bridge could not start: {error}"),
        ))),
    };
    launch_with(bridge, platform_credential_store(), default_settings_path());
}

/// Launch the front end with an integrator-supplied bridge, credential store
/// and settings path. This is the integration entry point; `launch()` uses the
/// disconnected placeholder bridge.
pub fn launch_with(
    bridge: Box<dyn TransferBridge>,
    credentials: std::sync::Arc<dyn CredentialStore>,
    settings_path: PathBuf,
) {
    Application::new().run(move |cx: &mut App| {
        gpui_component::init(cx);
        gpui_component::set_locale("en");
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-o", ChooseFolder, None),
            KeyBinding::new("cmd-s", SaveSettings, None),
        ]);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.set_menus(vec![
            gpui::Menu {
                name: "ObjPort".into(),
                items: vec![
                    gpui::MenuItem::os_submenu("Services", gpui::SystemMenuType::Services),
                    gpui::MenuItem::separator(),
                    gpui::MenuItem::action("Quit ObjPort", Quit),
                ],
            },
            gpui::Menu {
                name: "File".into(),
                items: vec![
                    gpui::MenuItem::action("Choose Folder...", ChooseFolder),
                    gpui::MenuItem::separator(),
                    gpui::MenuItem::action("Save Settings", SaveSettings),
                ],
            },
        ]);
        let bounds = Bounds::centered(None, size(px(1080.0), px(760.0)), cx);
        let mut bridge = Some(bridge);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(WINDOW_TITLE.into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(880.0), px(620.0))),
                app_id: Some("com.objport.app".to_owned()),
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title(WINDOW_TITLE);
                let bridge = bridge
                    .take()
                    .expect("bridge moved into the window exactly once");
                let view =
                    cx.new(|cx| ObjPortApp::new(window, cx, bridge, credentials, settings_path));
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .expect("failed to open the ObjPort window");
        cx.activate(true);
    });
}

enum ScanUpdate {
    Progress(ScanProgress),
    Done(Result<ScanOutcome, ScanError>),
}

struct FormInputs {
    region: Entity<InputState>,
    bucket: Entity<InputState>,
    prefix: Entity<InputState>,
    access_key_id: Entity<InputState>,
    secret: Entity<InputState>,
    extensions: Entity<InputState>,
    concurrency: Entity<InputState>,
    part_size: Entity<InputState>,
    exclusive_prefix: Entity<InputState>,
}

pub struct ObjPortApp {
    model: AppModel,
    bridge: Box<dyn TransferBridge>,
    form: FormInputs,
    focus_handle: FocusHandle,
    settings_errors: Vec<SettingsFieldError>,
    scan_task: Option<Task<()>>,
    event_task: Option<Task<()>>,
    folder_label: String,
    scope_subscriptions: Vec<Subscription>,
}

impl Focusable for ObjPortApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ObjPortApp {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        bridge: Box<dyn TransferBridge>,
        credentials: std::sync::Arc<dyn CredentialStore>,
        settings_path: PathBuf,
    ) -> Self {
        let model = AppModel::new(Box::new(FileSettingsStore::new(settings_path)), credentials);
        let settings = model.settings.clone();
        let form = FormInputs {
            region: input(window, cx, "Region", &settings.region, false),
            bucket: input(window, cx, "Bucket", &settings.bucket, false),
            prefix: input(window, cx, "Prefix", &settings.prefix, false),
            access_key_id: input(window, cx, "Access key ID", &settings.access_key_id, false),
            secret: input(window, cx, "Secret access key", "", true),
            extensions: input(window, cx, "Extensions", &settings.extensions_text(), false),
            concurrency: input(
                window,
                cx,
                "Concurrency",
                &settings.concurrency.to_string(),
                false,
            ),
            part_size: input(
                window,
                cx,
                "Part size (MiB)",
                &settings.part_size_mib_text(),
                false,
            ),
            exclusive_prefix: input(
                window,
                cx,
                "Externally enforced exclusive prefix",
                &settings.exclusive_prefix,
                false,
            ),
        };
        let focus_handle = cx.focus_handle();
        let mut this = Self {
            model,
            bridge,
            form,
            focus_handle,
            settings_errors: Vec::new(),
            scan_task: None,
            event_task: None,
            folder_label: String::new(),
            scope_subscriptions: Vec::new(),
        };
        for field in [
            &this.form.region,
            &this.form.bucket,
            &this.form.prefix,
            &this.form.exclusive_prefix,
            &this.form.access_key_id,
        ] {
            this.scope_subscriptions.push(cx.subscribe(
                field,
                |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.model.scope_form_edited(this.bridge.as_ref());
                        cx.notify();
                    }
                },
            ));
        }
        this.model
            .sync_bridge_info(this.bridge.capabilities(), this.bridge.backend_label());
        this.start_event_pump(cx);
        window.focus(&this.focus_handle);
        this
    }

    fn start_event_pump(&mut self, cx: &mut Context<Self>) {
        let receiver = self.bridge.events();
        let replay = self.bridge.recent_events();
        if !replay.is_empty() {
            self.model.apply_bridge_event(BridgeEvent::Message {
                level: crate::bridge::MessageLevel::Info,
                text: format!(
                    "Restored {} recent bridge event(s) after reconnect.",
                    replay.len()
                ),
            });
        }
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
        self.model.apply_bridge_event(event);
    }

    fn clear_secret(&mut self, cx: &mut Context<Self>) {
        let store = self.model.credential_handle();
        let request = match self.model.begin_credential_write(self.bridge.as_ref()) {
            Ok(request) => request,
            Err(problem) => {
                self.model.status = Some(StatusMessage::warning(problem));
                cx.notify();
                return;
            }
        };
        let access_key_id = request.access_key_id.clone();
        let task = cx.background_spawn(async move { store.delete(&access_key_id) });
        cx.spawn(async move |weak: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if !this.model.finish_credential_write(&request) {
                    return;
                }
                match result {
                    Ok(existed) => {
                        this.model.set_secret_present(false);
                        this.model.status = Some(StatusMessage::info(if existed {
                            "Secret removed from the credential store.".to_owned()
                        } else {
                            "No saved secret was found.".to_owned()
                        }));
                    }
                    Err(error) => {
                        this.model.status = Some(StatusMessage::error(format!(
                            "Could not remove the saved secret: {error}."
                        )));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_folder(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose the RAW folder to archive".into()),
        });
        cx.spawn(async move |weak: WeakEntity<Self>, cx: &mut AsyncApp| {
            let Ok(answer) = receiver.await else {
                return;
            };
            let Ok(Some(paths)) = answer else {
                return;
            };
            if let Some(path) = paths.into_iter().next() {
                let _ = weak.update(cx, |this, cx| {
                    this.folder_label = path.display().to_string();
                    this.model.set_folder(path);
                    this.start_scan(cx);
                });
            }
        })
        .detach();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        let request = match self.model.begin_scan() {
            Ok(request) => request,
            Err(problems) => {
                self.model.status = Some(StatusMessage::error(problems.join(" ")));
                return;
            }
        };
        self.model.revoke_transfer_view(self.bridge.as_ref());
        self.model.begin_scan_ui();
        self.model.screen = Screen::Library;
        let (updates_tx, updates_rx) = async_channel::unbounded();
        let scan = cx.background_spawn(async move {
            let result = run_scan(&request, |progress| {
                let _ = updates_tx.try_send(ScanUpdate::Progress(progress));
            });
            let _ = updates_tx.try_send(ScanUpdate::Done(result));
        });
        let task = cx.spawn(async move |weak: WeakEntity<Self>, cx: &mut AsyncApp| {
            while let Ok(update) = updates_rx.recv().await {
                match update {
                    ScanUpdate::Progress(progress) => {
                        let _ = weak.update(cx, |this, cx| {
                            this.model.update_scan_progress(progress);
                            cx.notify();
                        });
                    }
                    ScanUpdate::Done(result) => {
                        let _ = weak.update(cx, |this, cx| {
                            match result {
                                Ok(outcome) => {
                                    let files = outcome.files.len();
                                    let bytes = outcome.total_bytes();
                                    this.model.finish_scan(outcome);
                                    this.model.status = Some(StatusMessage::info(format!(
                                        "Scan complete: {files} file(s), {}.",
                                        crate::estimate::format_bytes(bytes)
                                    )));
                                    this.model.screen = Screen::Library;
                                }
                                Err(error) => {
                                    this.model.fail_scan(&error);
                                    this.model.status =
                                        Some(StatusMessage::error(error.to_string()));
                                }
                            }
                            cx.notify();
                        });
                        break;
                    }
                }
            }
            let _ = scan.await;
        });
        self.scan_task = Some(task);
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let region = self.form.region.read(cx).value().to_string();
        let bucket = self.form.bucket.read(cx).value().to_string();
        let prefix = self.form.prefix.read(cx).value().to_string();
        let access_key_id = self.form.access_key_id.read(cx).value().to_string();
        let extensions = self.form.extensions.read(cx).value().to_string();
        let concurrency = self.form.concurrency.read(cx).value().to_string();
        let part_size = self.form.part_size.read(cx).value().to_string();
        let exclusive_prefix = self.form.exclusive_prefix.read(cx).value().to_string();
        let secret = zeroize::Zeroizing::new(self.form.secret.read(cx).value().to_string());
        let auto_archive = self.model.settings.auto_archive_after_verify;
        let exclusive_prefix_enforced = self.model.archive_affirmed;
        let transfer_acceleration = self.model.settings.transfer_acceleration;
        let input = SettingsFormInput {
            region,
            bucket,
            prefix,
            access_key_id,
            extensions,
            concurrency,
            part_size_mib: part_size,
            transfer_acceleration,
            auto_archive,
            exclusive_prefix,
            exclusive_prefix_enforced,
        };
        let candidate = match build_settings_form(&self.model.settings, &input) {
            Ok(candidate) => candidate,
            Err(errors) => {
                self.settings_errors = errors;
                self.model.status = Some(StatusMessage::error(
                    "Settings were not saved. Fix the highlighted fields.",
                ));
                cx.notify();
                return;
            }
        };
        self.settings_errors.clear();
        self.model.status = None;

        if self
            .model
            .apply_nonsecret_settings(candidate, self.bridge.as_ref())
            .is_ok()
            && self.model.status.is_none()
        {
            self.model.status = Some(StatusMessage::info(
                "Non-secret settings saved locally. The secret was not written to settings.",
            ));
        }

        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            let request = match self.model.begin_credential_write(self.bridge.as_ref()) {
                Ok(request) => request,
                Err(problem) => {
                    self.model.status = Some(StatusMessage::warning(problem));
                    cx.notify();
                    return;
                }
            };
            let secret_value = SecretString::new(trimmed);
            self.form
                .secret
                .update(cx, |state, cx| state.set_value("", window, cx));
            let store = self.model.credential_handle();
            let access_key_id = request.access_key_id.clone();
            let task =
                cx.background_spawn(async move { store.save(&access_key_id, &secret_value) });
            cx.spawn(async move |weak: WeakEntity<Self>, cx: &mut AsyncApp| {
                let result = task.await;
                let _ = weak.update(cx, |this, cx| {
                    if !this.model.finish_credential_write(&request) { return; }
                    match result {
                        Ok(()) => {
                            this.model.set_secret_present(true);
                            this.model.set_secret_bound(&request.access_key_id);
                            this.model.status = Some(StatusMessage::info(
                                "Secret saved to the macOS Keychain and bound to the current access key ID. It is never written to settings or logs.",
                            ));
                        }
                        Err(error) => {
                            // Binding is part of saving: if it fails, the
                            // secret must not remain usable with an unknown
                            // identity.
                            this.model.set_secret_present(false);
                            this.model.status = Some(StatusMessage::error(format!(
                                "Could not save and bind the secret in the macOS Keychain: {error}. Save it again; the previous secret, if any, is not used."
                            )));
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn request_transfer(&mut self, history: bool, cx: &mut Context<Self>) {
        self.model.screen = Screen::Upload;
        if !self.model.batch.capabilities.remote_transfer {
            self.model.status = Some(StatusMessage::error(
                "The transfer backend is not connected in this build.",
            ));
            cx.notify();
            return;
        }
        let store = self.model.credential_handle();
        let request = match self.model.credential_request() {
            Ok(request) => request,
            Err(problem) => {
                self.model.status = Some(StatusMessage::warning(problem));
                cx.notify();
                return;
            }
        };
        let access_key_id = request.access_key_id.clone();
        let task = cx.background_spawn(async move {
            AppModel::load_bound_credentials(store.as_ref(), &access_key_id)
        });
        cx.spawn(async move |weak: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(credentials) = this.model.accept_credentials(&request, result) {
                    if history {
                        if let Err(error) = this
                            .model
                            .connect_history(this.bridge.as_ref(), credentials)
                        {
                            this.model.status = Some(StatusMessage::error(error.user_message()));
                        }
                    } else {
                        match this.model.prepare_upload_request(credentials, false) {
                            Ok(request) => {
                                if let Err(error) = this
                                    .bridge
                                    .send(BridgeCommand::UploadStart(Box::new(request)))
                                {
                                    this.model.status =
                                        Some(StatusMessage::error(error.user_message()));
                                }
                            }
                            Err(problems) => {
                                this.model.status = Some(StatusMessage::error(problems.join(" ")));
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_listing(&mut self, append: bool, cx: &mut Context<Self>) {
        if let Err(problems) = self.model.prepare_list_ready() {
            self.model.browse.loading = false;
            self.model.browse.error = Some(problems.join(" "));
            self.model.status = Some(StatusMessage::error(problems.join(" ")));
            cx.notify();
            return;
        }
        self.model.browse.loading = true;
        self.model.browse.error = None;
        let continuation_token = if append {
            self.model.browse.next_continuation_token.clone()
        } else {
            None
        };
        if append && continuation_token.is_none() {
            self.model.browse.loading = false;
            self.model.browse.error = Some("There is no next page to load.".to_owned());
            cx.notify();
            return;
        }
        let store = self.model.credential_handle();
        let request = match self.model.credential_request() {
            Ok(request) => request,
            Err(problem) => {
                self.model.browse.loading = false;
                self.model.status = Some(StatusMessage::warning(problem));
                cx.notify();
                return;
            }
        };
        let access_key_id = request.access_key_id.clone();
        let task = cx.background_spawn(async move {
            AppModel::load_bound_credentials(store.as_ref(), &access_key_id)
        });
        cx.spawn(async move |weak: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if this.model.credential_request_current(&request) {
                    if let Some(credentials) = this.model.accept_credentials(&request, result) {
                        if let Err(error) =
                            this.bridge.send(BridgeCommand::ListRefresh(ListRequest {
                                settings: this.model.settings.clone(),
                                credentials,
                                continuation_token: continuation_token.clone(),
                                max_keys: 500,
                            }))
                        {
                            this.model.browse.loading = false;
                            this.model.browse.error = Some(error.user_message());
                        }
                    } else {
                        this.model.browse.loading = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn input(
    window: &mut Window,
    cx: &mut Context<ObjPortApp>,
    placeholder: &'static str,
    value: &str,
    masked: bool,
) -> Entity<InputState> {
    let value = value.to_owned();
    cx.new(move |cx| {
        let state = InputState::new(window, cx).placeholder(placeholder);
        let state = state.default_value(value);
        if masked {
            state.masked(true)
        } else {
            state
        }
    })
}

#[cfg(target_os = "macos")]
fn platform_credential_store() -> std::sync::Arc<dyn CredentialStore> {
    std::sync::Arc::new(crate::credentials::macos::KeychainCredentialStore::new())
}

#[cfg(not(target_os = "macos"))]
fn platform_credential_store() -> std::sync::Arc<dyn CredentialStore> {
    std::sync::Arc::new(crate::credentials::UnsupportedCredentialStore)
}

impl Drop for ObjPortApp {
    fn drop(&mut self) {
        self.bridge.shutdown();
    }
}

impl Render for ObjPortApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .id("objport-root")
            .key_context("ObjPort")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ChooseFolder, _, cx| this.choose_folder(cx)))
            .on_action(
                cx.listener(|this, _: &SaveSettings, window, cx| this.save_settings(window, cx)),
            )
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_header(cx))
            .child(
                div()
                    .id("main-scroll")
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_6()
                    .child(match self.model.screen {
                        Screen::Setup => self.render_setup(cx).into_any_element(),
                        Screen::Library => self.render_library(cx).into_any_element(),
                        Screen::Upload => self.render_upload(cx).into_any_element(),
                        Screen::Browse => self.render_browse(cx).into_any_element(),
                        Screen::Settings => self.render_settings(cx).into_any_element(),
                    }),
            )
            .child(self.render_status_bar(cx))
    }
}

impl ObjPortApp {
    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_6()
            .py_3()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(div().text_lg().font_semibold().child("ObjPort").mr_4())
            .children(Screen::ALL.into_iter().map(|screen| {
                Button::new(("nav", screen as usize))
                    .label(screen.title())
                    .ghost()
                    .selected(screen == self.model.screen)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.model.select_screen(screen);
                        cx.notify();
                    }))
            }))
    }

    fn render_status_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let message = self
            .model
            .status
            .as_ref()
            .map(|status| status.text.clone())
            .unwrap_or_else(|| {
                if self.model.batch.capabilities.remote_transfer {
                    format!(
                        "{} | {} | settings and estimates are local.",
                        self.model.batch.connection.label(),
                        self.model.batch.backend_label
                    )
                } else {
                    "Ready. No transfer backend is connected in this build; scans and estimates are local."
                        .to_owned()
                }
            });
        div()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(message)
    }

    fn render_setup(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .gap_4()
            .max_w(px(760.))
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_2xl().font_semibold().child("Set up your archive"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(
                                "Choose a folder, review the paper estimate, and confirm the bucket. \
                                 Upload starts in Standard storage. Archive is a separate, explicit step.",
                            ),
                    ),
            )
            .child(self.render_folder_card(cx))
            .child(
                v_flex()
                    .gap_2()
                    .child(div().font_semibold().child("Still missing"))
                    .children(self.model.incomplete_settings().into_iter().map(|item| {
                        div()
                            .text_sm()
                            .text_color(theme.warning)
                            .child(format!("- {item}"))
                    }))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(
                                "Editing values happens on the Settings page. Settings are stored \
                                 without the secret; the secret goes to the macOS Keychain.",
                            ),
                    ),
            )
            .child(
                Button::new("open-settings")
                    .primary()
                    .label("Open Settings")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.screen = Screen::Settings;
                        cx.notify();
                    })),
            )
    }

    fn render_folder_card(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let label = if self.folder_label.is_empty() {
            match &self.model.library.folder {
                Some(path) => path.display().to_string(),
                None => "No folder selected".to_owned(),
            }
        } else {
            self.folder_label.clone()
        };
        div()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .v_flex()
            .gap_2()
            .child(div().font_semibold().child("Source folder"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("pick-folder")
                            .label("Choose Folder...")
                            .on_click(cx.listener(|this, _, _, cx| this.choose_folder(cx))),
                    )
                    .child(
                        Button::new("rescan")
                            .label("Rescan")
                            .disabled(!self.model.library.rescan_available())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(folder) = this.model.library.folder.clone() {
                                    this.folder_label = folder.display().to_string();
                                    this.start_scan(cx);
                                }
                            })),
                    ),
            )
    }

    fn render_library(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let files = self.model.library.files();
        let estimate = self.model.estimate();
        v_flex()
            .gap_4()
            .child(
                div()
                    .flex()
                    .gap_3()
                    .flex_wrap()
                    .child(stat_card(
                        cx,
                        "Files",
                        &crate::estimate::format_count(estimate.object_count),
                    ))
                    .child(stat_card(
                        cx,
                        "Total size",
                        &crate::estimate::format_bytes(estimate.total_bytes),
                    ))
                    .child(stat_card(
                        cx,
                        "Single PUT",
                        &crate::estimate::format_count(estimate.counts.single_put_objects),
                    ))
                    .child(stat_card(
                        cx,
                        "Multipart",
                        &crate::estimate::format_count(estimate.counts.multipart_objects),
                    )),
            )
            .child(
                div()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .v_flex()
                    .gap_2()
                    .child(div().font_semibold().child("Paper estimate"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(estimate.label()),
                    )
                    .child(kv("PUT requests counted", &crate::estimate::format_count(estimate.total_puts())))
                    .child(kv(
                        "Standard upload fee",
                        &crate::estimate::format_cny(estimate.standard_upload_cny),
                    ))
                    .child(kv(
                        "Archive-eligible objects",
                        &crate::estimate::format_count(estimate.eligible_archive_objects),
                    ))
                    .child(kv(
                        "Oversized, stay in Standard",
                        &crate::estimate::format_count(estimate.oversized_archive_objects),
                    ))
                    .child(kv(
                        "Manual archive copy (CopyObject, source Standard)",
                        &crate::estimate::format_cny(estimate.manual_archive_copy_cny),
                    ))
                    .child(kv(
                        "Scan skipped / read errors",
                        &format!(
                            "{} / {}",
                            self.model.library.scan.as_ref().map(|scan| scan.skipped_nonmatching + scan.skipped_non_file).unwrap_or(0),
                            self.model.library.scan.as_ref().map(|scan| scan.read_errors).unwrap_or(0)
                        ),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Archive figures assume every listed object uploads and verifies. Actual archive uses only verified objects.")
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "Direct DeepColdArchive comparison (not the project path): {}. \
                                 Live prices: {}",
                                crate::estimate::format_cny(estimate.direct_deep_cold_archive_cny),
                                estimate.source_url
                            )),
                    ),
            )
            .child(if files.is_empty() {
                div()
                    .p_6()
                    .rounded_lg()
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(match self.model.library.scan_phase() {
                        ScanPhase::Running => {
                            let progress = self.model.library.progress;
                            format!(
                                "Scanning the folder... {} file(s), {}.",
                                crate::estimate::format_count(progress.files),
                                crate::estimate::format_bytes(progress.bytes)
                            )
                        }
                        ScanPhase::Failed => format!(
                            "Scan failed: {}",
                            self.model.library.error.as_deref().unwrap_or("unknown error")
                        ),
                        _ => "No matching files yet. Choose a folder and rescan.".to_owned(),
                    })
                    .into_any_element()
            } else {
                v_flex()
                    .gap_1()
                    .children(files.iter().take(200).map(|file| {
                        let decision = self.model.archive_decision(file);
                        let status = self
                            .model
                            .batch
                            .items
                            .get(&crate::bridge::ItemId::new(file.key.clone()))
                            .map(|status| status.phase.label())
                            .unwrap_or("Not started");
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .py_1()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .truncate()
                                    .child(file.relative_path.clone()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(crate::estimate::format_bytes(file.size_bytes)),
                            )
                            .child(div().text_sm().child(status))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(decision.label()),
                            )
                    }))
                    .when(files.len() > 200, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "Showing the first 200 of {} files. The scan summary and estimate include all of them.",
                                    files.len()
                                )),
                        )
                    })
                    .into_any_element()
            })
    }

    fn render_upload(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let batch = &self.model.batch;
        v_flex()
            .gap_4()
            .child(
                div()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(if batch.capabilities.remote_transfer {
                        theme.border
                    } else {
                        theme.warning
                    })
                    .bg(theme.background)
                    .v_flex()
                    .gap_2()
                    .child(
                        div()
                            .font_semibold()
                            .text_color(if batch.capabilities.remote_transfer {
                                theme.foreground
                            } else {
                                theme.warning
                            })
                            .child(if batch.capabilities.remote_transfer {
                                "Transfer bridge ready"
                            } else {
                                "Transfer backend not connected"
                            }),
                    )
                    .child(div().text_sm().text_color(theme.muted_foreground).child(
                        if batch.capabilities.remote_transfer {
                            "The connected bridge owns upload, verification and archive events. \
                                 Progress and success come only from its event stream."
                        } else {
                            "This build contains the app-owned bridge contract only. The \
                                 integrator has not connected objport-core or an OSS adapter, so \
                                 starting an upload cannot send files and no success is simulated."
                        },
                    ))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!("Backend: {}", batch.backend_label)),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("start-upload")
                                    .primary()
                                    .label("Start upload")
                                    .disabled(
                                        self.model.library.files().is_empty()
                                            || !batch.capabilities.remote_transfer,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_transfer(false, cx)
                                    })),
                            )
                            .child(
                                Button::new("connect-history")
                                    .label("Connect and load uncertain history")
                                    .disabled(!batch.capabilities.remote_transfer)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_transfer(true, cx)
                                    })),
                            )
                            .child(
                                Button::new("pause")
                                    .label("Pause")
                                    .disabled(
                                        batch.connection
                                            == crate::bridge::ConnectionMode::NotConnected,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.model.batch.paused = true;
                                        let _ =
                                            this.bridge.send(crate::bridge::BridgeCommand::Pause);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("resume")
                                    .label("Resume")
                                    .disabled(!batch.paused)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.model.batch.paused = false;
                                        let _ =
                                            this.bridge.send(crate::bridge::BridgeCommand::Resume);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("retry-all")
                                    .label("Retry failed")
                                    .disabled(batch.receipt.is_none() || batch.retryable() == 0)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let scope = this.model.current_scope();
                                        let _ = this.bridge.send(
                                            crate::bridge::BridgeCommand::RetryAllFailed { scope },
                                        );
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("reconcile-uncertain")
                                    .label("Reconcile uncertain (read-only HEAD)")
                                    .disabled(batch.reconcileable() == 0)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Err(error) =
                                            this.model.reconcile_visible(this.bridge.as_ref())
                                        {
                                            this.model.status =
                                                Some(StatusMessage::error(error.user_message()));
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w(px(260.))
                                    .child(Progress::new().value(batch.fraction())),
                            )
                            .child(div().text_sm().text_color(theme.muted_foreground).child(
                                format!(
                                    "{} / {} objects | {} of {}",
                                    batch.done_count(),
                                    batch.items.len(),
                                    crate::estimate::format_bytes(batch.bytes_done()),
                                    crate::estimate::format_bytes(batch.bytes_total()),
                                ),
                            )),
                    )
                    .child(if batch.items.is_empty() {
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("No transfer items yet. The bridge has not emitted item status.")
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1()
                            .children(batch.items.values().take(200).map(|status| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .py_1()
                                    .border_b_1()
                                    .border_color(theme.border)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .truncate()
                                            .child(status.id.as_str().to_owned()),
                                    )
                                    .child(div().text_sm().child(status.phase.label()))
                                    .child(
                                        div().text_xs().text_color(theme.muted_foreground).child(
                                            crate::estimate::format_bytes(status.bytes_done),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(status.phase.next_step()),
                                    )
                            }))
                            .into_any_element()
                    })
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        match &batch.receipt {
                            Some(receipt) => receipt.summary(),
                            None => "No batch has been accepted yet.".to_owned(),
                        },
                    ))
                    .child(
                        Button::new("archive-batch")
                            .label("Archive verified objects (manual batch)")
                            .disabled(
                                !self.model.batch.capabilities.remote_archive
                                    || self.model.manual_archive_count() == 0,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                let items = this.model.archive_candidates();
                                if items.is_empty() {
                                    this.model.status = Some(StatusMessage::warning(
                                        "No verified object is eligible for a manual archive copy.",
                                    ));
                                } else {
                                    let scope = this.model.current_scope();
                                    let _ = this.bridge.send(
                                        crate::bridge::BridgeCommand::ArchiveBatch { items, scope },
                                    );
                                }
                                cx.notify();
                            })),
                    )
                    .children(batch.conflicts().map(|conflict| {
                        let conflict_id = conflict.id.clone();
                        let button_id: gpui::ElementId =
                            gpui::SharedString::from(format!("skip-conflict-{}", conflict_id.0))
                                .into();
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.danger)
                            .text_sm()
                            .child(format!(
                                "Conflict | {} | {}",
                                conflict.id.as_str(),
                                conflict.message
                            ))
                            .child(
                                Button::new(button_id)
                                    .label("Skip this object")
                                    .danger()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let _ = this
                                            .bridge
                                            .send(BridgeCommand::SkipConflict(conflict_id.clone()));
                                        cx.notify();
                                    })),
                            )
                    }))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "Automatic archive after verification is opt-in and off by default. \
                                 Manual batch archive is a separate one-click action. Oversized \
                                 objects stay in Standard.",
                    )),
            )
    }

    fn render_browse(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .gap_3()
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("refresh-list")
                            .label("Refresh list")
                            .disabled(self.model.browse.loading)
                            .on_click(cx.listener(|this, _, _, cx| this.request_listing(false, cx))),
                    )
                    .child(
                        Button::new("load-more")
                            .label("Load more")
                            .disabled(
                                self.model.browse.loading
                                    || self.model.browse.next_continuation_token.is_none(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.request_listing(true, cx))),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Page size: 500 keys"),
                    ),
            )
            .child(if self.model.browse.loading {
                div()
                    .text_sm()
                    .child("Loading objects...")
                    .into_any_element()
            } else if let Some(error) = &self.model.browse.error {
                div()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.danger)
                    .text_sm()
                    .child(error.clone())
                    .into_any_element()
            } else if !self.model.browse.loaded_once {
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(if self.model.batch.capabilities.remote_listing {
                        "The object list is empty. Refresh to request a listing from the connected bridge."
                    } else {
                        "The object list is empty because no listing backend is connected. \
                         Nothing was requested from OSS."
                    })
                    .into_any_element()
            } else {
                v_flex()
                    .gap_1()
                    .children(self.model.browse.objects.iter().map(|object| {
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .py_1()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(div().flex_1().min_w_0().text_sm().truncate().child(object.key.clone()))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(crate::estimate::format_bytes(object.size_bytes)),
                            )
                            .child(div().text_sm().child(object.class.clone()))
                    }))
                    .into_any_element()
            })
    }

    fn render_settings(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let auto_archive = self.model.settings.auto_archive_after_verify;
        let acceleration = self.model.settings.transfer_acceleration;
        let error_for = |field: &str| -> Option<String> {
            self.settings_errors
                .iter()
                .find(|error| error.field() == field)
                .map(|error| error.message().to_owned())
        };
        v_flex()
            .gap_4()
            .max_w(px(760.))
            .child(div().text_2xl().font_semibold().child("Settings"))
            .child(div().text_sm().text_color(theme.muted_foreground).child(
                "All fields are non-secret except the secret access key, which is stored \
                         only in the macOS Keychain. Uploads go to Standard; archive copies run \
                         only when you explicitly assert an externally enforced exclusive prefix.",
            ))
            .child(field(cx, "Region", &self.form.region, error_for("region")))
            .child(field(cx, "Bucket", &self.form.bucket, error_for("bucket")))
            .child(field(cx, "Prefix", &self.form.prefix, error_for("prefix")))
            .child(field(
                cx,
                "Access key ID (not a secret)",
                &self.form.access_key_id,
                error_for("access_key_id"),
            ))
            .child(
                v_flex()
                    .gap_1()
                    .child(field(
                        cx,
                        "Secret access key (Keychain)",
                        &self.form.secret,
                        None,
                    ))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        if self.model.secret_saved {
                            "A secret is saved. Leave the field empty to keep it."
                        } else {
                            "No secret is saved yet."
                        },
                    ))
                    .child(
                        Button::new("clear-secret")
                            .label("Remove saved secret")
                            .disabled(!self.model.secret_saved)
                            .on_click(cx.listener(|this, _, _, cx| this.clear_secret(cx))),
                    ),
            )
            .child(field(
                cx,
                "Extensions (comma separated)",
                &self.form.extensions,
                error_for("extensions"),
            ))
            .child(field(
                cx,
                "Concurrency",
                &self.form.concurrency,
                error_for("concurrency"),
            ))
            .child(field(
                cx,
                "Part size (MiB)",
                &self.form.part_size,
                error_for("part_size"),
            ))
            .child(field(
                cx,
                "Externally enforced exclusive prefix (optional)",
                &self.form.exclusive_prefix,
                error_for("exclusive_prefix"),
            ))
            .child(
                Checkbox::new("exclusive-enforced")
                    .label(
                        "I assert an external control (bucket policy, IAM or equivalent) exclusively enforces this prefix for archive copies",
                    )
                    .checked(self.model.archive_affirmed)
                    .on_click(cx.listener(move |this, checked, _, cx| {
                        this.model.scope_form_edited(this.bridge.as_ref());
                        this.model.archive_affirmed = *checked;
                        cx.notify();
                    })),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(
                "Without this explicit assertion, uploads still run but archive conversions are never attempted. This app cannot verify an external policy.",
            ))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        Checkbox::new("auto-archive")
                            .label("Automatically archive after a verified upload (optional)")
                            .checked(auto_archive)
                            .on_click(cx.listener(move |this, checked, _, cx| {
                                this.model.settings.auto_archive_after_verify = *checked;
                                this.model.settings_dirty = true;
                                cx.notify();
                            })),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "Off by default. Manual batch archive remains available either way \
                                 and uses the same verified-object rules.",
                    )),
            )
            .child(
                Checkbox::new("transfer-acceleration")
                    .label("Transfer acceleration (fixed off in this build; separately billed when supported)")
                    .checked(acceleration)
                    .disabled(true),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("save-settings")
                            .primary()
                            .label("Save settings")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_settings(window, cx)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.warning)
                            .child(if self.model.settings_dirty {
                                "Unsaved changes"
                            } else {
                                ""
                            }),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Endpoint host: {} | transfer acceleration: {} | secret backend: {}",
                        self.model.settings.endpoint_host_preview(),
                        if self.model.settings.transfer_acceleration {
                            "on (separately billed)"
                        } else {
                            "off"
                        },
                        self.model.secret_backend
                    )),
            )
    }
}

fn field(
    cx: &Context<ObjPortApp>,
    label: &'static str,
    state: &Entity<InputState>,
    error: Option<String>,
) -> impl IntoElement {
    let theme = cx.theme().clone();
    v_flex()
        .gap_1()
        .child(div().text_sm().font_medium().child(label))
        .child(Input::new(state))
        .when_some(error, |this, message| {
            this.child(div().text_xs().text_color(theme.danger).child(message))
        })
}

fn stat_card(cx: &Context<ObjPortApp>, label: &'static str, value: &str) -> impl IntoElement {
    let theme = cx.theme().clone();
    div()
        .p_3()
        .min_w(px(150.))
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .v_flex()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(div().text_xl().font_semibold().child(value.to_owned()))
}

fn kv(label: &'static str, value: &str) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .gap_3()
        .text_sm()
        .child(div().text_color(gpui::black()).child(label))
        .child(div().font_medium().child(value.to_owned()))
}
