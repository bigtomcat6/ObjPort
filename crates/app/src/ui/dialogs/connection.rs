// SPDX-License-Identifier: Apache-2.0
//! Add/edit/delete one Alibaba Cloud OSS connection.
//!
//! The dialog owns only non-secret fields and a transient masked secret
//! input. It never reads or persists a credential; a successful
//! [`ConnectionTester`] probe is required before Save can succeed. The typed
//! outcome is delivered to the shell, which performs the actual
//! `ConnectionSettings` mutation (and Keychain work) on a worker thread.

use std::sync::Arc;

use async_channel::{Receiver, Sender};
use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, IntoElement, ParentElement, Render,
    Subscription, Task, Window,
};
use gpui_component::{
    button::Button,
    form::Field,
    input::{Input, InputEvent, InputState},
    radio::Radio,
    v_flex, Disableable, WindowExt as _,
};

use crate::connections::{
    BucketEntry, Connection, ConnectionDraft, ConnectionId, EndpointMode, DEFAULT_CONNECTION_REGION,
};
use crate::credentials::SecretString;
use crate::i18n::{tr, Locale};
use crate::ui::dialogs::common::{
    action_button, action_row, button_text, checkbox_line, choice_card, error_banner, form,
    input_field, note, present_dialog, secondary_button, section, success, summary_row, text_input,
    warning, DialogColors, WIDE_DIALOG_WIDTH,
};
use crate::ui::dialogs::state::{
    connection_for_test, connection_issue_key, connection_save_allowed, first_issue, manual_bucket,
    masked_access_key, secret_state, FieldValidation, ProbeFailureKind, ProbeState, SecretState,
};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// How the dialog was opened.
pub enum ConnectionDialogMode {
    Create,
    Edit {
        id: ConnectionId,
        connection: Connection,
    },
}

/// Everything the shell supplies when opening the connection dialog.
pub struct ConnectionDialogRequest {
    pub mode: ConnectionDialogMode,
    /// A secret is known to be saved for the connection's current access key.
    pub secret_saved: bool,
    pub tester: Arc<dyn ConnectionTester>,
}

/// The typed result of the connection dialog.
pub enum ConnectionDialogOutcome {
    /// `id == None` creates; `Some(id)` updates that stable connection.
    /// `secret` is `Some` only when the operator entered a new secret.
    Save {
        id: Option<ConnectionId>,
        draft: ConnectionDraft,
        secret: Option<SecretString>,
    },
    Delete {
        id: ConnectionId,
    },
    Cancelled,
}

/// A shell-implemented read-only connection probe. The dialog never constructs
/// a provider client itself.
pub trait ConnectionTester: Send + Sync + 'static {
    fn test_connection(&self, request: ConnectionTestRequest) -> Receiver<ConnectionProbeResult>;
}

pub struct ConnectionTestRequest {
    pub connection: Connection,
    /// `None` means "use the saved secret for this access key ID".
    pub secret: Option<SecretString>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionProbeResult {
    Usable {
        buckets: usize,
        truncated: bool,
    },
    RestrictedListAccess {
        request_id: Option<String>,
        ec: Option<String>,
        service_code: Option<String>,
        host_id: Option<String>,
    },
    Unusable(ConnectionProbeFailure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionProbeFailure {
    pub kind: ConnectionProbeFailureKind,
    pub request_id: Option<String>,
    pub ec: Option<String>,
    pub service_code: Option<String>,
    pub host_id: Option<String>,
    /// Structured wrong-region data; rendered from locale strings.
    pub region: Option<objport_core::browser::RegionMismatchDetails>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionProbeFailureKind {
    InvalidAccessKey,
    SignatureMismatch,
    PermissionDenied,
    Timeout,
    RegionMismatch,
    Network,
    MissingSecret,
    NotFound,
    Unsupported,
    Transient,
    Permanent,
    Configuration,
    Other,
    Unavailable,
}

/// The honest fallback used until the shell wires the real provider probe.
/// Save stays disabled because no probe can pass.
pub struct UnavailableConnectionTester;

impl ConnectionTester for UnavailableConnectionTester {
    fn test_connection(&self, _request: ConnectionTestRequest) -> Receiver<ConnectionProbeResult> {
        let (sender, receiver) = async_channel::bounded(1);
        let _ = sender.try_send(ConnectionProbeResult::Unusable(ConnectionProbeFailure {
            kind: ConnectionProbeFailureKind::Unavailable,
            request_id: None,
            ec: None,
            service_code: None,
            host_id: None,
            region: None,
        }));
        receiver
    }
}

/// Open the connection dialog. The returned receiver yields exactly one typed
/// outcome; the dialog closes itself after sending it or when cancelled.
pub fn open_connection_dialog(
    window: &mut Window,
    cx: &mut App,
    locale: Locale,
    request: ConnectionDialogRequest,
) -> Receiver<ConnectionDialogOutcome> {
    let (sender, receiver) = async_channel::unbounded();
    let title_key = match &request.mode {
        ConnectionDialogMode::Create => "connection.titleCreate",
        ConnectionDialogMode::Edit { .. } => "connection.titleEdit",
    };
    let title = tr(locale, title_key).into();
    let entity = cx.new(|cx| ConnectionDialog::new(window, cx, locale, request, sender));
    present_dialog(window, cx, entity, title, WIDE_DIALOG_WIDTH);
    receiver
}

// ---------------------------------------------------------------------------
// Dialog entity
// ---------------------------------------------------------------------------

struct ConnectionDialog {
    locale: Locale,
    editing: Option<(ConnectionId, Connection)>,
    secret_saved: bool,
    tester: Arc<dyn ConnectionTester>,
    sender: Option<Sender<ConnectionDialogOutcome>>,

    label: Entity<InputState>,
    access_key_id: Entity<InputState>,
    secret: Entity<InputState>,
    default_region: Entity<InputState>,
    custom_endpoint: Entity<InputState>,
    bucket_name: Entity<InputState>,
    bucket_region: Entity<InputState>,

    endpoint_custom: bool,
    acceleration: bool,
    buckets: Vec<BucketEntry>,
    manual_bucket_error: bool,

    probe: ProbeState,
    test_generation: u64,
    test_task: Option<Task<()>>,

    confirming_delete: bool,
    delete_acknowledged: bool,
    delete_error: Option<&'static str>,
    form_error: Option<&'static str>,
    /// A new form shows no field errors until the field is blurred or the
    /// operator explicitly saves.
    validation: FieldValidation,

    subscriptions: Vec<Subscription>,
}

impl ConnectionDialog {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        locale: Locale,
        request: ConnectionDialogRequest,
        sender: Sender<ConnectionDialogOutcome>,
    ) -> Self {
        let (editing, draft) = match request.mode {
            ConnectionDialogMode::Create => (
                None,
                ConnectionDraft {
                    default_region: DEFAULT_CONNECTION_REGION.to_owned(),
                    ..ConnectionDraft::default()
                },
            ),
            ConnectionDialogMode::Edit { id, connection } => {
                let draft = connection.draft();
                (Some((id, connection)), draft)
            }
        };
        let endpoint_custom = matches!(draft.endpoint, EndpointMode::Custom { .. });
        let custom_endpoint_text = match &draft.endpoint {
            EndpointMode::Custom { endpoint } => endpoint.clone(),
            EndpointMode::Auto => String::new(),
        };
        let secret_placeholder = if editing.is_some() && request.secret_saved {
            tr(locale, "connection.secretSavedPlaceholder")
        } else {
            tr(locale, "connection.secretPlaceholder")
        };

        let label = text_input(
            window,
            cx,
            tr(locale, "connection.labelPlaceholder"),
            &draft.label,
            false,
        );
        let access_key_id = text_input(
            window,
            cx,
            tr(locale, "connection.accessKeyPlaceholder"),
            &draft.access_key_id,
            false,
        );
        let secret = text_input(window, cx, secret_placeholder, "", true);
        let default_region = text_input(
            window,
            cx,
            tr(locale, "connection.regionPlaceholder"),
            &draft.default_region,
            false,
        );
        let custom_endpoint = text_input(
            window,
            cx,
            tr(locale, "connection.endpointPlaceholder"),
            &custom_endpoint_text,
            false,
        );
        let bucket_name = text_input(
            window,
            cx,
            tr(locale, "connection.bucketNamePlaceholder"),
            "",
            false,
        );
        let bucket_region = text_input(
            window,
            cx,
            tr(locale, "connection.bucketRegionPlaceholder"),
            &draft.default_region,
            false,
        );

        let mut this = Self {
            locale,
            editing,
            secret_saved: request.secret_saved,
            tester: request.tester,
            sender: Some(sender),
            label,
            access_key_id,
            secret,
            default_region,
            custom_endpoint,
            bucket_name,
            bucket_region,
            endpoint_custom,
            acceleration: draft.transfer_acceleration,
            buckets: draft.buckets,
            manual_bucket_error: false,
            probe: ProbeState::NotTested,
            test_generation: 0,
            test_task: None,
            confirming_delete: false,
            delete_acknowledged: false,
            delete_error: None,
            form_error: None,
            validation: FieldValidation::default(),
            subscriptions: Vec::new(),
        };
        let watch: [(&'static str, &Entity<InputState>); 5] = [
            ("label", &this.label),
            ("access_key_id", &this.access_key_id),
            ("secret", &this.secret),
            ("default_region", &this.default_region),
            ("endpoint", &this.custom_endpoint),
        ];
        for (field, input) in watch {
            this.subscriptions.push(cx.subscribe(
                input,
                move |this: &mut Self, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        this.invalidate_probe();
                        cx.notify();
                    }
                    InputEvent::Blur => {
                        // An untouched field must not show an error merely
                        // because the form is still empty; a blur makes that
                        // field's current issue visible. The secret reads its
                        // localized required error from `SecretState` below.
                        this.validation.blur(field);
                        cx.notify();
                    }
                    _ => {}
                },
            ));
        }
        this
    }

    fn editing_connection(&self) -> Option<&Connection> {
        self.editing.as_ref().map(|(_, connection)| connection)
    }

    /// The access key ID the stored secret is bound to, if this is an edit.
    fn original_access_key_id(&self) -> Option<&str> {
        self.editing
            .as_ref()
            .map(|(_, connection)| connection.access_key_id.as_str())
    }

    fn draft(&self, cx: &App) -> ConnectionDraft {
        let endpoint = if self.endpoint_custom {
            EndpointMode::Custom {
                endpoint: self.custom_endpoint.read(cx).value().to_string(),
            }
        } else {
            EndpointMode::Auto
        };
        ConnectionDraft {
            label: self.label.read(cx).value().to_string(),
            access_key_id: self.access_key_id.read(cx).value().to_string(),
            default_region: self.default_region.read(cx).value().to_string(),
            endpoint,
            transfer_acceleration: self.acceleration,
            buckets: self.buckets.clone(),
        }
    }

    fn current_secret_state(&self, cx: &App) -> SecretState {
        let draft = self.draft(cx);
        let secret_entered = !self.secret.read(cx).value().trim().is_empty();
        secret_state(
            self.editing.is_some(),
            self.original_access_key_id(),
            draft.access_key_id.trim(),
            secret_entered,
            self.secret_saved,
        )
    }

    fn validated_draft(
        &self,
        cx: &App,
    ) -> Result<ConnectionDraft, Vec<crate::connections::ConnectionsIssue>> {
        let draft = self.draft(cx).normalized();
        draft.validate().map(|_| draft)
    }

    fn can_save(&self, cx: &App) -> bool {
        let Ok(draft) = self.validated_draft(cx) else {
            return false;
        };
        let secret = self.current_secret_state(cx);
        connection_save_allowed(
            &self.probe,
            draft.validate().is_ok(),
            secret,
            !self.buckets.is_empty(),
        )
    }

    fn can_test(&self, cx: &App) -> bool {
        !matches!(&self.probe, ProbeState::Testing)
            && self.validated_draft(cx).is_ok()
            && self.current_secret_state(cx) != SecretState::Required
    }

    fn invalidate_probe(&mut self) {
        self.test_generation = self.test_generation.wrapping_add(1);
        self.test_task = None;
        self.probe = ProbeState::NotTested;
        self.form_error = None;
    }

    fn start_test(&mut self, cx: &mut Context<Self>) {
        // Test is gated by `can_test`, so an invalid draft or missing required
        // secret never reaches this action. Do not reveal every field here:
        // that would turn Test into a global validation trigger.
        let draft = match self.validated_draft(cx) {
            Ok(draft) => draft,
            Err(issues) => {
                self.form_error =
                    first_issue(&issues).map(|issue| connection_issue_key(issue.field));
                cx.notify();
                return;
            }
        };
        if self.current_secret_state(cx) == SecretState::Required {
            self.form_error = Some("connection.error.secret");
            cx.notify();
            return;
        }
        let secret = {
            let value = zeroize::Zeroizing::new(self.secret.read(cx).value().to_string());
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(SecretString::new(trimmed.to_owned()))
            }
        };
        let id = self
            .editing
            .as_ref()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(ConnectionId::generate);
        let connection = connection_for_test(id, &draft);
        self.test_generation = self.test_generation.wrapping_add(1);
        let generation = self.test_generation;
        self.probe = ProbeState::Testing;
        self.form_error = None;
        let receiver = self
            .tester
            .test_connection(ConnectionTestRequest { connection, secret });
        let task = cx.spawn(async move |weak, cx| {
            let result = receiver.recv().await;
            let _ = weak.update(cx, |this, cx| {
                if this.test_generation != generation {
                    return;
                }
                this.probe = match result {
                    Ok(ConnectionProbeResult::Usable { buckets, truncated }) => {
                        ProbeState::ProbeUsable { buckets, truncated }
                    }
                    Ok(ConnectionProbeResult::RestrictedListAccess {
                        request_id,
                        ec,
                        service_code,
                        host_id,
                    }) => ProbeState::ProbeRestricted {
                        request_id,
                        ec,
                        service_code,
                        host_id,
                    },
                    Ok(ConnectionProbeResult::Unusable(failure)) => ProbeState::ProbeFailed {
                        kind: probe_failure_kind(failure.kind),
                        request_id: failure.request_id,
                        ec: failure.ec,
                        service_code: failure.service_code,
                        host_id: failure.host_id,
                        region: failure.region,
                    },
                    Err(_) => ProbeState::ProbeFailed {
                        kind: ProbeFailureKind::Unavailable,
                        request_id: None,
                        ec: None,
                        service_code: None,
                        host_id: None,
                        region: None,
                    },
                };
                cx.notify();
            });
        });
        self.test_task = Some(task);
        cx.notify();
    }

    fn add_bucket(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.bucket_name.read(cx).value().to_string();
        let region = self.bucket_region.read(cx).value().to_string();
        match manual_bucket(&name, &region) {
            Some(entry) => {
                if let Some(existing) = self
                    .buckets
                    .iter_mut()
                    .find(|bucket| bucket.name == entry.name)
                {
                    existing.region = entry.region;
                } else {
                    self.buckets.push(entry);
                }
                self.manual_bucket_error = false;
                self.form_error = None;
                self.bucket_name
                    .update(cx, |state, cx| state.set_value("", window, cx));
            }
            None => {
                self.manual_bucket_error = true;
            }
        }
        cx.notify();
    }

    fn remove_bucket(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.buckets.len() {
            self.buckets.remove(index);
            cx.notify();
        }
    }

    fn emit(&mut self, outcome: ConnectionDialogOutcome) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.try_send(outcome);
        }
    }
}

impl Render for ConnectionDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = DialogColors::from_app(cx);
        let locale = self.locale;
        let editing = self.editing.is_some();

        let issues = self.validated_draft(cx).err().unwrap_or_default();
        let validation = self.validation.clone();
        let issue_for = |field: &str| {
            if !validation.visible(field) {
                return None;
            }
            issues
                .iter()
                .find(|issue| issue.field == field)
                .map(|_| tr(locale, connection_issue_key(field)).to_owned())
        };
        let secret_state = self.current_secret_state(cx);
        let secret_issue =
            secret_issue_key(&validation, secret_state).map(|key| tr(locale, key).to_owned());
        let can_test = self.can_test(cx);

        if self.confirming_delete {
            let connection = self.editing_connection();
            let label = connection
                .map(|connection| connection.label.clone())
                .unwrap_or_default();
            let access_key = connection
                .map(|connection| masked_access_key(&connection.access_key_id))
                .unwrap_or_default();
            return v_flex()
                .gap_4()
                .child(warning(
                    tr(locale, "connection.deleteBody").to_owned(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "connection.label").into(),
                    label.into(),
                    colors,
                ))
                .child(summary_row(
                    tr(locale, "connection.accessKeyId").into(),
                    access_key.into(),
                    colors,
                ))
                .child(checkbox_line(
                    "connection-delete-acknowledge",
                    tr(locale, "connection.deleteAcknowledge").into(),
                    self.delete_acknowledged,
                    false,
                    {
                        let view = cx.entity().clone();
                        move |checked, _, cx| {
                            view.update(cx, |this, cx| {
                                this.delete_acknowledged = *checked;
                                this.delete_error = None;
                                cx.notify();
                            });
                        }
                    },
                ))
                .when_some(self.delete_error, |this, key| {
                    this.child(error_banner(tr(locale, key).to_owned(), colors))
                });
        }

        let mut body = v_flex().gap_4();
        body = body.child(note(tr(locale, "connection.intro").to_owned(), colors));
        body = body.child(section(
            tr(locale, "connection.provider").into(),
            div()
                .grid()
                .grid_cols(2)
                .gap_2()
                .child(choice_card(
                    "connection-provider-oss",
                    tr(locale, "connection.providerOss").into(),
                    Some(tr(locale, "connection.providerOssStatus").into()),
                    true,
                    false,
                    colors,
                    |_, _, _| {},
                ))
                .child(choice_card(
                    "connection-provider-cos",
                    tr(locale, "connection.providerCos").into(),
                    Some(tr(locale, "connection.providerComingSoon").into()),
                    false,
                    true,
                    colors,
                    |_, _, _| {},
                ))
                .child(choice_card(
                    "connection-provider-s3",
                    tr(locale, "connection.providerS3").into(),
                    Some(tr(locale, "connection.providerComingSoon").into()),
                    false,
                    true,
                    colors,
                    |_, _, _| {},
                ))
                .child(choice_card(
                    "connection-provider-s3plus",
                    tr(locale, "connection.providerS3Compat").into(),
                    Some(tr(locale, "connection.providerComingSoon").into()),
                    false,
                    true,
                    colors,
                    |_, _, _| {},
                )),
            colors,
        ));

        let secret_help = if editing && secret_state == SecretState::SavedSecretAllowed {
            tr(locale, "connection.secretSaved")
        } else if editing {
            tr(locale, "connection.secretRequiredHelp")
        } else {
            tr(locale, "connection.secretHelp")
        };
        let mut fields: Vec<Field> = vec![
            input_field(
                locale,
                "connection.label",
                &self.label,
                None,
                issue_for("label").map(Into::into),
                colors,
            ),
            input_field(
                locale,
                "connection.accessKeyId",
                &self.access_key_id,
                Some(tr(locale, "connection.accessKeyHelp").into()),
                issue_for("access_key_id").map(Into::into),
                colors,
            ),
            input_field(
                locale,
                "connection.secret",
                &self.secret,
                Some(secret_help.into()),
                secret_issue.map(Into::into),
                colors,
            ),
            input_field(
                locale,
                "connection.region",
                &self.default_region,
                Some(tr(locale, "connection.regionHelp").into()),
                issue_for("default_region").map(Into::into),
                colors,
            ),
        ];
        let mut endpoint_block = v_flex().gap_2().child(
            div()
                .flex()
                .gap_4()
                .child(
                    Radio::new("connection-endpoint-auto")
                        .label(tr(locale, "connection.endpointAuto"))
                        .checked(!self.endpoint_custom)
                        .on_click({
                            let view = cx.entity().clone();
                            move |_, _, cx| {
                                view.update(cx, |this, cx| {
                                    if this.endpoint_custom {
                                        this.endpoint_custom = false;
                                        this.invalidate_probe();
                                        cx.notify();
                                    }
                                });
                            }
                        }),
                )
                .child(
                    Radio::new("connection-endpoint-custom")
                        .label(tr(locale, "connection.endpointCustom"))
                        .checked(self.endpoint_custom)
                        .on_click({
                            let view = cx.entity().clone();
                            move |_, _, cx| {
                                view.update(cx, |this, cx| {
                                    if !this.endpoint_custom {
                                        this.endpoint_custom = true;
                                        this.invalidate_probe();
                                        cx.notify();
                                    }
                                });
                            }
                        }),
                ),
        );
        if self.endpoint_custom {
            endpoint_block = endpoint_block.child(input_field(
                locale,
                "connection.endpointHost",
                &self.custom_endpoint,
                Some(tr(locale, "connection.endpointHelp").into()),
                issue_for("endpoint").map(Into::into),
                colors,
            ));
        }
        fields.push(
            Field::new()
                .label(tr(locale, "connection.endpoint"))
                .child(endpoint_block),
        );
        body = body.child(form(fields));

        body = body.child(checkbox_line(
            "connection-acceleration",
            tr(locale, "connection.acceleration").into(),
            self.acceleration,
            false,
            {
                let view = cx.entity().clone();
                move |checked, _, cx| {
                    view.update(cx, |this, cx| {
                        this.acceleration = *checked;
                        this.invalidate_probe();
                        cx.notify();
                    });
                }
            },
        ));
        body = body.child(note(
            tr(locale, "connection.accelerationHelp").to_owned(),
            colors,
        ));

        let bucket_rows = self
            .buckets
            .iter()
            .enumerate()
            .map(|(index, bucket)| {
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .text_size(px(12.0))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(format!("{} / {}", bucket.name, bucket.region)),
                    )
                    .child(secondary_button(
                        ("connection-bucket-remove", index),
                        tr(locale, "dialog.remove").into(),
                        true,
                        {
                            let view = cx.entity().clone();
                            move |_, _, cx| {
                                view.update(cx, |this, cx| this.remove_bucket(index, cx));
                            }
                        },
                    ))
            })
            .collect::<Vec<_>>();
        let mut bucket_section = v_flex().gap_2();
        if self.buckets.is_empty() {
            bucket_section =
                bucket_section.child(note(tr(locale, "connection.noBuckets").to_owned(), colors));
        }
        for row in bucket_rows {
            bucket_section = bucket_section.child(row);
        }
        bucket_section = bucket_section
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_2()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_size(px(12.0)).child(tr(locale, "bucket.name")))
                            .child(Input::new(&self.bucket_name)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_size(px(12.0)).child(tr(locale, "bucket.region")))
                            .child(Input::new(&self.bucket_region)),
                    ),
            )
            .child(
                Button::new("connection-add-bucket")
                    .child(button_text(tr(locale, "connection.addBucket")))
                    .on_click({
                        let view = cx.entity().clone();
                        move |_, window, cx| {
                            view.update(cx, |this, cx| this.add_bucket(window, cx));
                        }
                    }),
            );
        if self.manual_bucket_error {
            bucket_section = bucket_section.child(error_banner(
                tr(locale, "connection.bucketInvalid").to_owned(),
                colors,
            ));
        }
        if matches!(&self.probe, ProbeState::ProbeRestricted { .. }) {
            bucket_section = bucket_section.child(warning(
                tr(locale, "connection.manualBucketHint").to_owned(),
                colors,
            ));
        }
        body = body.child(section(
            tr(locale, "connection.buckets").into(),
            bucket_section,
            colors,
        ));

        let probe_block = match &self.probe {
            ProbeState::NotTested => note(tr(locale, "connection.testHint").to_owned(), colors),
            ProbeState::Testing => note(tr(locale, "dialog.testing").to_owned(), colors),
            ProbeState::ProbeUsable { buckets, truncated } => {
                let text = if *truncated {
                    tr(locale, "connection.testOkTruncated")
                } else {
                    tr(locale, "connection.testOk")
                };
                success(
                    crate::ui::dialogs::state::fill(text, &[("count", buckets.to_string())]),
                    colors,
                )
            }
            ProbeState::ProbeRestricted {
                request_id,
                ec,
                service_code,
                host_id,
            } => {
                let mut text = tr(locale, "connection.testRestricted").to_owned();
                if let Some(id) = request_id {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.requestId"),
                        &[("id", id.clone())],
                    ));
                }
                if let Some(ec) = ec {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.ec"),
                        &[("ec", ec.clone())],
                    ));
                }
                if let Some(code) = service_code {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.code"),
                        &[("code", code.clone())],
                    ));
                }
                if let Some(host_id) = host_id {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.hostId"),
                        &[("id", host_id.clone())],
                    ));
                }
                warning(text, colors)
            }
            ProbeState::ProbeFailed {
                kind,
                request_id,
                ec,
                service_code,
                host_id,
                region,
            } => {
                // Compose the visible message from locale strings only. The
                // originating typed failure selects the key, and structured
                // region data is rendered from a localized template; no raw
                // adapter `.to_string()`/detail text is shown.
                let mut text = tr(locale, kind.key()).to_owned();
                if let Some(region) = region {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        if region.endpoint.is_some() {
                            tr(locale, "connection.failure.regionEndpoint")
                        } else {
                            tr(locale, "connection.failure.regionExpected")
                        },
                        &[
                            ("expected", region.expected.clone()),
                            ("endpoint", region.endpoint.clone().unwrap_or_default()),
                        ],
                    ));
                }
                if let Some(id) = request_id {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.requestId"),
                        &[("id", id.clone())],
                    ));
                }
                if let Some(ec) = ec {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.ec"),
                        &[("ec", ec.clone())],
                    ));
                }
                if let Some(code) = service_code {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.code"),
                        &[("code", code.clone())],
                    ));
                }
                if let Some(host_id) = host_id {
                    text.push(' ');
                    text.push_str(&crate::ui::dialogs::state::fill(
                        tr(locale, "connection.hostId"),
                        &[("id", host_id.clone())],
                    ));
                }
                error_banner(text, colors)
            }
        };
        body = body.child(
            div().flex().items_center().gap_2().child(
                Button::new("connection-test")
                    .child(button_text(tr(locale, "dialog.test")))
                    .disabled(!can_test)
                    .on_click({
                        let view = cx.entity().clone();
                        move |_, _, cx| {
                            view.update(cx, |this, cx| this.start_test(cx));
                        }
                    }),
            ),
        );
        body = body.child(probe_block);
        if !matches!(&self.probe, ProbeState::ProbeUsable { .. }) {
            body = body.child(note(
                tr(locale, "connection.saveNeedsTest").to_owned(),
                colors,
            ));
        }
        if let Some(key) = self.form_error {
            body = body.child(error_banner(tr(locale, key).to_owned(), colors));
        }

        // The action row (including the delete confirmation variant) lives in
        // the dialog footer; see `DialogEntity::footer`.
        body
    }
}

impl super::common::DialogEntity for ConnectionDialog {
    fn has_pinned_footer(&self) -> bool {
        true
    }

    /// The save/test/delete row for the current form or the delete-confirmation
    /// row. Both variants are pinned in the dialog footer so they stay visible
    /// while the (tall) form body scrolls in a short window.
    fn footer(&self, view: Entity<Self>, _cx: &App) -> Option<AnyElement> {
        let locale = self.locale;
        let primary_key = if self.confirming_delete {
            "connection.deleteConfirm"
        } else if self.editing.is_some() {
            "dialog.save"
        } else {
            "connection.save"
        };
        let cancel = {
            let view = view.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| this.cancel(cx));
                window.close_dialog(cx);
            }
        };
        let confirm = {
            let view = view.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let submitted = view.update(cx, |this, cx| this.submit(cx));
                if submitted {
                    window.close_dialog(cx);
                }
            }
        };
        if self.confirming_delete {
            let can_delete = self.delete_acknowledged && self.sender.is_some();
            return Some(
                action_row(
                    locale,
                    "connection-delete",
                    primary_key,
                    can_delete,
                    true,
                    vec![secondary_button(
                        "connection-delete-back",
                        tr(locale, "dialog.back").into(),
                        true,
                        {
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |this, cx| {
                                    this.confirming_delete = false;
                                    this.delete_acknowledged = false;
                                    this.delete_error = None;
                                    cx.notify();
                                });
                            }
                        },
                    )],
                    cancel,
                    confirm,
                )
                .into_any_element(),
            );
        }
        let mut extra = Vec::new();
        if self.editing.is_some() {
            extra.push(action_button(
                "connection-delete-button",
                tr(locale, "connection.delete").into(),
                true,
                true,
                {
                    let view = view.clone();
                    move |_, _, cx| {
                        view.update(cx, |this, cx| {
                            this.confirming_delete = true;
                            this.delete_acknowledged = false;
                            this.delete_error = None;
                            cx.notify();
                        });
                    }
                },
            ));
        }
        Some(
            action_row(
                locale,
                "connection",
                primary_key,
                // Save stays clickable while the form is incomplete so the
                // operator can see every issue. `submit` still enforces the
                // draft, secret, successful-test and persistence guards.
                self.sender.is_some(),
                false,
                extra,
                cancel,
                confirm,
            )
            .into_any_element(),
        )
    }

    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        // A dialog that already emitted its outcome must not emit or close a
        // second time, even if Enter or a stale click arrives before teardown.
        if self.sender.is_none() {
            return false;
        }
        if self.confirming_delete {
            if !self.delete_acknowledged {
                self.delete_error = Some("connection.deleteAcknowledge");
                cx.notify();
                return false;
            }
            let Some((id, _)) = &self.editing else {
                return false;
            };
            self.emit(ConnectionDialogOutcome::Delete { id: id.clone() });
            return true;
        }
        // An explicit Save reveals every field issue, so a rejected save is
        // never silent even when no field was blurred first.
        self.validation.reveal_all();
        let draft = match self.validated_draft(cx) {
            Ok(draft) => draft,
            Err(issues) => {
                self.form_error =
                    first_issue(&issues).map(|issue| connection_issue_key(issue.field));
                cx.notify();
                return false;
            }
        };
        if self.current_secret_state(cx) == SecretState::Required {
            self.form_error = Some("connection.error.secret");
            cx.notify();
            return false;
        }
        if !self.can_save(cx) {
            self.form_error = Some(match &self.probe {
                ProbeState::NotTested | ProbeState::Testing => "connection.error.testRequired",
                ProbeState::ProbeRestricted { .. } => "connection.error.manualBucketRequired",
                ProbeState::ProbeFailed { .. } => "connection.error.testFailed",
                ProbeState::ProbeUsable { .. } => "connection.error.generic",
            });
            cx.notify();
            return false;
        }
        let secret = {
            let value = zeroize::Zeroizing::new(self.secret.read(cx).value().to_string());
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(SecretString::new(trimmed.to_owned()))
            }
        };
        let id = self.editing.as_ref().map(|(id, _)| id.clone());
        self.emit(ConnectionDialogOutcome::Save { id, draft, secret });
        true
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.emit(ConnectionDialogOutcome::Cancelled);
        cx.notify();
    }
}

/// The localized error shown under the secret field once the operator has
/// blurred it or attempted Save. A reusable saved secret never shows this.
fn secret_issue_key(validation: &FieldValidation, secret: SecretState) -> Option<&'static str> {
    (validation.visible("secret") && secret == SecretState::Required)
        .then_some("connection.error.secret")
}

fn probe_failure_kind(kind: ConnectionProbeFailureKind) -> ProbeFailureKind {
    match kind {
        ConnectionProbeFailureKind::InvalidAccessKey => ProbeFailureKind::InvalidAccessKey,
        ConnectionProbeFailureKind::SignatureMismatch => ProbeFailureKind::SignatureMismatch,
        ConnectionProbeFailureKind::PermissionDenied => ProbeFailureKind::PermissionDenied,
        ConnectionProbeFailureKind::Timeout => ProbeFailureKind::Timeout,
        ConnectionProbeFailureKind::RegionMismatch => ProbeFailureKind::RegionMismatch,
        ConnectionProbeFailureKind::Network => ProbeFailureKind::Network,
        ConnectionProbeFailureKind::MissingSecret => ProbeFailureKind::MissingSecret,
        ConnectionProbeFailureKind::NotFound => ProbeFailureKind::NotFound,
        ConnectionProbeFailureKind::Unsupported => ProbeFailureKind::Unsupported,
        ConnectionProbeFailureKind::Transient => ProbeFailureKind::Transient,
        ConnectionProbeFailureKind::Permanent => ProbeFailureKind::Permanent,
        ConnectionProbeFailureKind::Configuration => ProbeFailureKind::Configuration,
        ConnectionProbeFailureKind::Other => ProbeFailureKind::Other,
        ConnectionProbeFailureKind::Unavailable => ProbeFailureKind::Unavailable,
    }
}

/// The provider grid names the other vendors without implying support.
pub fn provider_cards(locale: Locale) -> [(&'static str, &'static str, bool); 4] {
    [
        (
            tr(locale, "connection.providerOss"),
            tr(locale, "connection.providerOssStatus"),
            true,
        ),
        (
            tr(locale, "connection.providerCos"),
            tr(locale, "connection.providerComingSoon"),
            false,
        ),
        (
            tr(locale, "connection.providerS3"),
            tr(locale, "connection.providerComingSoon"),
            false,
        ),
        (
            tr(locale, "connection.providerS3Compat"),
            tr(locale, "connection.providerComingSoon"),
            false,
        ),
    ]
}

// The shell's `window.md` seam names these states under the connection module.
pub use crate::ui::dialogs::compat::{
    ConnectionDialogEvent, ConnectionDialogFields, ConnectionDialogState, ConnectionProviderRow,
    DialogFieldIssue,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::Connection;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingTester {
        calls: AtomicUsize,
    }

    impl ConnectionTester for CountingTester {
        fn test_connection(
            &self,
            _request: ConnectionTestRequest,
        ) -> Receiver<ConnectionProbeResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (sender, receiver) = async_channel::bounded(1);
            let _ = sender.try_send(ConnectionProbeResult::Usable {
                buckets: 3,
                truncated: false,
            });
            receiver
        }
    }

    #[test]
    fn blank_required_secret_is_quiet_until_blur_or_save() {
        let hidden = FieldValidation::default();
        assert_eq!(
            secret_issue_key(&hidden, SecretState::Required),
            None,
            "a freshly opened form must not show the secret error"
        );

        let mut blurred = hidden.clone();
        blurred.blur("secret");
        assert_eq!(
            secret_issue_key(&blurred, SecretState::Required),
            Some("connection.error.secret")
        );

        let mut saved = FieldValidation::default();
        saved.reveal_all();
        assert_eq!(
            secret_issue_key(&saved, SecretState::Required),
            Some("connection.error.secret")
        );
        assert_eq!(
            secret_issue_key(&saved, SecretState::SavedSecretAllowed),
            None,
            "an edit reusing the saved secret must not show a required-secret error"
        );
    }

    #[test]
    fn every_connection_field_can_reveal_its_issue_on_blur() {
        let mut validation = FieldValidation::default();
        for field in [
            "label",
            "access_key_id",
            "secret",
            "default_region",
            "endpoint",
        ] {
            assert!(!validation.visible(field), "{field} starts hidden");
            validation.blur(field);
            assert!(validation.visible(field), "{field} follows its blur");
        }
    }

    #[test]
    fn provider_card_marks_only_oss_as_supported() {
        for (name, status, supported) in provider_cards(Locale::En) {
            assert!(!name.is_empty());
            assert!(!status.is_empty());
            if supported {
                assert!(name.contains("OSS"));
            }
        }
    }

    #[test]
    fn unavailable_tester_never_returns_a_usable_result() {
        let tester = UnavailableConnectionTester;
        let receiver = tester.test_connection(ConnectionTestRequest {
            connection: Connection {
                id: ConnectionId::from_stored("conn-test").unwrap(),
                label: "Test".to_owned(),
                provider: crate::connections::Provider::AlibabaOss,
                access_key_id: "LTAI-test".to_owned(),
                default_region: "cn-hangzhou".to_owned(),
                endpoint: EndpointMode::Auto,
                transfer_acceleration: false,
                buckets: Vec::new(),
            },
            secret: Some(SecretString::new("fake")),
        });
        let result = receiver.recv_blocking().unwrap();
        assert!(matches!(result, ConnectionProbeResult::Unusable(_)));
    }

    #[test]
    fn probe_failure_kind_mapping_is_total() {
        let kinds = [
            ConnectionProbeFailureKind::InvalidAccessKey,
            ConnectionProbeFailureKind::SignatureMismatch,
            ConnectionProbeFailureKind::PermissionDenied,
            ConnectionProbeFailureKind::Timeout,
            ConnectionProbeFailureKind::RegionMismatch,
            ConnectionProbeFailureKind::Network,
            ConnectionProbeFailureKind::MissingSecret,
            ConnectionProbeFailureKind::NotFound,
            ConnectionProbeFailureKind::Unsupported,
            ConnectionProbeFailureKind::Transient,
            ConnectionProbeFailureKind::Permanent,
            ConnectionProbeFailureKind::Configuration,
            ConnectionProbeFailureKind::Other,
            ConnectionProbeFailureKind::Unavailable,
        ];
        for kind in kinds {
            let mapped = probe_failure_kind(kind);
            assert!(!tr(Locale::En, mapped.key()).contains("missing"));
        }
    }

    #[test]
    fn counting_tester_records_a_call() {
        let tester = CountingTester {
            calls: AtomicUsize::new(0),
        };
        let _ = tester.test_connection(ConnectionTestRequest {
            connection: Connection {
                id: ConnectionId::from_stored("conn-test").unwrap(),
                label: "Test".to_owned(),
                provider: crate::connections::Provider::AlibabaOss,
                access_key_id: "LTAI-test".to_owned(),
                default_region: "cn-hangzhou".to_owned(),
                endpoint: EndpointMode::Auto,
                transfer_acceleration: false,
                buckets: Vec::new(),
            },
            secret: Some(SecretString::new("fake")),
        });
        assert_eq!(tester.calls.load(Ordering::SeqCst), 1);
    }
}
