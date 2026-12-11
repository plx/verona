//! Scoped keyring entries and metadata queries (#164).

use std::collections::HashMap;

use super::StoreError;
use crate::secret::ApiKey;
use keyring::v1::{Entry, Error};

pub(super) trait Native: Send + Sync {
    fn service_available(&self) -> bool;
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), StoreError>;
    fn get(&self, service: &str, name: &str) -> Result<Option<ApiKey>, StoreError>;
    fn names(&self, service: &str) -> Result<Vec<String>, StoreError>;
    fn remove(&self, service: &str, name: &str) -> Result<bool, StoreError>;
}

pub(super) struct System;

fn entry(service: &str, name: &str) -> Result<Entry, StoreError> {
    Entry::new(service, name).map_err(|_| StoreError::Keychain)
}

impl Native for System {
    fn service_available(&self) -> bool {
        // Initialization opens a service session. A locked collection is handled by
        // the actual credential operation and never triggers a storage downgrade.
        Entry::store_status().is_ok()
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), StoreError> {
        entry(service, name)?
            .set_password(value)
            .map_err(|_| StoreError::Keychain)
    }

    fn get(&self, service: &str, name: &str) -> Result<Option<ApiKey>, StoreError> {
        match entry(service, name)?.get_password() {
            Ok(value) => Ok(Some(ApiKey::new(value))),
            Err(Error::NoEntry) => Ok(None),
            Err(_) => Err(StoreError::Keychain),
        }
    }

    fn names(&self, service: &str) -> Result<Vec<String>, StoreError> {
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
                Ok(name)
            })
            .collect()
    }

    fn remove(&self, service: &str, name: &str) -> Result<bool, StoreError> {
        match entry(service, name)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(Error::NoEntry) => Ok(false),
            Err(_) => Err(StoreError::Keychain),
        }
    }
}
