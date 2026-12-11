//! Keychain and headless storage regressions using synthetic credentials (#164).

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::*;
use crate::resolve::{CredentialResolver, CredentialsConfig, KeySource, ProviderCredentials};
use proptest::prelude::*;
use tempfile::TempDir;

#[derive(Default)]
pub(super) struct Memory {
    entries: Mutex<BTreeMap<(String, String), ApiKey>>,
    reads: AtomicUsize,
    locked: AtomicBool,
    service_absent: AtomicBool,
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
            .unwrap()
            .insert((service.into(), name.into()), ApiKey::new(value));
        Ok(())
    }

    fn get(&self, service: &str, name: &str) -> Result<Option<ApiKey>, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(service.into(), name.into()))
            .cloned())
    }

    fn names(&self, service: &str) -> Result<Vec<String>, StoreError> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .keys()
            .filter(|(s, _)| s == service)
            .map(|(_, n)| n.clone())
            .collect())
    }

    fn remove(&self, service: &str, name: &str) -> Result<bool, StoreError> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .remove(&(service.into(), name.into()))
            .is_some())
    }
}

fn store(temp: &TempDir, native: &Arc<Memory>, files: bool) -> CredentialStore {
    CredentialStore {
        directory: temp.path().join("credentials"),
        native: native.clone(),
        platform: if files {
            native.service_absent.store(true, Ordering::SeqCst);
            Platform::LinuxHeadless
        } else {
            Platform::LinuxDesktop
        },
    }
}

#[test]
fn native_list_reads_only_scoped_names_and_failed_keychain_never_downgrades() {
    let (home, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let native = Arc::new(Memory::default());
    let a = store(&home, &native, false);
    let b = store(&other, &native, false);
    assert_eq!(a.get("model").unwrap().map(|k| k.to_string()), None);
    assert_eq!(a.list().unwrap(), Vec::<String>::new());
    assert!(!a.directory.exists());
    a.add("model", &ApiKey::new(" first-token ")).unwrap();
    b.add("model", &ApiKey::new("second-token")).unwrap();
    b.add("assistant", &ApiKey::new("third-token")).unwrap();
    assert_eq!(a.list().unwrap(), ["model"]);
    assert_eq!(b.list().unwrap(), ["assistant", "model"]);
    assert_eq!(native.reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        a.get("model").unwrap().unwrap().expose_secret(),
        "first-token"
    );
    assert!(a.remove("model").unwrap());
    assert!(!a.remove("model").unwrap());
    assert_eq!(
        b.get("model").unwrap().unwrap().expose_secret(),
        "second-token"
    );
    native.locked.store(true, Ordering::SeqCst);
    let err = store(&other, &native, true)
        .add("model", &ApiKey::new("private-token"))
        .unwrap_err();
    assert!(!format!("{err:?} {err}").contains("private-token"));
    assert_eq!(
        fs::read_dir(&b.directory).unwrap().count(),
        1,
        "only backend marker"
    );
}

#[test]
fn a_headless_session_bus_may_have_a_service_no_service_or_a_locked_collection() {
    for (absent, locked, expected) in [
        (true, false, Ok(Backend::PrivateFile)),
        (false, false, Ok(Backend::Keychain)),
        (false, true, Err(())),
    ] {
        let home = TempDir::new().unwrap();
        let native = Arc::new(Memory::default());
        native.service_absent.store(absent, Ordering::SeqCst);
        native.locked.store(locked, Ordering::SeqCst);
        let mut store = store(&home, &native, false);
        store.platform = Platform::LinuxHeadless;
        assert_eq!(
            store
                .add("custom", &ApiKey::new("synthetic"))
                .map_err(|_| ()),
            expected
        );
        if expected.is_err() {
            assert!(!store.directory.join(filename("custom")).exists());
        }
    }
}

#[test]
fn file_backend_reopens_without_bus_state_and_requires_private_regular_files() {
    let temp = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    let files = store(&temp, &native, true);
    let changed = store(&temp, &native, false);
    assert_eq!(
        files
            .add("provider", &ApiKey::new("synthetic-value"))
            .unwrap(),
        Backend::PrivateFile
    );
    let file = files.directory.join(filename("provider"));
    assert_eq!(
        fs::metadata(&files.directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        changed.get("provider").unwrap().unwrap().expose_secret(),
        "synthetic-value"
    );
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(files.get("provider").is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&file, temp.path().join("extra")).unwrap();
    assert!(files.get("provider").is_err());
    fs::remove_file(&file).unwrap();
    symlink(temp.path().join("extra"), &file).unwrap();
    assert!(files.get("provider").is_err());
    assert!(files.remove("provider").unwrap());
    assert!(temp.path().join("extra").exists());
    fs::set_permissions(&files.directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(files.get("other").is_err());
    assert!(files.add("other", &ApiKey::new("replacement")).is_err());
    assert!(files.list().is_err());
}

#[test]
fn existing_sources_win_and_storage_errors_do_not_mask_configured_sources() {
    let temp = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    let store = store(&temp, &native, false);
    store.add("openai", &ApiKey::new("stored")).unwrap();
    let file = temp.path().join("key");
    fs::write(&file, "file").unwrap();
    let mut config = CredentialsConfig::default();
    config.providers.insert(
        "openai".into(),
        ProviderCredentials {
            file: Some(file.clone()),
            helper: Some(vec!["/bin/sh".into(), "-c".into(), "printf helper".into()]),
            ..Default::default()
        },
    );
    let by_file =
        CredentialResolver::with_env(config.clone(), BTreeMap::new()).with_store(store.clone());
    assert!(matches!(
        by_file.resolve("openai").unwrap().source,
        KeySource::File(_)
    ));
    fs::write(file, "").unwrap();
    assert!(matches!(
        by_file.resolve("openai").unwrap().source,
        KeySource::Helper(_)
    ));
    let by_env = CredentialResolver::with_env(
        config,
        BTreeMap::from([("OPENAI_API_KEY".into(), "env".into())]),
    )
    .with_store(store.clone());
    assert!(matches!(
        by_env.resolve("openai").unwrap().source,
        KeySource::Env(_)
    ));
    assert_eq!(
        by_env
            .with_override("openai", ApiKey::new("override"))
            .resolve("openai")
            .unwrap()
            .source,
        KeySource::Override
    );
    assert_eq!(native.reads.load(Ordering::SeqCst), 0);
    let by_store = CredentialResolver::with_env(CredentialsConfig::default(), BTreeMap::new())
        .with_store(store);
    let result = by_store.resolve("openai").unwrap();
    assert_eq!(result.source, KeySource::Stored);
    assert_eq!(result.key.expose_secret(), "stored");
}

#[test]
fn concurrent_first_writes_preserve_each_credential() {
    let temp = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    let store = store(&temp, &native, true);
    std::thread::scope(|scope| {
        for i in 0..12 {
            let store = &store;
            scope.spawn(move || {
                store
                    .add(&format!("key-{i}"), &ApiKey::new(format!("synthetic-{i}")))
                    .unwrap()
            });
        }
    });
    assert_eq!(store.list().unwrap().len(), 12);
    for i in 0..12 {
        assert_eq!(
            store
                .get(&format!("key-{i}"))
                .unwrap()
                .unwrap()
                .expose_secret(),
            format!("synthetic-{i}")
        );
    }
    for name in ["", "../x", ".", "a/../b", "line\nbreak", "\x1b[31m"] {
        assert!(store.add(name, &ApiKey::new("invalid-name")).is_err());
    }
    assert!(store.add("blank", &ApiKey::new("  ")).is_err());
    assert!(
        store
            .add("large", &ApiKey::new("x".repeat(MAX_CREDENTIAL_BYTES + 1)))
            .is_err()
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn add_remove_reopen_matches_a_map(files in any::<bool>(), actions in prop::collection::vec((0_u8..3, "[a-cA-C]{1,3}", "[A-Za-z0-9]{1,20}"), 1..35)) {
        let temp = TempDir::new().unwrap();
        let native = Arc::new(Memory::default());
        let mut expected = BTreeMap::new();
        for (op,name,value) in actions {
            let reopened = store(&temp,&native,files);
            match op {
                0 => { reopened.add(&name,&ApiKey::new(&value)).unwrap(); expected.insert(name,value); }
                1 => prop_assert_eq!(reopened.remove(&name).unwrap(),expected.remove(&name).is_some()),
                _ => prop_assert_eq!(reopened.get(&name).unwrap().map(|k| k.expose_secret().to_owned()),expected.get(&name).cloned()),
            }
            prop_assert_eq!(reopened.list().unwrap(),expected.keys().cloned().collect::<Vec<_>>());
        }
    }
}
