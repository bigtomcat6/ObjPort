// SPDX-License-Identifier: Apache-2.0
//! Credential storage boundary.
//!
//! Only the secret access key is stored here. The non-secret access key ID is
//! persisted by [`crate::settings`]. The production implementation calls the
//! macOS Security framework directly (no `security` command, no argv, no
//! logging). Unit tests use the in-memory implementation only.

use std::fmt;

use thiserror::Error;
use zeroize::Zeroizing;

/// A secret string that is zeroized on drop and never exposed through `Debug`
/// or `Display`.
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// Expose the secret for the short-lived credential hand-off to the
    /// transfer adapter. Do not log, format, or persist the returned value.
    pub fn expose_secret(&self) -> &str {
        self.0.as_str()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretString(<redacted>)")
    }
}

/// A complete credential pair passed to the transfer adapter. The value is
/// moved, not cloned, and its `Debug` output is fully redacted.
pub struct AccessCredentials {
    pub access_key_id: String,
    pub secret_access_key: SecretString,
}

impl AccessCredentials {
    pub fn new(access_key_id: impl Into<String>, secret_access_key: SecretString) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key,
        }
    }
}

impl fmt::Debug for AccessCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccessCredentials")
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("macOS Keychain returned OSStatus {0}")]
    Keychain(i32),
    #[error("the stored credential is not valid UTF-8")]
    InvalidData,
    #[error("no secret access key is saved")]
    Missing,
    #[error("the credential store is not available on this platform")]
    Unsupported,
    #[error("credential store lock is poisoned")]
    Poisoned,
}

pub trait CredentialStore: Send + Sync + 'static {
    fn load(&self, access_key_id: &str) -> Result<Option<SecretString>, CredentialError>;
    fn save(&self, access_key_id: &str, secret: &SecretString) -> Result<(), CredentialError>;
    /// Returns `true` if an item existed and was deleted.
    fn delete(&self, access_key_id: &str) -> Result<bool, CredentialError>;
    /// Cheap, non-interactive probe used before any Keychain read. It must not
    /// prompt and must not create an item.
    fn is_available(&self) -> bool;
    fn backend_name(&self) -> &'static str;
}

#[cfg(target_os = "macos")]
pub mod macos {
    use super::{CredentialError, CredentialStore, SecretString};
    use security_framework::passwords::{
        delete_generic_password, generic_password, set_generic_password, PasswordOptions,
    };

    // The account is the AccessKey ID, not a separately written binding.
    // A new service namespace never reads the old shared/split entries.
    const SERVICE: &str = "com.objport.app.oss-access-key";
    // errSecItemNotFound from Security/SecBase.h.
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    fn read_text(service: &str, account: &str) -> Result<Option<String>, CredentialError> {
        let options = PasswordOptions::new_generic_password(service, account);
        match generic_password(options) {
            Ok(bytes) => {
                let bytes = zeroize::Zeroizing::new(bytes);
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| CredentialError::InvalidData)?
                    .to_owned();
                Ok(Some(text))
            }
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(CredentialError::Keychain(error.code())),
        }
    }

    /// Direct Security framework generic-password storage.
    pub struct KeychainCredentialStore;

    impl Default for KeychainCredentialStore {
        fn default() -> Self {
            Self::new()
        }
    }

    impl KeychainCredentialStore {
        pub fn new() -> Self {
            Self
        }
    }

    impl CredentialStore for KeychainCredentialStore {
        fn load(&self, access_key_id: &str) -> Result<Option<SecretString>, CredentialError> {
            Ok(read_text(SERVICE, access_key_id)?.map(SecretString::new))
        }

        fn save(&self, access_key_id: &str, secret: &SecretString) -> Result<(), CredentialError> {
            set_generic_password(SERVICE, access_key_id, secret.expose_secret().as_bytes())
                .map_err(|error| CredentialError::Keychain(error.code()))
        }

        fn delete(&self, access_key_id: &str) -> Result<bool, CredentialError> {
            match delete_generic_password(SERVICE, access_key_id) {
                Ok(()) => Ok(true),
                Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(false),
                Err(error) => Err(CredentialError::Keychain(error.code())),
            }
        }

        fn is_available(&self) -> bool {
            // Security framework is linked and generic-password storage is
            // supported on every supported macOS version. This probe performs
            // no Keychain query, so it cannot prompt.
            true
        }

        fn backend_name(&self) -> &'static str {
            "macOS Keychain"
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub struct UnsupportedCredentialStore;

#[cfg(not(target_os = "macos"))]
impl CredentialStore for UnsupportedCredentialStore {
    fn load(&self, _access_key_id: &str) -> Result<Option<SecretString>, CredentialError> {
        Err(CredentialError::Unsupported)
    }

    fn save(&self, _access_key_id: &str, _secret: &SecretString) -> Result<(), CredentialError> {
        Err(CredentialError::Unsupported)
    }

    fn delete(&self, _access_key_id: &str) -> Result<bool, CredentialError> {
        Err(CredentialError::Unsupported)
    }

    fn is_available(&self) -> bool {
        false
    }

    fn backend_name(&self) -> &'static str {
        "Unsupported platform"
    }
}

/// Test-only in-memory store. Production code never constructs it.
#[cfg(test)]
pub mod memory {
    use super::{CredentialError, CredentialStore, SecretString};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use zeroize::Zeroizing;

    #[derive(Default)]
    pub struct MemoryCredentialStore {
        secrets: Mutex<BTreeMap<String, Zeroizing<String>>>,
    }

    impl MemoryCredentialStore {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl CredentialStore for MemoryCredentialStore {
        fn load(&self, access_key_id: &str) -> Result<Option<SecretString>, CredentialError> {
            let guard = self.secrets.lock().map_err(|_| CredentialError::Poisoned)?;
            Ok(guard
                .get(access_key_id)
                .map(|secret| SecretString::new(secret.as_str())))
        }

        fn save(&self, access_key_id: &str, secret: &SecretString) -> Result<(), CredentialError> {
            let mut guard = self.secrets.lock().map_err(|_| CredentialError::Poisoned)?;
            guard.insert(
                access_key_id.to_owned(),
                Zeroizing::new(secret.expose_secret().to_owned()),
            );
            Ok(())
        }

        fn delete(&self, access_key_id: &str) -> Result<bool, CredentialError> {
            let mut guard = self.secrets.lock().map_err(|_| CredentialError::Poisoned)?;
            Ok(guard.remove(access_key_id).is_some())
        }

        fn is_available(&self) -> bool {
            true
        }

        fn backend_name(&self) -> &'static str {
            "In-memory credential store"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_store() -> memory::MemoryCredentialStore {
        memory::MemoryCredentialStore::new()
    }

    #[test]
    fn memory_store_round_trip_overwrite_and_delete() {
        let store = memory_store();
        assert!(store.load("key").unwrap().is_none());

        store
            .save("key", &SecretString::new("first-secret"))
            .unwrap();
        assert_eq!(
            store.load("key").unwrap().unwrap().expose_secret(),
            "first-secret"
        );

        store
            .save("key", &SecretString::new("second-secret"))
            .unwrap();
        assert_eq!(
            store.load("key").unwrap().unwrap().expose_secret(),
            "second-secret"
        );

        assert!(store.delete("key").unwrap());
        assert!(store.load("key").unwrap().is_none());
        assert!(!store.delete("key").unwrap());
    }

    #[test]
    fn secret_and_credentials_debug_are_redacted() {
        let secret = SecretString::new("super-secret-value");
        let rendered = format!("{secret:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("super-secret-value"));

        let credentials = AccessCredentials::new("LTAI-example", secret);
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("LTAI-example"));
        assert!(!rendered.contains("super-secret-value"));
    }

    #[test]
    fn availability_probe_is_non_interactive() {
        let store = memory_store();
        assert!(store.is_available());
        assert_eq!(store.backend_name(), "In-memory credential store");
    }

    #[test]
    fn memory_store_isolated_between_instances() {
        let first = memory_store();
        let second = memory_store();
        first.save("key", &SecretString::new("one")).unwrap();
        assert!(second.load("key").unwrap().is_none());
    }

    #[test]
    fn escalation_secrets_are_isolated_by_requested_key_id() {
        let store = memory_store();
        store
            .save("first", &SecretString::new("first-fake"))
            .unwrap();
        store
            .save("second", &SecretString::new("second-fake"))
            .unwrap();
        for (id, expected) in [("first", "first-fake"), ("second", "second-fake")] {
            let loaded = crate::AppModel::load_bound_credentials(&store, id).unwrap();
            assert_eq!(loaded.access_key_id, id);
            assert_eq!(loaded.secret_access_key.expose_secret(), expected);
        }
        assert!(crate::AppModel::load_bound_credentials(&store, "unknown").is_err());
    }
}
