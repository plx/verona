//! Scoped keyring entries and metadata queries (#164). Names and values are
//! typed, so a secret never travels as a bare `&str` beside the service and
//! the name (#775). Bind the platform stores directly (#1648).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

use super::{CredentialName, KeychainFailure, StoreError};
use keyring_core::{CredentialStore as NativeStore, Entry, Error};
use verona_types::secret::{ExposeSecret, Secret};

pub(super) trait Native: Send + Sync {
    /// Whether this host has a keychain service. An error means that the
    /// question has no answer, as when the session bus hangs up.
    fn service_available(&self) -> Result<bool, StoreError>;
    fn set(&self, service: &str, name: &CredentialName, value: &Secret) -> Result<(), StoreError>;
    fn get(&self, service: &str, name: &CredentialName) -> Result<Option<Secret>, StoreError>;
    /// The names stored under `service`. A name that is not a valid
    /// [`CredentialName`] is [`StoreError::Name`].
    fn names(&self, service: &str) -> Result<Vec<CredentialName>, StoreError>;
    fn remove(&self, service: &str, name: &CredentialName) -> Result<bool, StoreError>;
}

pub(super) struct System;

/// The kind of `error`, without its payload.
fn failure(error: &Error) -> StoreError {
    StoreError::Keychain(failure_kind(error))
}

fn failure_kind(error: &Error) -> KeychainFailure {
    match error {
        #[cfg(target_os = "linux")]
        Error::PlatformFailure(cause) if linux::lacks_secret_service(&**cause) => {
            KeychainFailure::NoStore
        }
        Error::PlatformFailure(_) => KeychainFailure::Platform,
        Error::NoStorageAccess(_) => KeychainFailure::NoAccess,
        Error::NoEntry => KeychainFailure::NoEntry,
        Error::BadEncoding(_) => KeychainFailure::BadEncoding,
        Error::BadDataFormat(..) => KeychainFailure::BadDataFormat,
        Error::BadStoreFormat(_) => KeychainFailure::BadStoreFormat,
        Error::TooLong(..) => KeychainFailure::TooLong,
        Error::Invalid(..) => KeychainFailure::Invalid,
        Error::Ambiguous(_) => KeychainFailure::Ambiguous,
        Error::NoDefaultStore => KeychainFailure::NoStore,
        Error::NotSupportedByStore(_) => KeychainFailure::NotSupported,
        // The enum is non-exhaustive. A new variant stays an error of an
        // unknown kind, which never chooses the file backend.
        _ => KeychainFailure::Other,
    }
}

/// Keep the stores and supported platforms of keyring's v1 adapter.
fn platform_store() -> keyring_core::Result<Arc<NativeStore>> {
    cfg_select! {
        target_os = "macos" => Ok(apple_native_keyring_store::keychain::Store::new()?),
        target_os = "windows" => Ok(windows_native_keyring_store::Store::new()?),
        all(unix, not(any(target_os = "ios", target_os = "android"))) => {
            Ok(zbus_secret_service_keyring_store::Store::new()?)
        }
        _ => Err(Error::Invalid("platform".into(), "unsupported".into())),
    }
}

/// Initialize once, even on failure. Cache only the kind of a failed probe.
fn open() -> Result<&'static Arc<NativeStore>, StoreError> {
    static STORE: LazyLock<Result<Arc<NativeStore>, KeychainFailure>> =
        LazyLock::new(|| platform_store().map_err(|error| failure_kind(&error)));
    STORE.as_ref().map_err(|kind| StoreError::Keychain(*kind))
}

fn entry(service: &str, name: &CredentialName) -> Result<Entry, StoreError> {
    let store = open()?;
    if cfg!(all(unix, not(target_os = "macos"))) {
        // The v1 Secret Service store wrote passwords as binary items. Keep
        // that type on new entries and updates, including in KDE Wallet.
        let modifiers = HashMap::from([("password-content-type", "application/octet-stream")]);
        Entry::new_in_store_with_modifiers(store, service, name.as_str(), &modifiers)
    } else {
        Entry::new_in_store(store, service, name.as_str())
    }
    .map_err(|error| failure(&error))
}

impl Native for System {
    fn service_available(&self) -> Result<bool, StoreError> {
        // Initialization opens a service session. A locked collection is handled by
        // the actual credential operation and never triggers a storage downgrade.
        match open() {
            Ok(_) => Ok(true),
            Err(StoreError::Keychain(KeychainFailure::NoStore)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn set(&self, service: &str, name: &CredentialName, value: &Secret) -> Result<(), StoreError> {
        entry(service, name)?
            .set_password(value.expose_secret())
            .map_err(|error| failure(&error))
    }

    fn get(&self, service: &str, name: &CredentialName) -> Result<Option<Secret>, StoreError> {
        match entry(service, name)?.get_password() {
            Ok(value) => Ok(Some(Secret::new(value))),
            Err(Error::NoEntry) => Ok(None),
            Err(error) => Err(failure(&error)),
        }
    }

    fn names(&self, service: &str) -> Result<Vec<CredentialName>, StoreError> {
        const MISMATCH: StoreError = StoreError::Keychain(KeychainFailure::ServiceMismatch);
        let entries = Entry::search_in_store(open()?, &HashMap::from([("service", service)]))
            .map_err(|error| failure(&error))?;
        entries
            .into_iter()
            .map(|entry| {
                let (found, name) = entry.get_specifiers().ok_or(MISMATCH)?;
                if found != service {
                    return Err(MISMATCH);
                }
                Ok(CredentialName::new(name)?)
            })
            .collect()
    }

    fn remove(&self, service: &str, name: &CredentialName) -> Result<bool, StoreError> {
        match entry(service, name)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(Error::NoEntry) => Ok(false),
            Err(error) => Err(failure(&error)),
        }
    }
}
