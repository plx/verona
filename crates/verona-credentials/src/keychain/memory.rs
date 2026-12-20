//! Isolated native vault fixture for credential and MCP integration tests (#233).

use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::{CredentialName, Native, Secret, StoreError};

#[derive(Default)]
pub(super) struct Memory {
    entries: Mutex<BTreeMap<(String, CredentialName), Secret>>,
    pub(super) reads: AtomicUsize,
    pub(super) locked: AtomicBool,
    pub(super) service_absent: AtomicBool,
}

impl Native for Memory {
    fn service_available(&self) -> bool {
        !self.service_absent.load(Ordering::SeqCst)
    }

    fn set(&self, service: &str, name: &CredentialName, value: &Secret) -> Result<(), StoreError> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(StoreError::Keychain);
        }
        self.entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .insert((service.into(), name.clone()), value.clone());
        Ok(())
    }

    fn get(&self, service: &str, name: &CredentialName) -> Result<Option<Secret>, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .get(&(service.into(), name.clone()))
            .cloned())
    }

    fn names(&self, service: &str) -> Result<Vec<CredentialName>, StoreError> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .keys()
            .filter(|(s, _)| s == service)
            .map(|(_, n)| n.clone())
            .collect())
    }

    fn remove(&self, service: &str, name: &CredentialName) -> Result<bool, StoreError> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .remove(&(service.into(), name.clone()))
            .is_some())
    }
}
