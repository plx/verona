//! Keychain and headless storage regressions using synthetic credentials (#164).

use std::{
    collections::BTreeMap,
    fs::{self, TryLockError},
    os::unix::fs::{PermissionsExt, symlink},
    sync::atomic::Ordering,
};

use super::*;
use crate::resolve::{CredentialResolver, CredentialsConfig, KeySource, ProviderCredentials};
use proptest::prelude::*;
use tempfile::TempDir;

use super::memory::Memory;

fn n(text: &str) -> CredentialName {
    CredentialName::new(text).expect("valid credential name")
}

fn strings(names: Vec<CredentialName>) -> Vec<String> {
    names.into_iter().map(String::from).collect()
}

fn store(temp: &TempDir, native: &Arc<Memory>, files: bool) -> CredentialStore {
    CredentialStore {
        directory: temp.path().join("credentials"),
        native: Arc::<Memory>::clone(native),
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
    assert!(a.get(&n("model")).unwrap().is_none());
    assert_eq!(a.list().unwrap(), Vec::<CredentialName>::new());
    assert!(!a.directory.exists());
    a.add(&n("model"), &Secret::new(" first-token ")).unwrap();
    b.add(&n("model"), &Secret::new("second-token")).unwrap();
    b.add(&n("assistant"), &Secret::new("third-token")).unwrap();
    assert_eq!(strings(a.list().unwrap()), ["model"]);
    assert_eq!(strings(b.list().unwrap()), ["assistant", "model"]);
    assert_eq!(native.reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        a.get(&n("model")).unwrap().unwrap().expose_secret(),
        "first-token"
    );
    assert!(a.remove(&n("model")).unwrap());
    assert!(!a.remove(&n("model")).unwrap());
    assert_eq!(
        b.get(&n("model")).unwrap().unwrap().expose_secret(),
        "second-token"
    );
    native.locked.store(true, Ordering::SeqCst);
    let err = store(&other, &native, true)
        .add(&n("model"), &Secret::new("private-token"))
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
        (false, true, Err(KeychainFailure::NoAccess)),
    ] {
        let home = TempDir::new().unwrap();
        let native = Arc::new(Memory::default());
        native.service_absent.store(absent, Ordering::SeqCst);
        native.locked.store(locked, Ordering::SeqCst);
        let mut store = store(&home, &native, false);
        store.platform = Platform::LinuxHeadless;
        assert_eq!(
            store
                .add(&n("custom"), &Secret::new("synthetic"))
                .map_err(|error| match error {
                    StoreError::Keychain(failure) => failure,
                    other => panic!("{other:?}"),
                }),
            expected
        );
        if expected.is_err() {
            assert!(!store.directory.join(filename(&n("custom"))).exists());
        }
    }
}

/// The first add chooses the backend for good, so a probe that fails chooses
/// nothing (#791).
#[test]
fn a_failed_probe_of_the_keychain_service_chooses_no_backend() {
    let home = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    native.probe_fails.store(true, Ordering::SeqCst);
    let mut store = store(&home, &native, false);
    store.platform = Platform::LinuxHeadless;
    let error = store
        .add(&n("custom"), &Secret::new("synthetic"))
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Keychain(KeychainFailure::Platform)),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 0);

    native.probe_fails.store(false, Ordering::SeqCst);
    assert_eq!(
        store.add(&n("custom"), &Secret::new("synthetic")).unwrap(),
        Backend::Keychain
    );
}

#[test]
fn file_backend_reopens_without_bus_state_and_requires_private_regular_files() {
    let temp = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    let files = store(&temp, &native, true);
    let changed = store(&temp, &native, false);
    assert_eq!(
        files
            .add(&n("provider"), &Secret::new("synthetic-value"))
            .unwrap(),
        Backend::PrivateFile
    );
    let file = files.directory.join(filename(&n("provider")));
    assert_eq!(
        fs::metadata(&files.directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        changed
            .get(&n("provider"))
            .unwrap()
            .unwrap()
            .expose_secret(),
        "synthetic-value"
    );
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(files.get(&n("provider")).is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&file, temp.path().join("extra")).unwrap();
    assert!(files.get(&n("provider")).is_err());
    fs::remove_file(&file).unwrap();
    symlink(temp.path().join("extra"), &file).unwrap();
    assert!(files.get(&n("provider")).is_err());
    assert!(files.remove(&n("provider")).unwrap());
    assert!(temp.path().join("extra").exists());
    fs::set_permissions(&files.directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(files.get(&n("other")).is_err());
    assert!(files.add(&n("other"), &Secret::new("replacement")).is_err());
    assert!(files.list().is_err());
}

#[test]
fn existing_sources_win_and_storage_errors_do_not_mask_configured_sources() {
    let temp = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    let store = store(&temp, &native, false);
    store.add(&n("openai"), &Secret::new("stored")).unwrap();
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
    let by_file = CredentialResolver::with_env(config.clone(), BTreeMap::new(), None)
        .with_store(store.clone());
    assert!(matches!(
        by_file.resolve(&"openai".into()).unwrap().source,
        KeySource::File(_)
    ));
    fs::write(file, "").unwrap();
    assert!(matches!(
        by_file.resolve(&"openai".into()).unwrap().source,
        KeySource::Helper(_)
    ));
    let by_env = CredentialResolver::with_env(
        config,
        BTreeMap::from([("OPENAI_API_KEY".into(), "env".into())]),
        None,
    )
    .with_store(store.clone());
    assert!(matches!(
        by_env.resolve(&"openai".into()).unwrap().source,
        KeySource::Env(_)
    ));
    assert_eq!(
        by_env
            .with_override("openai", Secret::new("override"))
            .resolve(&"openai".into())
            .unwrap()
            .source,
        KeySource::Override
    );
    assert_eq!(native.reads.load(Ordering::SeqCst), 0);
    let by_store =
        CredentialResolver::with_env(CredentialsConfig::default(), BTreeMap::new(), None)
            .with_store(store);
    let result = by_store.resolve(&"openai".into()).unwrap();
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
                    .add(
                        &n(&format!("key-{i}")),
                        &Secret::new(format!("synthetic-{i}")),
                    )
                    .unwrap()
            });
        }
    });
    assert_eq!(store.list().unwrap().len(), 12);
    for i in 0..12 {
        assert_eq!(
            store
                .get(&n(&format!("key-{i}")))
                .unwrap()
                .unwrap()
                .expose_secret(),
            format!("synthetic-{i}")
        );
    }
    for name in ["", "../x", ".", "a/../b", "line\nbreak", "\x1b[31m"] {
        assert_eq!(
            CredentialName::new(name),
            Err(CredentialNameError),
            "{name:?}"
        );
    }
    assert!(store.add(&n("blank"), &Secret::new("  ")).is_err());
    assert!(
        store
            .add(
                &n("large"),
                &Secret::new("x".repeat(MAX_CREDENTIAL_BYTES + 1))
            )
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
                0 => { reopened.add(&n(&name),&Secret::new(&value)).unwrap(); expected.insert(name,value); }
                1 => prop_assert_eq!(reopened.remove(&n(&name)).unwrap(),expected.remove(&name).is_some()),
                _ => prop_assert_eq!(reopened.get(&n(&name)).unwrap().map(|k| k.expose_secret().to_owned()),expected.get(&name).cloned()),
            }
            prop_assert_eq!(strings(reopened.list().unwrap()),expected.keys().cloned().collect::<Vec<_>>());
        }
    }
}

#[test]
fn a_credential_name_follows_the_store_rule_everywhere_it_is_built() {
    let longest = format!("a{}", "-".repeat(MAX_NAME_BYTES - 1));
    for valid in ["a", "openai", "Model.v2_x-y", "9lives", longest.as_str()] {
        assert_eq!(n(valid).as_str(), valid);
        let json = serde_json::to_string(valid).unwrap();
        assert_eq!(serde_json::to_string(&n(valid)).unwrap(), json);
        assert_eq!(
            serde_json::from_str::<CredentialName>(&json).unwrap(),
            n(valid)
        );
    }
    let too_long = format!("{longest}a");
    for invalid in [
        "",
        too_long.as_str(),
        ".hidden",
        "_private",
        "-flag",
        "openai/compat",
        "two words",
        "café",
    ] {
        assert_eq!(
            CredentialName::new(invalid),
            Err(CredentialNameError),
            "{invalid:?}"
        );
        assert!(
            serde_json::from_str::<CredentialName>(&serde_json::to_string(invalid).unwrap())
                .is_err()
        );
    }
    let hash = blake3::hash(b"issuer and resource");
    let derived = CredentialName::from_hash(&hash);
    assert_eq!(derived.as_str().len(), 64);
    assert_eq!(CredentialName::new(derived.as_str()), Ok(derived));
}

#[test]
fn an_inherited_descriptor_cannot_delay_the_next_credential_operation() {
    let temp = TempDir::new().unwrap();
    let store = store(&temp, &Arc::new(Memory::default()), true);
    let account = store.account_lock(&n("openai")).unwrap();
    let dir = Directory::open(&store.directory).unwrap().unwrap();
    let next_account = dir.account_lock(&n("openai")).unwrap();
    let next_dir = fs::File::open(&store.directory).unwrap();
    for next in [&next_account, &next_dir] {
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
    }
    // Model a launch between fork and exec without depending on its timing.
    let inherited = [account.file(), dir.lock.file()].map(|file| file.try_clone().unwrap());
    drop((account, dir));
    for next in [&next_account, &next_dir] {
        next.try_lock().unwrap();
    }
    drop(inherited);
}

#[test]
fn a_stored_name_that_is_not_a_credential_name_is_a_name_error() {
    let temp = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    let files = store(&temp, &native, true);
    files.add(&n("valid"), &Secret::new("synthetic")).unwrap();
    let dir = Directory::open(&files.directory).unwrap().unwrap();
    dir.write(&format!("key.{}", hex::encode("../x")), b"synthetic")
        .unwrap();
    drop(dir);
    assert!(matches!(
        files.list(),
        Err(StoreError::Name(CredentialNameError))
    ));
    assert_eq!(
        files.list().unwrap_err().to_string(),
        CredentialNameError.to_string()
    );
}

#[test]
fn a_provider_id_that_is_not_a_credential_name_skips_the_store_and_oauth_steps() {
    let temp = TempDir::new().unwrap();
    let native = Arc::new(Memory::default());
    let store = store(&temp, &native, false);
    store.add(&n("openai"), &Secret::new("stored")).unwrap();
    // A store that fails its privacy check stops the chain when it is
    // consulted, so a resolution that ends in `NotFound` never opened it.
    fs::set_permissions(&store.directory, fs::Permissions::from_mode(0o755)).unwrap();
    let resolver =
        CredentialResolver::with_env(CredentialsConfig::default(), BTreeMap::new(), None)
            .with_store(store);
    assert!(matches!(
        resolver.resolve(&"openai".into()),
        Err(crate::resolve::CredentialError::Store(StoreError::Files(_)))
    ));
    let error = resolver.resolve(&"openai/compat".into()).unwrap_err();
    assert!(
        matches!(
            &error,
            crate::resolve::CredentialError::NotFound { provider, checked }
                if provider.as_str() == "openai/compat" && checked.is_empty()
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "no credentials for provider `openai/compat`; checked no sources (none configured)"
    );
    assert_eq!(native.reads.load(Ordering::SeqCst), 0);
}
