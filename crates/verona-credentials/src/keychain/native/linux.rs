//! Tells a Linux session without a Secret Service from one whose service
//! failed (#791). Only the first may choose the file backend.

use std::{error::Error, io::ErrorKind};

use secret_service::Error::{Unavailable, Zbus, ZbusFdo};
use zbus::fdo;

/// Whether `error`, from opening the credential store, says that nothing
/// listens on the session bus, or that no program provides the Secret Service
/// there. Any other failure, such as a bus that hangs up, says nothing
/// about whether there is a service.
pub(super) fn lacks_secret_service(error: &(dyn Error + Send + Sync + 'static)) -> bool {
    match error.downcast_ref() {
        Some(Unavailable) => true,
        Some(Zbus(error)) => bus_lacks_service(error),
        Some(ZbusFdo(error)) => is_unowned(error),
        _ => false,
    }
}

fn bus_lacks_service(error: &zbus::Error) -> bool {
    match error {
        // A bus that has stopped can leave its socket behind.
        zbus::Error::Connection(error, _) => matches!(
            error.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused
        ),
        zbus::Error::MethodError(name, ..) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        ),
        zbus::Error::FDO(error) => is_unowned(error),
        _ => false,
    }
}

fn is_unowned(error: &fdo::Error) -> bool {
    match error {
        fdo::Error::ServiceUnknown(_) | fdo::Error::NameHasNoOwner(_) => true,
        fdo::Error::ZBus(error) => bus_lacks_service(error),
        _ => false,
    }
}
