//! What Verona keeps of a keyring error (#791).

use std::error::Error as _;

use verona_types::error::ErrorChain;

use super::*;

const PRIVATE: &str = "private-token";

fn platform(text: &str) -> keyring_core::error::PlatformError {
    text.into()
}

/// The kind that `error` maps to. Nothing that an error shows may hold a
/// payload, and no source may hold it either.
fn kind(error: &Error) -> KeychainFailure {
    let mapped = failure(error);
    let shown = format!("{mapped:?} {}", ErrorChain::new(&mapped));
    assert!(!shown.contains(PRIVATE), "{shown}");
    assert!(!shown.contains(&format!("{:?}", PRIVATE.as_bytes())));
    assert!(mapped.source().is_none(), "{shown}");
    let StoreError::Keychain(kind) = mapped else {
        panic!("not a keychain failure: {shown}");
    };
    assert!(
        shown.ends_with(&format!("the OS keychain {kind}")),
        "{shown}"
    );
    kind
}

#[test]
fn every_keyring_error_keeps_its_kind_and_loses_its_payload() {
    let private = || PRIVATE.to_owned();
    let bytes = || PRIVATE.as_bytes().to_vec();
    let cases = [
        (
            Error::PlatformFailure(platform(PRIVATE)),
            KeychainFailure::Platform,
        ),
        (
            Error::NoStorageAccess(platform(PRIVATE)),
            KeychainFailure::NoAccess,
        ),
        (Error::NoEntry, KeychainFailure::NoEntry),
        (Error::BadEncoding(bytes()), KeychainFailure::BadEncoding),
        (
            Error::BadDataFormat(bytes(), platform(PRIVATE)),
            KeychainFailure::BadDataFormat,
        ),
        (
            Error::BadStoreFormat(private()),
            KeychainFailure::BadStoreFormat,
        ),
        (Error::TooLong(private(), 4), KeychainFailure::TooLong),
        (
            Error::Invalid(private(), private()),
            KeychainFailure::Invalid,
        ),
        (Error::Ambiguous(Vec::new()), KeychainFailure::Ambiguous),
        (Error::NoDefaultStore, KeychainFailure::NoStore),
        (
            Error::NotSupportedByStore(private()),
            KeychainFailure::NotSupported,
        ),
    ];
    let mut messages: Vec<_> = cases
        .iter()
        .map(|(error, expected)| {
            assert_eq!(kind(error), *expected);
            expected.to_string()
        })
        .collect();
    messages.sort_unstable();
    messages.dedup();
    assert_eq!(messages.len(), cases.len(), "two kinds read alike");
}

/// Only a session without a Secret Service may fall back to files, so every
/// other failure to open one keeps another kind.
#[cfg(target_os = "linux")]
#[test]
fn a_missing_secret_service_is_told_from_one_that_failed() {
    use std::{io, sync::Arc};

    use secret_service::Error as Service;
    use zbus::{Address, fdo, names::OwnedErrorName};

    let connect = |kind: io::ErrorKind| {
        let address: Address = "unix:path=/private-token".parse().expect("bus address");
        Service::Zbus(zbus::Error::Connection(
            Arc::new(io::Error::new(kind, PRIVATE)),
            Box::new(address),
        ))
    };
    let reply = |name: &str| {
        let message = zbus::Message::method_call("/org/freedesktop/secrets", "OpenSession")
            .build(&())
            .expect("message");
        zbus::Error::MethodError(
            OwnedErrorName::try_from(name).expect("error name"),
            Some(PRIVATE.to_owned()),
            message,
        )
    };
    let unknown = || fdo::Error::ServiceUnknown(PRIVATE.to_owned());
    for (error, expected) in [
        (Service::Unavailable, KeychainFailure::NoStore),
        (connect(io::ErrorKind::NotFound), KeychainFailure::NoStore),
        (
            connect(io::ErrorKind::ConnectionRefused),
            KeychainFailure::NoStore,
        ),
        (
            Service::Zbus(reply("org.freedesktop.DBus.Error.ServiceUnknown")),
            KeychainFailure::NoStore,
        ),
        (
            Service::Zbus(reply("org.freedesktop.DBus.Error.NameHasNoOwner")),
            KeychainFailure::NoStore,
        ),
        (Service::ZbusFdo(unknown()), KeychainFailure::NoStore),
        (
            Service::Zbus(zbus::Error::FDO(Box::new(unknown()))),
            KeychainFailure::NoStore,
        ),
        (
            Service::Zbus(zbus::Error::FDO(Box::new(fdo::Error::NameHasNoOwner(
                PRIVATE.to_owned(),
            )))),
            KeychainFailure::NoStore,
        ),
        (
            connect(io::ErrorKind::PermissionDenied),
            KeychainFailure::Platform,
        ),
        (connect(io::ErrorKind::TimedOut), KeychainFailure::Platform),
        (
            Service::Zbus(zbus::Error::Handshake(PRIVATE.to_owned())),
            KeychainFailure::Platform,
        ),
        (
            Service::Zbus(reply("org.freedesktop.DBus.Error.NoReply")),
            KeychainFailure::Platform,
        ),
        (
            Service::ZbusFdo(fdo::Error::NoReply(PRIVATE.to_owned())),
            KeychainFailure::Platform,
        ),
        (Service::PromptDisconnected, KeychainFailure::Platform),
        (Service::Crypto("private-token"), KeychainFailure::Platform),
    ] {
        let shown = format!("{error:?}");
        let error = Error::PlatformFailure(Box::new(error));
        assert_eq!(kind(&error), expected, "{shown}");
    }
}
