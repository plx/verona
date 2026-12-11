//! Isolated native vault fixture for credential and MCP integration tests (#233).

use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::{ApiKey, Native, StoreError};

#[derive(Default)]
pub(super) struct Memory {
    entries: Mutex<BTreeMap<(String, String), ApiKey>>,
    pub(super) reads: AtomicUsize,
    pub(super) locked: AtomicBool,
    pub(super) service_absent: AtomicBool,
}

impl Native for Memory {
    fn service_available(&self) -> bool {
        !self.service_absent.load(Ordering::SeqCst)
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), StoreError> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(StoreError::Keychain);
        }
        self.entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .insert((service.into(), name.into()), ApiKey::new(value));
        Ok(())
    }

    fn get(&self, service: &str, name: &str) -> Result<Option<ApiKey>, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .get(&(service.into(), name.into()))
            .cloned())
    }

    fn names(&self, service: &str) -> Result<Vec<String>, StoreError> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .keys()
            .filter(|(s, _)| s == service)
            .map(|(_, n)| n.clone())
            .collect())
    }

    fn remove(&self, service: &str, name: &str) -> Result<bool, StoreError> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| StoreError::Keychain)?
            .remove(&(service.into(), name.into()))
            .is_some())
    }
}
