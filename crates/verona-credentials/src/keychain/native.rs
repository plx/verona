//! Scoped keyring entries and metadata queries (#164). Names and values are
//! typed, so a secret never travels as a bare `&str` beside the service and
//! the name (#775).

use std::collections::HashMap;

use super::{CredentialName, StoreError};
use keyring::v1::{Entry, Error};
use verona_types::secret::{ExposeSecret, Secret};

pub(super) trait Native: Send + Sync {
    fn service_available(&self) -> bool;
    fn set(&self, service: &str, name: &CredentialName, value: &Secret) -> Result<(), StoreError>;
    fn get(&self, service: &str, name: &CredentialName) -> Result<Option<Secret>, StoreError>;
    /// The names stored under `service`. A name that is not a valid
    /// [`CredentialName`] is [`StoreError::Name`].
    fn names(&self, service: &str) -> Result<Vec<CredentialName>, StoreError>;
    fn remove(&self, service: &str, name: &CredentialName) -> Result<bool, StoreError>;
}

pub(super) struct System;

fn entry(service: &str, name: &CredentialName) -> Result<Entry, StoreError> {
    Entry::new(service, name.as_str()).map_err(|_| StoreError::Keychain)
}

impl Native for System {
    fn service_available(&self) -> bool {
        // Initialization opens a service session. A locked collection is handled by
        // the actual credential operation and never triggers a storage downgrade.
        Entry::store_status().is_ok()
    }

    fn set(&self, service: &str, name: &CredentialName, value: &Secret) -> Result<(), StoreError> {
        entry(service, name)?
            .set_password(value.expose_secret())
            .map_err(|_| StoreError::Keychain)
    }

    fn get(&self, service: &str, name: &CredentialName) -> Result<Option<Secret>, StoreError> {
        match entry(service, name)?.get_password() {
            Ok(value) => Ok(Some(Secret::new(value))),
            Err(Error::NoEntry) => Ok(None),
            Err(_) => Err(StoreError::Keychain),
        }
    }

    fn names(&self, service: &str) -> Result<Vec<CredentialName>, StoreError> {
        Entry::store_status()
            .as_ref()
            .map_err(|_| StoreError::Keychain)?;
        let entries = keyring_core::Entry::search(&HashMap::from([("service", service)]))
            .map_err(|_| StoreError::Keychain)?;
        entries
            .into_iter()
            .map(|entry| {
                let (found, name) = entry.get_specifiers().ok_or(StoreError::Keychain)?;
                if found != service {
                    return Err(StoreError::Keychain);
                }
                Ok(CredentialName::new(name)?)
            })
            .collect()
    }

    fn remove(&self, service: &str, name: &CredentialName) -> Result<bool, StoreError> {
        match entry(service, name)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(Error::NoEntry) => Ok(false),
            Err(_) => Err(StoreError::Keychain),
        }
    }
}
