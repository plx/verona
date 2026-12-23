//! Scoped keyring entries and metadata queries (#164). Names and values are
//! typed, so a secret never travels as a bare `&str` beside the service and
//! the name (#775).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use super::{CredentialName, KeychainFailure, StoreError};
use keyring::v1::{Entry, Error};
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
    StoreError::Keychain(match error {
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
    })
}

/// Opens the platform's credential store, once per process. [`Entry::new`]
/// does this too, but hides why it failed.
fn open() -> Result<(), StoreError> {
    match Entry::store_status() {
        Ok(()) => Ok(()),
        Err(error) => Err(failure(error)),
    }
}

fn entry(service: &str, name: &CredentialName) -> Result<Entry, StoreError> {
    open()?;
    Entry::new(service, name.as_str()).map_err(|error| failure(&error))
}

impl Native for System {
    fn service_available(&self) -> Result<bool, StoreError> {
        // Initialization opens a service session. A locked collection is handled by
        // the actual credential operation and never triggers a storage downgrade.
        match open() {
            Ok(()) => Ok(true),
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
        open()?;
        let entries = keyring_core::Entry::search(&HashMap::from([("service", service)]))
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
