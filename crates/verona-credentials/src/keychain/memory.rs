//! Isolated native vault fixture for credential and MCP integration tests (#233).

use std::{
    collections::BTreeMap,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::{CredentialName, KeychainFailure, Native, Secret, StoreError};

/// Each value by its service and name.
type Entries = BTreeMap<(String, CredentialName), Secret>;

#[derive(Default)]
pub(super) struct Memory {
    entries: Mutex<Entries>,
    pub(super) reads: AtomicUsize,
    pub(super) locked: AtomicBool,
    pub(super) service_absent: AtomicBool,
    /// Whether it cannot tell if there is a service.
    pub(super) probe_fails: AtomicBool,
}

impl Memory {
    #[expect(
        clippy::map_err_ignore,
        reason = "the poison error says only that another test thread panicked"
    )]
    fn entries(&self) -> Result<MutexGuard<'_, Entries>, StoreError> {
        self.entries
            .lock()
            .map_err(|_| StoreError::Keychain(KeychainFailure::Platform))
    }
}

impl Native for Memory {
    fn service_available(&self) -> Result<bool, StoreError> {
        if self.probe_fails.load(Ordering::SeqCst) {
            return Err(StoreError::Keychain(KeychainFailure::Platform));
        }
        Ok(!self.service_absent.load(Ordering::SeqCst))
    }

    fn set(&self, service: &str, name: &CredentialName, value: &Secret) -> Result<(), StoreError> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(StoreError::Keychain(KeychainFailure::NoAccess));
        }
        self.entries()?
            .insert((service.into(), name.clone()), value.clone());
        Ok(())
    }

    fn get(&self, service: &str, name: &CredentialName) -> Result<Option<Secret>, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .entries()?
            .get(&(service.into(), name.clone()))
            .cloned())
    }

    fn names(&self, service: &str) -> Result<Vec<CredentialName>, StoreError> {
        Ok(self
            .entries()?
            .keys()
            .filter(|(s, _)| s == service)
            .map(|(_, n)| n.clone())
            .collect())
    }

    fn remove(&self, service: &str, name: &CredentialName) -> Result<bool, StoreError> {
        Ok(self
            .entries()?
            .remove(&(service.into(), name.clone()))
            .is_some())
    }
}
