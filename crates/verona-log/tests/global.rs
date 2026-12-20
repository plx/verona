//! A global subscriber with its real log-to-tracing bridge (#1062).
#![cfg(test)]

#[path = "support/observer.rs"]
mod observer;

use std::collections::BTreeMap;

use observer::{
    Capture,
    Datum::{Text, U64},
};
use tracing::Level;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use verona_log as vl;
use verona_types::secret::REDACTED;

#[test]
fn the_global_bridge_delivers_each_call_once() {
    let capture = Capture::default();
    tracing_subscriber::registry()
        .with(capture.clone())
        .try_init()
        .unwrap();
    let code = 42_u16;
    let label = "private label";
    let native = line!() + 1;
    vl::warn!(target: "compat", "native {label}", label; code);
    let plain = line!() + 1;
    vl::log!(target: "compat", WARN, "plain {code:04X} {label}", code, label);
    let [direct, bridged] = capture.take();

    assert_eq!(direct.metadata.target(), "compat");
    assert_eq!(*direct.metadata.level(), Level::WARN);
    assert_eq!(direct.metadata.line(), Some(native));
    assert_eq!(direct.metadata.file(), Some(file!()));
    assert_eq!(direct.metadata.module_path(), Some(module_path!()));
    assert_eq!(
        direct.fields,
        BTreeMap::from([
            ("message", Text(format!("native {REDACTED}"))),
            ("code", U64(42)),
        ])
    );

    // The bridge keeps the original metadata as fields on its own log event.
    assert_eq!(bridged.metadata.target(), "log");
    assert_eq!(*bridged.metadata.level(), Level::WARN);
    assert_eq!(
        bridged.fields,
        BTreeMap::from([
            ("message", Text(format!("plain 002A {REDACTED}"))),
            ("log.target", Text("compat".to_owned())),
            ("log.module_path", Text(module_path!().to_owned())),
            ("log.file", Text(file!().to_owned())),
            ("log.line", U64(u64::from(plain))),
        ])
    );
}
