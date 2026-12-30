//! A bounded, duplicate-rejecting JSON reader for native contracts and exchanges (#1581).

use std::fmt;
use std::io::{self, Write};

use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use verona_types::ByteSize;

const MAX_DEPTH: usize = 64;

/// The native JSON reader never returns the offending field or value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NativeJsonError {
    /// The original bytes exceeded the caller's budget.
    #[error("JSON document exceeds the byte limit")]
    TooLarge,
    /// Invalid JSON, duplicate object members, trailing data or excessive nesting.
    #[error("expected one JSON document with unique keys and at most 64 levels")]
    Invalid,
}

/// Decode one UTF-8 document with a byte budget, rejecting duplicate member
/// names at every depth, including equivalent escape spellings.
///
/// # Errors
///
/// Returns [`NativeJsonError`] on a limit violation or malformed input.
pub fn decode_native_json(source: &[u8], max_bytes: ByteSize) -> Result<Value, NativeJsonError> {
    if ByteSize::from_len(source.len()) > max_bytes {
        return Err(NativeJsonError::TooLarge);
    }
    let mut reader = serde_json::Deserializer::from_slice(source);
    // A parser diagnostic may quote untrusted data. Return only its category.
    let value = Json(MAX_DEPTH)
        .deserialize(&mut reader)
        .map_err(|_sensitive| NativeJsonError::Invalid)?;
    reader
        .end()
        .map_err(|_sensitive| NativeJsonError::Invalid)?;
    Ok(value)
}

// serde_json's ordinary Value deserializer replaces earlier members with
// later ones. Check keys before inserting, including inside arrays.
struct Json(usize);

impl<'de> DeserializeSeed<'de> for Json {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        if self.0 == 0 {
            return Err(D::Error::custom("JSON nesting limit"));
        }
        deserializer.deserialize_any(Self(self.0 - 1))
    }
}

impl<'de> Visitor<'de> for Json {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            if object.contains_key(&name) {
                return Err(A::Error::custom("duplicate JSON member"));
            }
            object.insert(name, map.next_value_seed(Self(self.0))?);
        }
        Ok(Value::Object(object))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut array = Vec::new();
        while let Some(item) = seq.next_element_seed(Self(self.0))? {
            array.push(item);
        }
        Ok(Value::Array(array))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
}

/// Values built directly by a caller bypass the parser's limits. Refuse
/// excessive depth before serialization, then measure compact UTF-8 without
/// allocating a second copy of the instance.
pub(super) fn fits(value: &Value, max_bytes: usize) -> bool {
    fn bounded(value: &Value, depth: usize, left: &mut usize) -> bool {
        if depth == 0 || *left == 0 {
            return false;
        }
        *left -= 1;
        match value {
            Value::Object(fields) => fields.values().all(|v| bounded(v, depth - 1, left)),
            Value::Array(items) => items.iter().all(|v| bounded(v, depth - 1, left)),
            _ => true,
        }
    }
    let mut nodes = max_bytes;
    bounded(value, MAX_DEPTH, &mut nodes) && Budget(max_bytes).charge(value)
}

/// Also used to account for literals in a schema before expanding references.
pub(super) struct Budget(usize);

impl Budget {
    pub(super) fn new(bytes: usize) -> Self {
        Self(bytes)
    }

    pub(super) fn spend(&mut self, bytes: usize) -> bool {
        if let Some(left) = self.0.checked_sub(bytes) {
            self.0 = left;
            true
        } else {
            false
        }
    }

    pub(super) fn charge(&mut self, value: &impl serde::Serialize) -> bool {
        // Only serde_json values, strings and punctuation reach this writer.
        // Any serialization failure refuses the document as over budget.
        serde_json::to_writer(self, value).is_ok()
    }
}

impl Write for Budget {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buf.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
