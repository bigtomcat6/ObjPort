// SPDX-License-Identifier: Apache-2.0
//! Cross-dialog checks that need the public module surface.
//!
//! Rendering is compile-checked but not run headless; these tests cover the
//! typed constructors, locale keys and the provider/test seams that the shell
//! consumes.

use crate::i18n::Locale;
use crate::ui::dialogs::{
    provider_cards, ConnectionProbeFailureKind, ConnectionProbeResult, ConnectionTester,
    UnavailableConnectionTester,
};

#[test]
fn every_dialog_title_has_both_locales() {
    let keys = [
        "connection.titleCreate",
        "connection.titleEdit",
        "upload.title",
        "restore.title",
        "class.title",
        "delete.title",
        "download.title",
        "bucket.title",
        "dialog.test",
        "dialog.testing",
        "connection.save",
        "upload.start",
        "restore.confirm",
        "class.confirm",
        "delete.confirm",
        "download.confirm",
        "bucket.add",
        "connection.error.testRequired",
        "connection.error.manualBucketRequired",
        "delete.acknowledgeRequired",
        "restore.daysInvalid",
        "download.chooseFirst",
    ];
    for key in keys {
        assert!(!crate::tr(Locale::En, key).is_empty(), "missing {key}");
        assert!(!crate::tr(Locale::Zh, key).is_empty(), "missing {key}");
    }
}

#[test]
fn provider_cards_expose_only_oss_as_available() {
    let cards = provider_cards(Locale::Zh);
    assert!(cards[0].2);
    assert!(!cards[1].2);
    assert!(!cards[2].2);
    assert!(!cards[3].2);
}

#[test]
fn unavailable_tester_reports_unavailable() {
    let tester = UnavailableConnectionTester;
    let receiver = tester.test_connection(crate::ui::dialogs::ConnectionTestRequest {
        connection: crate::connections::Connection {
            id: crate::connections::ConnectionId::from_stored("conn-cross").unwrap(),
            label: "Cross".to_owned(),
            provider: crate::connections::Provider::AlibabaOss,
            access_key_id: "LTAI-cross".to_owned(),
            default_region: "cn-hangzhou".to_owned(),
            endpoint: crate::connections::EndpointMode::Auto,
            transfer_acceleration: false,
            buckets: Vec::new(),
        },
        secret: Some(crate::credentials::SecretString::new("fake")),
    });
    match receiver.recv_blocking().unwrap() {
        ConnectionProbeResult::Unusable(failure) => {
            assert_eq!(failure.kind, ConnectionProbeFailureKind::Unavailable);
        }
        other => panic!("unexpected probe result: {other:?}"),
    }
}

#[test]
fn compat_event_types_are_constructible() {
    let _ = crate::ui::dialogs::ConnectionDialogEvent::ToggleAcceleration(true);
    let _ = crate::ui::dialogs::ConnectionDialogEvent::SelectEndpointAuto;
    let _ = crate::ui::dialogs::ConnectionDialogEvent::SelectEndpointCustom;
    let _ = crate::ui::dialogs::ConnectionDialogEvent::Test;
    let _ = crate::ui::dialogs::ConnectionDialogEvent::Save;
    let _ = crate::ui::dialogs::ConnectionDialogEvent::Cancel;
    let _ = crate::ui::dialogs::UploadDialogEvent::AddFiles;
    let _ = crate::ui::dialogs::UploadDialogEvent::AddFolder;
    let _ = crate::ui::dialogs::UploadDialogEvent::SelectClass("deep".to_owned());
    let _ = crate::ui::dialogs::UploadDialogEvent::SelectMode("convert".to_owned());
    let _ = crate::ui::dialogs::UploadDialogEvent::RemoveGroup("group".to_owned());
    let _ = crate::ui::dialogs::UploadDialogEvent::Start;
    let _ = crate::ui::dialogs::UploadDialogEvent::Cancel;
}

#[test]
fn compat_rows_carry_stable_ids() {
    let group = crate::ui::dialogs::UploadGroupRow {
        id: "original".to_owned(),
        name: "Original".to_owned(),
        detail: "10 files".to_owned(),
        selected: true,
    };
    assert_eq!(group.id, "original");
    let row = crate::ui::dialogs::UploadChoiceRow {
        id: "deep".to_owned(),
        name: "Deep Cold Archive".to_owned(),
        description: "archive".to_owned(),
        price: "0.0075".to_owned(),
        selected: false,
    };
    assert_eq!(row.id, "deep");
}
