//! Helpers shared by this crate's unit tests. The id helpers live in
//! `fold::harness`, which an integration test also compiles.
//!
//! Owned by #756: shared test helpers. Test code only, so the data model spec
//! does not describe it.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Serializes `value`, checks that it deserializes to an equal value, and
/// returns the JSON for the test to compare with the shape the spec gives.
pub(crate) fn round_trip<T>(value: &T) -> serde_json::Value
where
    T: Serialize + for<'de> Deserialize<'de> + PartialEq + fmt::Debug,
{
    let json = serde_json::to_value(value).expect("serialize");
    let back: T = serde_json::from_value(json.clone()).expect("deserialize");
    assert_eq!(&back, value);
    json
}
