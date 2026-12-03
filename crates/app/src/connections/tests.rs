// SPDX-License-Identifier: Apache-2.0
//! Offline tests for the multi-connection settings module.
//!
//! Every test uses the in-memory credential store or the in-memory profile
//! store. No test opens the macOS Keychain, reads a real settings file, or sends
//! an OSS request. Secrets below are obviously fake placeholders.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::credentials::memory::MemoryCredentialStore;
use crate::credentials::{CredentialError, CredentialStore, SecretString};

#[derive(Clone, Default)]
struct MemoryProfileStore {
    state: Arc<Mutex<Option<ConnectionsProfile>>>,
    fail_next_save: Arc<AtomicBool>,
    save_count: Arc<AtomicUsize>,
}

impl MemoryProfileStore {
    fn fail_next_save(&self) {
        self.fail_next_save.store(true, Ordering::SeqCst);
    }

    fn save_count(&self) -> usize {
        self.save_count.load(Ordering::SeqCst)
    }

    fn stored(&self) -> Option<ConnectionsProfile> {
        self.state.lock().unwrap().clone()
    }
}

impl ConnectionsStore for MemoryProfileStore {
    fn load(&self) -> Result<Option<ConnectionsProfile>, ConnectionsStoreError> {
        Ok(self.stored())
    }

    fn save(&self, profile: &ConnectionsProfile) -> Result<(), ConnectionsStoreError> {
        self.save_count.fetch_add(1, Ordering::SeqCst);
        if self.fail_next_save.swap(false, Ordering::SeqCst) {
            return Err(ConnectionsStoreError::Io(
                "injected profile save failure".to_owned(),
            ));
        }
        *self.state.lock().unwrap() = Some(profile.clone());
        Ok(())
    }
}

struct TestCredentialStore {
    inner: MemoryCredentialStore,
    fail_delete: AtomicBool,
    fail_save: AtomicBool,
}

impl Default for TestCredentialStore {
    fn default() -> Self {
        Self {
            inner: MemoryCredentialStore::new(),
            fail_delete: AtomicBool::new(false),
            fail_save: AtomicBool::new(false),
        }
    }
}

impl CredentialStore for TestCredentialStore {
    fn load(&self, access_key_id: &str) -> Result<Option<SecretString>, CredentialError> {
        self.inner.load(access_key_id)
    }

    fn save(&self, access_key_id: &str, secret: &SecretString) -> Result<(), CredentialError> {
        if self.fail_save.load(Ordering::SeqCst) {
            return Err(CredentialError::Poisoned);
        }
        self.inner.save(access_key_id, secret)
    }

    fn delete(&self, access_key_id: &str) -> Result<bool, CredentialError> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(CredentialError::Poisoned);
        }
        self.inner.delete(access_key_id)
    }

    fn is_available(&self) -> bool {
        true
    }

    fn backend_name(&self) -> &'static str {
        "Fake in-memory credential store"
    }
}

fn fake_secret(value: &str) -> SecretString {
    SecretString::new(value)
}

fn draft(label: &str, access_key_id: &str) -> ConnectionDraft {
    ConnectionDraft {
        label: label.to_owned(),
        access_key_id: access_key_id.to_owned(),
        default_region: "cn-hangzhou".to_owned(),
        endpoint: EndpointMode::Auto,
        transfer_acceleration: false,
        buckets: vec![BucketEntry::new("photos-archive", "cn-hangzhou")],
    }
}

fn manager(
    store: &MemoryProfileStore,
    credentials: &Arc<TestCredentialStore>,
) -> ConnectionSettings {
    ConnectionSettings::new(Box::new(store.clone()), credentials.clone())
}

fn issues(error: ConnectionsError) -> Vec<ConnectionsIssue> {
    match error {
        ConnectionsError::Invalid(issues) => issues,
        other => panic!("expected validation issues, got {other:?}"),
    }
}

#[test]
fn defaults_match_layout_c_requirements() {
    let profile = ConnectionsProfile::default();
    assert_eq!(profile.profile_version, PROFILE_VERSION);
    assert!(profile.connections.is_empty());
    assert!(profile.favorites.is_empty());
    assert_eq!(profile.preferences.concurrency, DEFAULT_CONCURRENCY);
    assert_eq!(profile.preferences.part_size_bytes, DEFAULT_PART_SIZE_BYTES);
    assert_eq!(
        profile.preferences.write_mode,
        WriteMode::StandardVerifiedThenConvert
    );
    assert_eq!(profile.preferences.language, LanguagePreference::System);
    assert_eq!(profile.preferences.theme, ThemePreference::System);
    assert_eq!(EndpointMode::default(), EndpointMode::Auto);
    assert_eq!(Provider::default(), Provider::AlibabaOss);
    assert!(profile.validate().is_ok());

    let draft = ConnectionDraft::default();
    assert_eq!(draft.default_region, DEFAULT_CONNECTION_REGION);
    assert!(draft.endpoint.is_auto());
}

#[test]
fn missing_damaged_old_and_invalid_profiles_load_empty_without_rewriting() {
    let directory = tempfile::tempdir().unwrap();
    let credentials = Arc::new(MemoryCredentialStore::new());

    let missing_path = directory.path().join("missing.json");
    let missing = ConnectionSettings::load_file(&missing_path, credentials.clone());
    assert_eq!(missing.load_outcome(), &LoadOutcome::Missing);
    assert!(missing.connections().is_empty());
    assert!(!missing_path.exists());

    let damaged_path = directory.path().join("damaged.json");
    std::fs::write(&damaged_path, b"{not json").unwrap();
    let damaged = ConnectionSettings::load_file(&damaged_path, credentials.clone());
    assert!(matches!(damaged.load_outcome(), LoadOutcome::Reset { .. }));
    assert!(damaged.connections().is_empty());
    assert_eq!(std::fs::read(&damaged_path).unwrap(), b"{not json");

    let old_path = directory.path().join("old.json");
    let old = ConnectionsProfile {
        profile_version: 0,
        ..ConnectionsProfile::default()
    };
    std::fs::write(&old_path, serde_json::to_string_pretty(&old).unwrap()).unwrap();
    let old_before = std::fs::read_to_string(&old_path).unwrap();
    let loaded_old = ConnectionSettings::load_file(&old_path, credentials.clone());
    assert!(matches!(
        loaded_old.load_outcome(),
        LoadOutcome::Reset { .. }
    ));
    assert!(loaded_old.connections().is_empty());
    assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_before);

    let invalid_path = directory.path().join("invalid.json");
    let mut invalid = ConnectionsProfile::default();
    invalid.connections.push(Connection {
        id: ConnectionId::from_stored("conn-invalid").unwrap(),
        label: "Broken".to_owned(),
        provider: Provider::AlibabaOss,
        access_key_id: "LTAI-fake".to_owned(),
        default_region: "cn-hangzhou".to_owned(),
        endpoint: EndpointMode::Auto,
        transfer_acceleration: false,
        buckets: vec![BucketEntry::new("-not-a-bucket", "cn-hangzhou")],
    });
    std::fs::write(
        &invalid_path,
        serde_json::to_string_pretty(&invalid).unwrap(),
    )
    .unwrap();
    let invalid_before = std::fs::read_to_string(&invalid_path).unwrap();
    let loaded_invalid = ConnectionSettings::load_file(&invalid_path, credentials.clone());
    assert!(matches!(
        loaded_invalid.load_outcome(),
        LoadOutcome::Reset { .. }
    ));
    assert!(loaded_invalid.connections().is_empty());
    assert_eq!(
        std::fs::read_to_string(&invalid_path).unwrap(),
        invalid_before
    );

    let missing_version_path = directory.path().join("missing-version.json");
    let mut value = serde_json::to_value(ConnectionsProfile::default()).unwrap();
    value.as_object_mut().unwrap().remove("profile_version");
    std::fs::write(
        &missing_version_path,
        serde_json::to_string_pretty(&value).unwrap(),
    )
    .unwrap();
    let missing_version = ConnectionSettings::load_file(&missing_version_path, credentials.clone());
    assert!(matches!(
        missing_version.load_outcome(),
        LoadOutcome::Reset { .. }
    ));

    let wrong_provider_path = directory.path().join("wrong-provider.json");
    let mut value = serde_json::to_value(ConnectionsProfile::default()).unwrap();
    value["connections"] = serde_json::json!([{
        "id": "conn-provider",
        "label": "Provider",
        "provider": "aws_s3",
        "access_key_id": "LTAI-fake",
        "default_region": "cn-hangzhou",
        "endpoint": {"mode": "auto"},
        "transfer_acceleration": false,
        "buckets": []
    }]);
    std::fs::write(
        &wrong_provider_path,
        serde_json::to_string_pretty(&value).unwrap(),
    )
    .unwrap();
    let wrong_provider =
        ConnectionSettings::load_file(&wrong_provider_path, Arc::new(MemoryCredentialStore::new()));
    assert!(matches!(
        wrong_provider.load_outcome(),
        LoadOutcome::Reset { .. }
    ));
    assert!(wrong_provider.connections().is_empty());
}

#[test]
fn atomic_save_round_trips_without_a_secret_in_the_config() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("connections.json");
    let credentials = Arc::new(MemoryCredentialStore::new());
    let mut settings = ConnectionSettings::load_file(&path, credentials.clone());

    let connection = settings
        .create_connection(
            &draft("Personal", "LTAI-fake-identifier"),
            Some(fake_secret("fake-secret-value-do-not-use")),
        )
        .unwrap();
    assert_eq!(connection.provider, Provider::AlibabaOss);
    assert!(settings.credential_present("LTAI-fake-identifier").unwrap());
    assert!(!path.with_file_name("connections.json.tmp").exists());

    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("\"profile_version\": 1"));
    assert!(raw.contains("\"provider\": \"alibaba_oss\""));
    assert!(raw.contains("\"access_key_id\": \"LTAI-fake-identifier\""));
    assert!(raw.contains("\"write_mode\": \"standard_verified_then_convert\""));
    assert!(!raw.contains("fake-secret-value-do-not-use"));
    assert!(!raw.contains("secret_access_key"));
    assert!(!format!("{:?}", settings.profile()).contains("fake-secret-value-do-not-use"));

    let preferences = Preferences {
        concurrency: 6,
        part_size_bytes: 16 * 1024 * 1024,
        write_mode: WriteMode::Direct,
        language: LanguagePreference::En,
        theme: ThemePreference::Dark,
    };
    settings.set_preferences(preferences).unwrap();
    assert!(settings
        .toggle_favorite(&connection.id, "photos-archive", "raw/2024")
        .unwrap());
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("\"write_mode\": \"direct\""));
    assert!(raw.contains("\"theme\": \"dark\""));
    assert!(raw.contains("\"prefix\": \"raw/2024\""));
    assert!(!raw.contains("fake-secret-value-do-not-use"));
    assert!(!raw.contains("secret_access_key"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let reloaded = ConnectionSettings::load_file(&path, credentials);
    assert_eq!(reloaded.load_outcome(), &LoadOutcome::Loaded);
    assert_eq!(reloaded.connections(), std::slice::from_ref(&connection));
    assert_eq!(reloaded.preferences(), &preferences);
    assert!(reloaded.is_favorite(&connection.id, "photos-archive", "raw/2024"));
}

#[test]
fn create_update_delete_keep_stable_id_and_share_one_secret_per_access_key() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let first = settings
        .create_connection(
            &draft("Personal", "LTAI-shared"),
            Some(fake_secret("{{SECRET_xhvw3n3ntjnwq6t5lgvxlz4tsi}}")),
        )
        .unwrap();
    let first_id = first.id.clone();
    let second = settings
        .create_connection(&draft("Studio", "LTAI-shared"), None)
        .unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(
        credentials
            .load("LTAI-shared")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "{{SECRET_xhvw3n3ntjnwq6t5lgvxlz4tsi}}"
    );

    let mut edit = first.draft();
    edit.label = "Personal Renamed".to_owned();
    let update = settings.update_connection(&first_id, &edit, None).unwrap();
    assert_eq!(update.connection.id, first_id);
    assert_eq!(update.connection.label, "Personal Renamed");
    assert!(update.warnings.is_empty());
    assert_eq!(
        settings.connection(&first_id).unwrap().label,
        "Personal Renamed"
    );
    assert_eq!(
        credentials
            .load("LTAI-shared")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "{{SECRET_xhvw3n3ntjnwq6t5lgvxlz4tsi}}"
    );

    let stored = store.stored().unwrap();
    assert_eq!(stored.connections[0].id, first_id);
    assert_eq!(stored.connections[0].label, "Personal Renamed");

    let reopened = manager(&store, &credentials);
    assert_eq!(reopened.load_outcome(), &LoadOutcome::Loaded);
    assert_eq!(reopened.connections()[0].id, first_id);
    assert_eq!(reopened.connections()[0].label, "Personal Renamed");

    let deleted_first = settings.delete_connection(&first_id).unwrap();
    assert_eq!(deleted_first.removed.id, first_id);
    assert!(deleted_first.warnings.is_empty());
    assert!(credentials.load("LTAI-shared").unwrap().is_some());
    assert_eq!(settings.connections().len(), 1);

    let deleted_second = settings.delete_connection(&second.id).unwrap();
    assert_eq!(deleted_second.removed.id, second.id);
    assert!(credentials.load("LTAI-shared").unwrap().is_none());
    assert!(settings.connections().is_empty());
    assert!(matches!(
        settings.delete_connection(&second.id),
        Err(ConnectionsError::NotFound(_))
    ));
}

#[test]
fn changing_an_access_key_removes_the_old_secret_only_after_the_last_reference() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let first = settings
        .create_connection(
            &draft("First", "LTAI-old"),
            Some(fake_secret("{{SECRET_s6f5n2ptzhc4yfbq3nqrjpxqna}}")),
        )
        .unwrap();
    let second = settings
        .create_connection(&draft("Second", "LTAI-old"), None)
        .unwrap();

    let mut edit = second.draft();
    edit.access_key_id = "LTAI-new".to_owned();
    let update = settings
        .update_connection(
            &second.id,
            &edit,
            Some(fake_secret("{{SECRET_5b5z4j6gcqvx6vyc3p2t2qdxui}}")),
        )
        .unwrap();
    assert!(update.warnings.is_empty());
    // The old key is still used by `first`.
    assert_eq!(
        credentials
            .load("LTAI-old")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "{{SECRET_s6f5n2ptzhc4yfbq3nqrjpxqna}}"
    );
    assert_eq!(
        credentials
            .load("LTAI-new")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "{{SECRET_5b5z4j6gcqvx6vyc3p2t2qdxui}}"
    );

    settings.delete_connection(&first.id).unwrap();
    assert!(credentials.load("LTAI-old").unwrap().is_none());
    assert!(credentials.load("LTAI-new").unwrap().is_some());

    let mut edit = settings.connection(&second.id).unwrap().draft();
    edit.access_key_id = "LTAI-final".to_owned();
    settings
        .update_connection(
            &second.id,
            &edit,
            Some(fake_secret("{{SECRET_5b5z4j6gcqvx6vyc3p2t2qdxui}}")),
        )
        .unwrap();
    assert!(credentials.load("LTAI-new").unwrap().is_none());
    assert!(credentials.load("LTAI-final").unwrap().is_some());
}

#[test]
fn failed_persist_rolls_back_profile_and_secret() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let original = settings
        .create_connection(
            &draft("Original", "LTAI-rollback"),
            Some(fake_secret("{{SECRET_w5u5f5ftdxvvwojqbgqpbvq5ce}}")),
        )
        .unwrap();
    assert_eq!(store.stored().unwrap().connections.len(), 1);

    store.fail_next_save();
    let mut edit = original.draft();
    edit.label = "Edited".to_owned();
    let error = settings
        .update_connection(
            &original.id,
            &edit,
            Some(fake_secret("{{SECRET_7n6m7a6bnzkds7febovp3qh6re}}")),
        )
        .unwrap_err();
    assert!(matches!(error, ConnectionsError::Store(_)));
    assert_eq!(settings.connection(&original.id).unwrap().label, "Original");
    assert_eq!(
        credentials
            .load("LTAI-rollback")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "{{SECRET_w5u5f5ftdxvvwojqbgqpbvq5ce}}"
    );
    assert_eq!(store.stored().unwrap().connections[0].label, "Original");

    let before_preferences = *settings.preferences();
    store.fail_next_save();
    let error = settings
        .set_preferences(Preferences {
            concurrency: 8,
            ..before_preferences
        })
        .unwrap_err();
    assert!(matches!(error, ConnectionsError::Store(_)));
    assert_eq!(settings.preferences(), &before_preferences);

    store.fail_next_save();
    let error = settings
        .create_connection(
            &draft("Rolled back", "LTAI-new-rollback"),
            Some(fake_secret("{{SECRET_rj2b5hwmzqk6lgmpyrcvqgf5ja}}")),
        )
        .unwrap_err();
    assert!(matches!(error, ConnectionsError::Store(_)));
    assert_eq!(settings.connections().len(), 1);
    assert!(credentials.load("LTAI-new-rollback").unwrap().is_none());
    assert_eq!(store.stored().unwrap().connections.len(), 1);

    // A second connection reusing the same AK overwrites one shared secret.
    // Rollback must restore that shared value, not delete it.
    store.fail_next_save();
    let error = settings
        .create_connection(
            &draft("Shared rollback", "LTAI-rollback"),
            Some(fake_secret("{{SECRET_nh7fq7qxpqjzq5ps2wj4n7t3sa}}")),
        )
        .unwrap_err();
    assert!(matches!(error, ConnectionsError::Store(_)));
    assert_eq!(settings.connections().len(), 1);
    assert_eq!(
        credentials
            .load("LTAI-rollback")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "{{SECRET_w5u5f5ftdxvvwojqbgqpbvq5ce}}"
    );
    assert_eq!(store.stored().unwrap().connections.len(), 1);

    store.fail_next_save();
    let error = settings.delete_connection(&original.id).unwrap_err();
    assert!(matches!(error, ConnectionsError::Store(_)));
    assert!(settings.connection(&original.id).is_some());
    assert!(credentials.load("LTAI-rollback").unwrap().is_some());
    assert_eq!(store.stored().unwrap().connections.len(), 1);
}

#[test]
fn invalid_connection_fields_are_reported_without_mutating_or_saving() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let invalid = ConnectionDraft {
        label: "   ".to_owned(),
        access_key_id: "LTAI bad".to_owned(),
        default_region: "cn hangzhou".to_owned(),
        endpoint: EndpointMode::custom("https://user:pass@example.test/path?token=1"),
        transfer_acceleration: false,
        buckets: vec![
            BucketEntry::new("-not-a-bucket", "cn-hangzhou"),
            BucketEntry::new("photos-archive", "cn-hangzhou"),
            BucketEntry::new("photos-archive", "cn-shanghai"),
        ],
    };
    let fields: Vec<&str> = issues(
        settings
            .create_connection(&invalid, Some(fake_secret("never-saved")))
            .unwrap_err(),
    )
    .iter()
    .map(|issue| issue.field)
    .collect();
    assert!(fields.contains(&"label"));
    assert!(fields.contains(&"access_key_id"));
    assert!(fields.contains(&"default_region"));
    assert!(fields.contains(&"endpoint"));
    assert!(fields.contains(&"buckets"));
    assert!(settings.connections().is_empty());
    assert_eq!(store.save_count(), 0);
    assert!(credentials.load("LTAI bad").unwrap().is_none());

    let valid = settings
        .create_connection(&draft("Valid", "LTAI-valid"), None)
        .unwrap();
    let mut edit = valid.draft();
    edit.label.clear();
    let error = settings
        .update_connection(&valid.id, &edit, None)
        .unwrap_err();
    assert!(issues(error).iter().any(|issue| issue.field == "label"));
    assert_eq!(settings.connection(&valid.id).unwrap().label, "Valid");

    let provisional = draft("Provisional", "LTAI-provisional")
        .provisional()
        .unwrap();
    assert_eq!(provisional.provider, Provider::AlibabaOss);
    assert!(settings.connection(&provisional.id).is_none());
    assert!(draft("Provisional", "LTAI-provisional")
        .provisional()
        .is_ok());
}

#[test]
fn preferences_round_trip_and_reject_out_of_range_values() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let preferences = Preferences {
        concurrency: 12,
        part_size_bytes: 16 * 1024 * 1024,
        write_mode: WriteMode::Lifecycle,
        language: LanguagePreference::Zh,
        theme: ThemePreference::Dark,
    };
    settings.set_preferences(preferences).unwrap();
    assert_eq!(settings.preferences(), &preferences);
    assert_eq!(store.stored().unwrap().preferences, preferences);
    assert_eq!(preferences.part_size_mib_text(), "16");

    let reloaded = manager(&store, &credentials);
    assert_eq!(reloaded.preferences(), &preferences);

    let fields: Vec<&str> = issues(
        settings
            .set_preferences(Preferences {
                concurrency: 0,
                part_size_bytes: 1,
                ..preferences
            })
            .unwrap_err(),
    )
    .iter()
    .map(|issue| issue.field)
    .collect();
    assert!(fields.contains(&"concurrency"));
    assert!(fields.contains(&"part_size"));
    assert_eq!(settings.preferences(), &preferences);
}

#[test]
fn favorites_persist_and_are_pruned_with_their_connection() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let connection = settings
        .create_connection(&draft("Personal", "LTAI-favorites"), None)
        .unwrap();
    let id = connection.id.clone();

    assert!(!settings.is_favorite(&id, "photos-archive", "raw/2024"));
    assert!(settings
        .toggle_favorite(&id, "photos-archive", "raw/2024/")
        .unwrap());
    assert!(settings.is_favorite(&id, "photos-archive", "raw/2024"));
    assert_eq!(settings.favorites().len(), 1);
    assert_eq!(settings.favorites()[0].prefix, "raw/2024");
    assert!(manager(&store, &credentials).is_favorite(&id, "photos-archive", "raw/2024"));

    assert!(!settings
        .toggle_favorite(&id, "photos-archive", "raw/2024")
        .unwrap());
    assert!(settings.favorites().is_empty());

    assert!(settings.toggle_favorite(&id, "photos-archive", "").unwrap());
    assert!(settings.is_favorite(&id, "photos-archive", "/"));
    assert_eq!(store.stored().unwrap().favorites.len(), 1);

    let fields: Vec<&str> = issues(
        settings
            .toggle_favorite(&id, "not-configured", "")
            .unwrap_err(),
    )
    .iter()
    .map(|issue| issue.field)
    .collect();
    assert!(fields.contains(&"favorites"));

    settings.delete_connection(&id).unwrap();
    assert!(settings.favorites().is_empty());
    assert!(store.stored().unwrap().favorites.is_empty());
}

#[test]
fn favorite_prefix_normalization_is_idempotent_and_rejects_invalid_prefixes() {
    for prefix in ["", "/", "raw/2024", "raw/2024/", "/ raw 2024 /", "a//b"] {
        let once = normalize_favorite_prefix(prefix);
        assert_eq!(normalize_favorite_prefix(&once), once, "prefix {prefix:?}");
    }
    for prefix in ["/ ../", " .. ", "../", ".", "a/../b", "a/./b", " / . / "] {
        let normalized = normalize_favorite_prefix(prefix);
        assert_eq!(normalize_favorite_prefix(&normalized), normalized);
        let mut issues = Vec::new();
        validate_favorite_prefix(&normalized, None, &mut issues);
        assert_eq!(
            issues.len(),
            1,
            "invalid prefix {prefix:?} normalized to {normalized:?} was accepted"
        );
    }

    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);
    let connection = settings
        .create_connection(&draft("Personal", "LTAI-prefix"), None)
        .unwrap();
    let save_count = store.save_count();
    let error = settings
        .toggle_favorite(&connection.id, "photos-archive", "/ ../")
        .unwrap_err();
    assert!(issues(error).iter().any(|issue| issue.field == "favorites"));
    assert_eq!(store.save_count(), save_count);
    assert!(settings.favorites().is_empty());

    // Interior spaces and repeated slashes are preserved exactly.
    assert!(settings
        .toggle_favorite(&connection.id, "photos-archive", "folder 2024/")
        .unwrap());
    assert_eq!(settings.favorites()[0].prefix, "folder 2024");
    assert!(settings
        .toggle_favorite(&connection.id, "photos-archive", "a//b")
        .unwrap());
    assert!(settings.is_favorite(&connection.id, "photos-archive", "a//b"));
}

#[test]
fn multiple_profiles_and_favorites_round_trip_without_prefix_drift() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("connections.json");
    let credentials = Arc::new(MemoryCredentialStore::new());
    let mut settings = ConnectionSettings::load_file(&path, credentials.clone());

    let first = settings
        .create_connection(&draft("First", "LTAI-fake-first"), None)
        .unwrap();
    let second = settings
        .create_connection(
            &ConnectionDraft {
                buckets: vec![
                    BucketEntry::new("photos-archive", "cn-hangzhou"),
                    BucketEntry::new("studio-archive", "cn-shanghai"),
                ],
                ..draft("Second", "LTAI-fake-second")
            },
            None,
        )
        .unwrap();
    for (id, bucket, prefix) in [
        (&first.id, "photos-archive", "raw/2024/"),
        (&first.id, "photos-archive", "/"),
        (&second.id, "studio-archive", "/ folder 2024 /"),
        (&second.id, "studio-archive", "a//b"),
    ] {
        assert!(settings.toggle_favorite(id, bucket, prefix).unwrap());
    }
    let before = settings.favorites().to_vec();
    assert_eq!(before.len(), 4);
    assert_eq!(before[0].prefix, "raw/2024");
    assert_eq!(before[2].prefix, "folder 2024");

    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("\"prefix\": \"folder 2024\""));
    assert!(!raw.contains("raw/2024/"));

    let reloaded = ConnectionSettings::load_file(&path, credentials);
    assert_eq!(reloaded.load_outcome(), &LoadOutcome::Loaded);
    assert_eq!(reloaded.connections().len(), 2);
    assert_eq!(reloaded.favorites(), before.as_slice());
    for favorite in &before {
        assert!(reloaded.is_favorite(&favorite.connection_id, &favorite.bucket, &favorite.prefix));
    }
}

#[test]
fn secrets_are_supplied_separately_and_empty_secrets_are_rejected() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let connection = settings
        .create_connection(&draft("No secret yet", "LTAI-separate"), None)
        .unwrap();
    assert!(!settings.credential_present("LTAI-separate").unwrap());

    let error = settings
        .update_connection(
            &connection.id,
            &connection.draft(),
            Some(fake_secret("   ")),
        )
        .unwrap_err();
    assert!(matches!(error, ConnectionsError::EmptySecret));
    assert!(!settings.credential_present("LTAI-separate").unwrap());

    settings
        .update_connection(
            &connection.id,
            &connection.draft(),
            Some(fake_secret("{{SECRET_pjq2r5rhmbvp7t2gn6h6w6ysaa}}")),
        )
        .unwrap();
    assert!(settings.credential_present("LTAI-separate").unwrap());

    let mut edit = connection.draft();
    edit.label = "Renamed without secret".to_owned();
    settings
        .update_connection(&connection.id, &edit, None)
        .unwrap();
    assert_eq!(
        credentials
            .load("LTAI-separate")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "{{SECRET_pjq2r5rhmbvp7t2gn6h6w6ysaa}}"
    );
    assert!(!format!("{:?}", settings.profile()).contains("pjq2r5rhmbvp7t2gn6h6w6ysaa"));
}

#[test]
fn cleanup_failures_are_reported_after_the_profile_change_is_saved() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    let connection = settings
        .create_connection(
            &draft("Cleanup", "LTAI-cleanup"),
            Some(fake_secret("{{SECRET_2qlnqkzkf5vqm5ft72jsf6n4qe}}")),
        )
        .unwrap();
    credentials.fail_delete.store(true, Ordering::SeqCst);
    let deleted = settings.delete_connection(&connection.id).unwrap();
    assert_eq!(deleted.removed.id, connection.id);
    assert_eq!(deleted.warnings.len(), 1);
    assert!(deleted.warnings[0].contains("could not be removed"));
    assert!(settings.connections().is_empty());
    assert!(store.stored().unwrap().connections.is_empty());
    // The failed keychain deletion is visible to the operator rather than
    // pretending the secret is gone.
    assert!(credentials.load("LTAI-cleanup").unwrap().is_some());
}

#[test]
fn credential_save_failure_does_not_change_the_profile() {
    let store = MemoryProfileStore::default();
    let credentials = Arc::new(TestCredentialStore::default());
    let mut settings = manager(&store, &credentials);

    credentials.fail_save.store(true, Ordering::SeqCst);
    let error = settings
        .create_connection(
            &draft("Credential failure", "LTAI-save-fail"),
            Some(fake_secret("{{SECRET_q5nzbrlqpnwqzgpxs6d3ckej2e}}")),
        )
        .unwrap_err();
    assert!(matches!(error, ConnectionsError::Credential(_)));
    assert!(settings.connections().is_empty());
    assert_eq!(store.save_count(), 0);
}

#[test]
fn endpoint_modes_validate_and_prefer_acceleration_then_custom_then_region() {
    let mut connection = settings_connection();
    assert_eq!(connection.endpoint_host(), "oss-cn-hangzhou.aliyuncs.com");

    connection.endpoint = EndpointMode::custom("oss-cn-shanghai.aliyuncs.com");
    assert_eq!(connection.endpoint_host(), "oss-cn-shanghai.aliyuncs.com");

    let mut draft = connection.draft();
    draft.endpoint = EndpointMode::custom("https://oss-cn-shanghai.aliyuncs.com");
    assert!(draft.validate().is_ok());
    draft.endpoint = EndpointMode::custom("oss-cn-shanghai.aliyuncs.com/objects");
    assert!(draft.validate().is_err());
    draft.endpoint = EndpointMode::custom("ftp://oss-cn-shanghai.aliyuncs.com");
    assert!(draft.validate().is_err());
    draft.endpoint = EndpointMode::custom("oss-access:secret@example.test");
    assert!(draft.validate().is_err());
    draft.endpoint = EndpointMode::custom("127.0.0.1:9000");
    assert!(draft.validate().is_ok());

    let mut custom = settings_connection();
    custom.endpoint = EndpointMode::custom("oss-cn-shanghai.aliyuncs.com");
    let json = serde_json::to_string(&custom).unwrap();
    assert!(json.contains("\"mode\":\"custom\""));
    assert!(json.contains("\"endpoint\":\"oss-cn-shanghai.aliyuncs.com\""));
    let decoded: Connection = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.endpoint, custom.endpoint);

    let other_region = BucketEntry::new("photos-archive", "ap-southeast-1");
    let automatic = settings_connection();
    assert_eq!(
        automatic.bucket_endpoint_host(&other_region),
        "oss-ap-southeast-1.aliyuncs.com"
    );
    // A custom endpoint is connection-scoped; the bucket region only matters
    // for the automatic form.
    assert_eq!(
        custom.bucket_endpoint_host(&other_region),
        "oss-cn-shanghai.aliyuncs.com"
    );

    connection.transfer_acceleration = true;
    assert_eq!(connection.endpoint_host(), ACCELERATED_ENDPOINT);
    assert_eq!(
        connection.bucket_endpoint_host(&other_region),
        ACCELERATED_ENDPOINT
    );
}

#[test]
fn endpoint_validation_accepts_well_formed_authorities_and_rejects_bad_hosts_and_ports() {
    for endpoint in [
        "oss-cn-hangzhou.aliyuncs.com",
        "https://oss-cn-hangzhou.aliyuncs.com",
        "http://127.0.0.1:9000",
        "127.0.0.1:9000",
        "localhost",
        "localhost:9000",
        "proxy.example.test:443",
        "proxy.example.test:65535",
        "proxy.example.test.",
        "192.0.2.10",
        "[::1]",
        "[::1]:9000",
        "[2001:db8::1]",
        "http://[::1]:9000",
        "::1",
        "2001:db8::1",
    ] {
        let mut draft = draft("Endpoint", "LTAI-endpoint");
        draft.endpoint = EndpointMode::custom(endpoint);
        assert_eq!(
            draft.validate(),
            Ok(()),
            "endpoint {endpoint:?} should be accepted"
        );
    }

    for endpoint in [
        "example.test:65536",
        "http://example.test:65536",
        "[bad]",
        "[::1]:65536",
        "[::1]extra",
        "[::1",
        "example.test:",
        "example.test:0",
        ":9000",
        "user@example.test",
        "https://user:password@example.test/path?Signature=value",
        "example.test/path",
        "example.test?query=1",
        "example.test#fragment",
        "ftp://example.test",
        "999.1.1.1",
        "example..test",
        "-example.test",
        "example.test-",
    ] {
        let mut draft = draft("Endpoint", "LTAI-endpoint");
        draft.endpoint = EndpointMode::custom(endpoint);
        let error = draft.validate().unwrap_err();
        assert!(
            error.iter().any(|issue| issue.field == "endpoint"),
            "endpoint {endpoint:?} should be rejected"
        );
        assert!(
            !error.iter().any(|issue| issue.message.contains(endpoint)),
            "endpoint {endpoint:?} leaked into its validation message"
        );
    }
}

#[test]
fn debug_and_store_errors_never_render_an_unvalidated_endpoint_or_secret() {
    let sensitive = "https://user:pass@example.test/object?Signature=SIGNED-QUERY-SENTINEL";
    let endpoint = EndpointMode::custom(sensitive);
    let rendered = format!("{endpoint:?}");
    assert!(rendered.contains("<redacted>"));
    assert!(!rendered.contains("example.test"));
    assert!(!rendered.contains("SIGNED-QUERY-SENTINEL"));
    let saved = EndpointMode::custom("oss-cn-hangzhou.aliyuncs.com");
    assert!(!format!("{saved:?}").contains("oss-cn-hangzhou"));

    let mut connection = settings_connection();
    connection.endpoint = endpoint;
    let rendered = format!("{connection:?}");
    assert!(!rendered.contains("example.test"));
    assert!(!rendered.contains("SIGNED-QUERY-SENTINEL"));

    let mut draft = connection.draft();
    draft.label = "Debug".to_owned();
    let rendered = format!("{draft:?}");
    assert!(!rendered.contains("example.test"));
    assert!(!rendered.contains("SIGNED-QUERY-SENTINEL"));
    let error = draft.validate().unwrap_err();
    assert!(error
        .iter()
        .all(|issue| !issue.message.contains("SIGNED-QUERY-SENTINEL")));

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("connections.json");
    let raw = format!(
        concat!(
            "{{",
            "\"profile_version\":1,",
            "\"connections\":[{{",
            "\"id\":\"conn-serde\",\"label\":\"Malformed\",",
            "\"provider\":\"alibaba_oss\",\"access_key_id\":\"LTAI-fake\",",
            "\"default_region\":\"cn-hangzhou\",",
            "\"endpoint\":{{\"mode\":\"{sensitive}\",\"endpoint\":\"example.test\"}},",
            "\"transfer_acceleration\":false,\"buckets\":[]}}],",
            "\"preferences\":{{\"concurrency\":4,\"part_size_bytes\":8388608,",
            "\"write_mode\":\"standard_verified_then_convert\",",
            "\"language\":\"system\",\"theme\":\"system\"}},",
            "\"favorites\":[]",
            "}}"
        ),
        sensitive = sensitive
    );
    std::fs::write(&path, &raw).unwrap();
    let store_error = FileConnectionsStore::new(&path).load().unwrap_err();
    let rendered = store_error.to_string();
    assert!(rendered.contains("data"));
    assert!(rendered.contains("line 1"));
    assert!(rendered.contains("column"));
    assert!(!rendered.contains("SIGNED-QUERY-SENTINEL"));
    assert!(!format!("{store_error:?}").contains("SIGNED-QUERY-SENTINEL"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);

    let settings = ConnectionSettings::load_file(&path, Arc::new(MemoryCredentialStore::new()));
    let reason = settings
        .load_outcome()
        .reset_reason()
        .expect("a malformed profile must reset");
    assert!(reason.contains("line"));
    assert!(!reason.contains("SIGNED-QUERY-SENTINEL"));
    assert!(settings.connections().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
}

fn settings_connection() -> Connection {
    Connection {
        id: ConnectionId::from_stored("conn-static").unwrap(),
        label: "Static".to_owned(),
        provider: Provider::AlibabaOss,
        access_key_id: "LTAI-static".to_owned(),
        default_region: "cn-hangzhou".to_owned(),
        endpoint: EndpointMode::Auto,
        transfer_acceleration: false,
        buckets: vec![BucketEntry::new("photos-archive", "cn-hangzhou")],
    }
}
