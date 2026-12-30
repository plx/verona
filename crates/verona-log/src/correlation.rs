//! Execution-local equality for reviewed identifiers (#1057, #1058).

use std::fmt;

use blake3::{Hasher, KEY_LEN};
use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret, ExposeSecretMut, SecretBox};

use crate::{CorrelationInput, CorrelationWriter, INPUT_BYTES};

const PURPOSE: &[u8] = b"verona/log-correlation/v1";

pub(crate) struct ExecutionKey {
    key: SecretBox<[u8; KEY_LEN]>,
    process_id: u32,
}

impl ExecutionKey {
    pub(crate) fn generate(
        fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>,
    ) -> Option<Self> {
        // Fill the protected allocation directly. Drop wipes even a partial fill.
        let mut key = SecretBox::<[u8; KEY_LEN]>::default();
        fill(key.expose_secret_mut()).ok()?;
        Some(Self {
            key,
            process_id: std::process::id(),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fixed(bytes: [u8; KEY_LEN]) -> Self {
        Self {
            key: SecretBox::new(Box::new(bytes)),
            process_id: std::process::id(),
        }
    }

    pub(crate) fn access(&self, domain: &'static str) -> Option<Access<'_>> {
        (self.process_id == std::process::id() && valid_domain(domain)).then_some(Access {
            execution: self,
            domain,
        })
    }
}

// Acquire this before following any wrapper, including a Cow whose
// owned form supplies its own Borrow implementation.
#[expect(unnameable_types, reason = "only the projection may grant access")]
pub struct Access<'a> {
    execution: &'a ExecutionKey,
    domain: &'static str,
}

impl fmt::Debug for Access<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Access").finish_non_exhaustive()
    }
}

impl Access<'_> {
    pub(crate) fn tag<T: CorrelationInput + ?Sized>(&self, value: &T) -> Option<String> {
        if self.domain != T::DOMAIN {
            return None;
        }

        let mut hasher = Zeroizing::new(Hasher::new_keyed(self.execution.key.expose_secret()));
        frame(&mut hasher, PURPOSE);
        frame(&mut hasher, self.domain.as_bytes());
        let mut writer = CorrelationWriter {
            sink: &mut |bytes| {
                frame(&mut hasher, bytes);
                Ok(())
            },
            used: Some(0),
        };
        value.encode(&mut writer).ok()?;
        if writer.used? == 0 {
            return None;
        }
        let digest = Zeroizing::new(hasher.finalize());
        let hex = Zeroizing::new(digest.to_hex());
        Some(format!("tag:{}", &hex[..32]))
    }
}

fn valid_domain(domain: &str) -> bool {
    domain.len() <= INPUT_BYTES
        && domain.rsplit_once("/v").is_some_and(|(name, version)| {
            !name.is_empty()
                && !name.contains(|c: char| c.is_control() || c.is_whitespace())
                && !version.is_empty()
                && !version.starts_with('0')
                && version.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn frame(hasher: &mut Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests;
